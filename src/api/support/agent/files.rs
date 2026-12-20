use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, Query, State}
};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAttachmentKind, SupportAttachmentStorage}
};
use schemars::JsonSchema;
use sea_orm::{ConnectionTrait, DbBackend, EntityTrait, Statement, TransactionTrait};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::{
	ApiState,
	mcp::untrusted::{Source, wrap},
	support::{
		SupportError,
		SupportResult,
		agent::{AgentCaller, tickets::shown_to_agent, turns::hold_turn},
		copy,
		redaction,
		screening::{self, Item, Known, Mode, Probe, Seen},
		staff::attachments::{discord_bytes, stored_bytes}
	}
};

const MAX_LINES: usize = 2_000;
const MAX_LINE_CHARS: usize = 2_000;
const MAX_GREP_CHARS: usize = 200;
const CHARGE: &str = "UPDATE support_agent_turns SET log_bytes = log_bytes + $2 WHERE \
                      id = $1 AND log_bytes + $2 <= $3 AND (SELECT \
                      COALESCE(SUM(t.log_bytes), 0) FROM support_agent_turns t WHERE \
                      t.ticket_id = support_agent_turns.ticket_id) + $2 <= $4";

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct AttachmentPath {
	id: Uuid
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct SliceQuery {
	turn_id: Uuid,
	from: Option<usize>,
	to: Option<usize>,
	grep: Option<String>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct LogSlice {
	attachment_id: Uuid,
	ticket_id: Uuid,
	total_lines: usize,
	from: usize,
	to: usize,
	matches: Option<usize>,
	slice: String,
	truncated: bool,
	withheld: bool,
	bytes: u64,
	log_bytes_left: u64
}

pub(super) fn slice_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentAttachmentText")
		.summary("Read part of a log or text file")
		.description(
			"Reads lines `from` to `to` (1-based, inclusive) of a redacted log or text \
			 attachment on a ticket the turn holds, at most 2,000 lines per call: an \
			 agent-owned ticket, a Solved check or info gathering. With `grep`, only \
			 the lines in that range containing the text (any case) come back, and \
			 `matches` counts them all. Each line starts with its number. `slice` is \
			 escaped and wrapped as `<untrusted source=\"log\">` after the log filter \
			 checks it; a hit answers `withheld: true`, writes a `screen` event and \
			 hands the ticket to a person. The bytes returned count against the turn's \
			 and the ticket's log budget; a slice is cut short to fit (`truncated`), \
			 and `429 budget` once nothing is left. `422 not_text` for images, `410 \
			 gone` once the file is gone, `503 bot_offline` when a Discord file needs \
			 the bot and it's down. `409 turn_stale` when the turn no longer holds the \
			 ticket."
		)
		.tag("support-agent")
}

struct Cut {
	total: usize,
	from: usize,
	to: usize,
	matches: Option<usize>,
	text: String,
	truncated: bool
}

fn clip(line: &str) -> String {
	match line.char_indices().nth(MAX_LINE_CHARS) {
		Some((at, _)) => format!("{}...", &line[..at]),
		None => line.to_owned()
	}
}

fn cut(
	text: &str,
	from: Option<usize>,
	to: Option<usize>,
	grep: Option<&str>,
	cap: usize
) -> Cut {
	let lines: Vec<&str> = text.lines().collect();
	let total = lines.len();
	let from = from.unwrap_or(1).max(1);
	let last = to.unwrap_or(total).min(total);
	let needle = grep.map(str::to_lowercase);
	let mut picked = Vec::new();
	let mut matches = 0;
	let mut truncated = false;
	let mut size = 0;
	for (index, line) in lines.iter().enumerate().take(last).skip(from - 1) {
		if let Some(needle) = &needle
			&& !line.to_lowercase().contains(needle)
		{
			continue;
		}
		matches += 1;
		if picked.len() >= MAX_LINES {
			truncated = true;
			continue;
		}
		let numbered = format!("{}: {}", index + 1, clip(line));
		if size + numbered.len() + 1 > cap {
			truncated = true;
			continue;
		}
		size += numbered.len() + 1;
		picked.push(numbered);
	}
	Cut {
		total,
		from,
		to: last.max(from.saturating_sub(1)),
		matches: needle.map(|_| matches),
		text: picked.join("\n"),
		truncated
	}
}

fn budget() -> SupportError {
	SupportError::refused(
		"budget",
		"This turn or ticket has used its log reading budget",
		None
	)
}

async fn ticket_bytes(db: &impl ConnectionTrait, ticket_id: Uuid) -> SupportResult<u64> {
	let row = db
		.query_one(Statement::from_sql_and_values(
			DbBackend::Postgres,
			"SELECT COALESCE(SUM(log_bytes), 0)::bigint AS used FROM \
			 support_agent_turns WHERE ticket_id = $1",
			[ticket_id.into()]
		))
		.await?;
	let used: i64 = match row {
		Some(row) => row.try_get("", "used")?,
		None => 0
	};
	Ok(u64::try_from(used).unwrap_or(0))
}

fn as_i64(value: u64) -> i64 { i64::try_from(value).unwrap_or(i64::MAX) }

pub(super) async fn slice(
	State(state): State<ApiState>,
	_caller: AgentCaller,
	Path(path): Path<AttachmentPath>,
	Query(query): Query<SliceQuery>
) -> SupportResult<Json<LogSlice>> {
	state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let grep = query
		.grep
		.as_deref()
		.map(str::trim)
		.filter(|grep| !grep.is_empty());
	if grep.is_some_and(|grep| grep.chars().count() > MAX_GREP_CHARS) {
		return Err(SupportError::invalid("grep can be at most 200 characters"));
	}
	if let (Some(from), Some(to)) = (query.from, query.to)
		&& to < from
	{
		return Err(SupportError::invalid("to can't be before from"));
	}
	let db = &state.database;
	let attachment = SupportAttachments::find_by_id(path.id)
		.one(db)
		.await?
		.ok_or(SupportError::NotFound)?;
	let message = SupportMessages::find_by_id(attachment.message_id)
		.one(db)
		.await?
		.filter(shown_to_agent)
		.ok_or(SupportError::NotFound)?;
	let budget_cfg = &settings.support_agent.budget;
	let txn = db.begin().await?;
	let held = hold_turn(&txn, &settings, message.ticket_id, query.turn_id).await?;
	let used = ticket_bytes(&txn, held.ticket.id).await?;
	txn.commit().await?;
	let turn_used = u64::try_from(held.turn.log_bytes).unwrap_or(0);
	let left = budget_cfg
		.turn_log_bytes
		.saturating_sub(turn_used)
		.min(budget_cfg.ticket_log_bytes.saturating_sub(used));
	if left == 0 {
		return Err(budget());
	}
	if attachment.kind == SupportAttachmentKind::Screenshot {
		return Err(SupportError::unprocessable(
			"not_text",
			"This file is an image"
		));
	}
	if attachment.gone_at.is_some() {
		return Err(SupportError::gone(
			"gone",
			"This file is no longer available"
		));
	}
	let ticket = held.ticket;
	let bytes = match attachment.storage {
		SupportAttachmentStorage::Stored => stored_bytes(&state, &attachment).await?,
		SupportAttachmentStorage::DiscordRef =>
			discord_bytes(&state, &ticket, attachment.clone()).await?,
	};
	if bytes.starts_with(b"\x89PNG") || bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
		return Err(SupportError::unprocessable(
			"not_text",
			"This file is an image"
		));
	}
	let text =
		redaction::redact_file(String::from_utf8_lossy(&bytes).into_owned()).await?;
	let cap = usize::try_from(left).unwrap_or(usize::MAX);
	let piece = cut(&text, query.from, query.to, grep, cap);
	let item = Item::log_slice(attachment.id);
	let withheld = match Known::load(db, &[&item]).await?.seen(&item, &piece.text) {
		Seen::Clean => false,
		Seen::Withheld => true,
		Seen::Unscreened => {
			let probe = Probe::new(item.clone(), piece.text.clone(), Mode::Log);
			screening::screen(&state, &ticket, vec![probe], false)
				.await?
				.flagged > 0
		}
	};
	if withheld {
		return Ok(Json(LogSlice {
			attachment_id: attachment.id,
			ticket_id: ticket.id,
			total_lines: piece.total,
			from: piece.from,
			to: piece.to,
			matches: piece.matches,
			slice: copy::SCREEN_WITHHELD.to_owned(),
			truncated: piece.truncated,
			withheld: true,
			bytes: 0,
			log_bytes_left: left
		}));
	}
	let size = u64::try_from(piece.text.len()).unwrap_or(u64::MAX);
	if size > 0 {
		let charged = db
			.execute(Statement::from_sql_and_values(
				DbBackend::Postgres,
				CHARGE,
				[
					held.turn.id.into(),
					as_i64(size).into(),
					as_i64(budget_cfg.turn_log_bytes).into(),
					as_i64(budget_cfg.ticket_log_bytes).into()
				]
			))
			.await?;
		if charged.rows_affected() == 0 {
			return Err(budget());
		}
	}
	Ok(Json(LogSlice {
		attachment_id: attachment.id,
		ticket_id: ticket.id,
		total_lines: piece.total,
		from: piece.from,
		to: piece.to,
		matches: piece.matches,
		slice: wrap(Source::Log, &piece.text),
		truncated: piece.truncated,
		withheld: false,
		bytes: size,
		log_bytes_left: left.saturating_sub(size)
	}))
}
