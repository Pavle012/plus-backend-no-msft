use std::collections::HashMap;

use chrono::{DateTime, FixedOffset, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAuthorKind,
		SupportChannel,
		SupportDraftState,
		SupportMessageDelivery
	},
	support_attachments,
	support_events,
	support_kb_articles,
	support_messages,
	support_read_state,
	support_tickets,
	user
};
use sea_orm::{
	ColumnTrait,
	Condition,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	sea_query::{Expr, OnConflict}
};
use uuid::Uuid;

use crate::{
	api::support::{
		SupportResult,
		copy,
		guardrails,
		kb,
		outcomes,
		persona,
		realtime::{PlayerArticle, PlayerAttachment, SupportPacketMessage},
		settings::SupportAgentSettings,
		staff::public_name
	},
	utils::encryption::MessageCipher
};

pub(super) const PAGE_SIZE: u64 = 50;

#[derive(Default)]
pub(super) struct NewMessage<'a> {
	pub(super) ticket_id: Uuid,
	pub(super) author_kind: Option<SupportAuthorKind>,
	pub(super) author_user_id: Option<i32>,
	pub(super) channel: Option<SupportChannel>,
	pub(super) content: &'a str,
	pub(super) internal: bool,
	pub(super) to_agent: bool,
	pub(super) macro_id: Option<Uuid>,
	pub(super) article_id: Option<Uuid>,
	pub(super) discord_message_id: Option<String>,
	pub(super) idempotency_key: Option<String>,
	pub(super) agent_run_id: Option<Uuid>,
	pub(super) awaiting_choice: bool,
	pub(super) offers_fix: bool,
	pub(super) choice_id: Option<Uuid>,
	pub(super) queued_at: Option<DateTime<FixedOffset>>,
	pub(super) created_at: Option<DateTime<FixedOffset>>
}

pub(super) async fn insert(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	message: NewMessage<'_>
) -> Result<support_messages::Model, DbErr> {
	let author_kind = message.author_kind.unwrap_or(SupportAuthorKind::System);
	let channel = message.channel.unwrap_or(SupportChannel::Panel);
	if author_kind == SupportAuthorKind::Contact
		&& !message.internal
		&& !message.awaiting_choice
	{
		let says_solved =
			reads_like_fix(message.content).then(|| Utc::now().fixed_offset());
		SupportTickets::update_many()
			.col_expr(
				support_tickets::Column::SaysSolvedAt,
				Expr::value(says_solved)
			)
			.filter(support_tickets::Column::Id.eq(message.ticket_id))
			.exec(db)
			.await?;
	}
	SupportMessages::insert(support_messages::ActiveModel {
		ticket_id: Set(message.ticket_id),
		author_kind: Set(author_kind),
		agent_run_id: Set(message.agent_run_id),
		author_user_id: Set(message.author_user_id),
		channel: Set(channel),
		content: Set(cipher.encrypt(message.content)),
		internal: Set(message.internal || message.to_agent),
		to_agent: Set(message.to_agent),
		macro_id: Set(message.macro_id),
		article_id: Set(message.article_id),
		discord_message_id: Set(message.discord_message_id),
		idempotency_key: Set(message.idempotency_key),
		delivery: Set(SupportMessageDelivery::Sent),
		awaiting_choice: Set(message.awaiting_choice),
		offers_fix: Set(message.offers_fix),
		choice_id: Set(message.choice_id),
		created_at: Set(message
			.created_at
			.unwrap_or_else(|| Utc::now().fixed_offset())),
		queued_at: Set(message.queued_at),
		..Default::default()
	})
	.exec_with_returning(db)
	.await
}

pub(super) async fn system_line(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket_id: Uuid,
	content: &str
) -> Result<support_messages::Model, DbErr> {
	insert(db, cipher, NewMessage {
		ticket_id,
		author_kind: Some(SupportAuthorKind::System),
		content,
		..Default::default()
	})
	.await
}

pub(super) async fn system_note(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket_id: Uuid,
	content: &str
) -> Result<support_messages::Model, DbErr> {
	insert(db, cipher, NewMessage {
		ticket_id,
		author_kind: Some(SupportAuthorKind::System),
		content,
		internal: true,
		..Default::default()
	})
	.await
}

pub(super) fn player_visible() -> Condition {
	Condition::all()
		.add(support_messages::Column::Internal.eq(false))
		.add(support_messages::Column::Delivery.eq(SupportMessageDelivery::Sent))
		.add(
			Condition::any()
				.add(support_messages::Column::DraftState.is_null())
				.add(support_messages::Column::DraftState.eq(SupportDraftState::Sent))
		)
}

pub(super) async fn page_for_player(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: &support_tickets::Model,
	before: Option<i64>,
	help_url: &str
) -> SupportResult<Vec<SupportPacketMessage>> {
	let mut query = SupportMessages::find()
		.filter(support_messages::Column::TicketId.eq(ticket.id))
		.filter(player_visible())
		.filter(support_messages::Column::AwaitingChoice.eq(false));
	if let Some(before) = before {
		query = query.filter(support_messages::Column::Id.lt(before));
	}
	let mut rows = query
		.order_by_desc(support_messages::Column::Id)
		.limit(PAGE_SIZE)
		.all(db)
		.await?;
	rows.reverse();
	views(db, cipher, ticket, rows, help_url).await
}

pub(super) async fn merge_targets(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<HashMap<i64, Uuid>, DbErr> {
	Ok(SupportEvents::find()
		.filter(support_events::Column::TicketId.eq(ticket_id))
		.filter(support_events::Column::Kind.eq("merge"))
		.filter(Expr::cust("support_events.data->>'action' = 'merged_into'"))
		.all(db)
		.await?
		.into_iter()
		.filter_map(|event| {
			let message_id = event.data.get("message_id")?.as_i64()?;
			let target = event.data.get("ticket_id")?.as_str()?.parse().ok()?;
			Some((message_id, target))
		})
		.collect())
}

pub(super) async fn last_team_messages(
	db: &impl ConnectionTrait,
	ticket_ids: &[Uuid]
) -> Result<HashMap<Uuid, i64>, DbErr> {
	if ticket_ids.is_empty() {
		return Ok(HashMap::new());
	}
	let rows: Vec<(Uuid, Option<i64>)> = SupportMessages::find()
		.select_only()
		.column(support_messages::Column::TicketId)
		.column_as(Expr::cust("max(support_messages.id)"), "newest")
		.filter(support_messages::Column::TicketId.is_in(ticket_ids.to_vec()))
		.filter(support_messages::Column::AuthorKind.is_in([
			SupportAuthorKind::Staff,
			SupportAuthorKind::Agent,
			SupportAuthorKind::Auto
		]))
		.filter(support_messages::Column::DeletedAt.is_null())
		.filter(player_visible())
		.group_by(support_messages::Column::TicketId)
		.into_tuple()
		.all(db)
		.await?;
	Ok(rows
		.into_iter()
		.filter_map(|(ticket_id, newest)| Some((ticket_id, newest?)))
		.collect())
}

async fn welcome_id(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<Option<i64>, DbErr> {
	Ok(SupportMessages::find()
		.select_only()
		.column_as(Expr::cust("min(support_messages.id)"), "first")
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.into_tuple::<Option<i64>>()
		.one(db)
		.await?
		.flatten())
}

pub(super) async fn views(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: &support_tickets::Model,
	rows: Vec<support_messages::Model>,
	help_url: &str
) -> SupportResult<Vec<SupportPacketMessage>> {
	let (merged_into, welcome, own_lines) = if rows
		.iter()
		.any(|row| row.author_kind == SupportAuthorKind::System)
	{
		(
			merge_targets(db, ticket.id).await?,
			welcome_id(db, ticket.id).await?,
			outcomes::own_lines(db, ticket.id).await?
		)
	} else {
		(HashMap::new(), None, HashMap::new())
	};
	let ids: Vec<i64> = rows.iter().map(|row| row.id).collect();
	let mut attachments: HashMap<i64, Vec<PlayerAttachment>> = HashMap::new();
	if !ids.is_empty() {
		for attachment in SupportAttachments::find()
			.filter(support_attachments::Column::MessageId.is_in(ids))
			.order_by_asc(support_attachments::Column::CreatedAt)
			.all(db)
			.await?
		{
			attachments
				.entry(attachment.message_id)
				.or_default()
				.push(PlayerAttachment::from(&attachment));
		}
	}

	let article_ids: Vec<Uuid> = rows.iter().filter_map(|row| row.article_id).collect();
	let articles: HashMap<Uuid, PlayerArticle> = if article_ids.is_empty() {
		HashMap::new()
	} else {
		SupportKbArticles::find()
			.filter(support_kb_articles::Column::Id.is_in(article_ids))
			.all(db)
			.await?
			.into_iter()
			.filter_map(|article| {
				let url = kb::article_url(help_url, &article.path)?;
				Some((article.id, PlayerArticle {
					id: article.id,
					title: article.title,
					category: article.category.as_deref().map(kb::category_label),
					url
				}))
			})
			.collect()
	};

	let staff_ids: Vec<i32> = rows
		.iter()
		.filter(|row| row.author_kind == SupportAuthorKind::Staff)
		.filter_map(|row| row.author_user_id)
		.collect();
	let names: HashMap<i32, String> = if staff_ids.is_empty() {
		HashMap::new()
	} else {
		let mut names: HashMap<i32, String> = User::find()
			.filter(user::Column::Id.is_in(staff_ids.clone()))
			.all(db)
			.await?
			.into_iter()
			.map(|user| (user.id, super::contacts::display_name(&user)))
			.collect();
		names.extend(public_name::public_names(db, staff_ids).await?);
		names
	};

	rows.into_iter()
		.map(|row| {
			let author_kind = if row.author_kind == SupportAuthorKind::System
				&& welcome == Some(row.id)
			{
				SupportAuthorKind::Auto
			} else {
				row.author_kind
			};
			let author_name = match author_kind {
				SupportAuthorKind::Staff =>
					row.author_user_id.and_then(|id| names.get(&id)).cloned(),
				SupportAuthorKind::Agent => Some(persona::name(ticket).to_owned()),
				SupportAuthorKind::Auto
				| SupportAuthorKind::Contact
				| SupportAuthorKind::System => None
			};
			let deleted = row.deleted_at.is_some();
			let content = if deleted {
				(row.author_kind != SupportAuthorKind::Contact)
					.then(|| copy::REMOVED_BY_TEAM.to_owned())
			} else if let Some(own) = own_lines.get(&row.id) {
				Some((*own).to_owned())
			} else {
				Some(cipher.decrypt(&row.content)?)
			};
			Ok(SupportPacketMessage {
				id: row.id,
				ticket_id: row.ticket_id,
				author_kind,
				author_name,
				channel: row.channel,
				content,
				deleted,
				edited_at: row.edited_at,
				attachments: attachments
					.remove(&row.id)
					.filter(|_| !deleted || row.author_kind == SupportAuthorKind::Contact)
					.unwrap_or_default(),
				idempotency_key: row.idempotency_key,
				merged_into_id: merged_into.get(&row.id).copied(),
				article: row
					.article_id
					.filter(|_| !deleted)
					.and_then(|id| articles.get(&id).cloned()),
				offers_fix: row.offers_fix && !deleted,
				created_at: row.created_at
			})
		})
		.collect()
}

pub(super) async fn view_one(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: &support_tickets::Model,
	row: support_messages::Model,
	help_url: &str
) -> SupportResult<SupportPacketMessage> {
	views(db, cipher, ticket, vec![row], help_url)
		.await?
		.pop()
		.ok_or_else(|| super::SupportError::internal("message view missing"))
}

pub(super) async fn mark_read(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	user_id: i32,
	message_id: i64
) -> Result<(), DbErr> {
	SupportReadState::insert(support_read_state::ActiveModel {
		ticket_id: Set(ticket_id),
		user_id: Set(user_id),
		last_read_message_id: Set(message_id)
	})
	.on_conflict(
		OnConflict::columns([
			support_read_state::Column::TicketId,
			support_read_state::Column::UserId
		])
		.value(
			support_read_state::Column::LastReadMessageId,
			sea_orm::sea_query::Expr::cust(
				"GREATEST(support_read_state.last_read_message_id, \
				 EXCLUDED.last_read_message_id)"
			)
		)
		.to_owned()
	)
	.exec_without_returning(db)
	.await?;
	Ok(())
}

pub(super) async fn unread_counts(
	db: &impl ConnectionTrait,
	user_id: i32,
	ticket_ids: &[Uuid]
) -> Result<HashMap<Uuid, u64>, DbErr> {
	if ticket_ids.is_empty() {
		return Ok(HashMap::new());
	}
	let read: HashMap<Uuid, i64> = SupportReadState::find()
		.filter(support_read_state::Column::UserId.eq(user_id))
		.filter(support_read_state::Column::TicketId.is_in(ticket_ids.to_vec()))
		.all(db)
		.await?
		.into_iter()
		.map(|state| (state.ticket_id, state.last_read_message_id))
		.collect();
	let rows: Vec<(Uuid, i64)> = SupportMessages::find()
		.select_only()
		.column(support_messages::Column::TicketId)
		.column(support_messages::Column::Id)
		.filter(support_messages::Column::TicketId.is_in(ticket_ids.to_vec()))
		.filter(support_messages::Column::AuthorKind.ne(SupportAuthorKind::Contact))
		.filter(support_messages::Column::DeletedAt.is_null())
		.filter(player_visible())
		.into_tuple()
		.all(db)
		.await?;
	let mut counts = HashMap::new();
	for (ticket_id, id) in rows {
		if read.get(&ticket_id).is_none_or(|&last| id > last) {
			*counts.entry(ticket_id).or_insert(0) += 1;
		}
	}
	Ok(counts)
}

pub(super) fn is_acknowledgement(content: &str, attachments: usize) -> bool {
	attachments == 0 && content.trim().chars().count() <= 20 && !content.contains('?')
}

const FIX_PHRASES: &[&[&str]] = &[
	&["works", "now"],
	&["working", "now"],
	&["it", "works"],
	&["works", "fine"],
	&["fixed"],
	&["solved"],
	&["resolved"],
	&["sorted"],
	&["figured", "it", "out"],
	&["you", "can", "close"],
	&["can", "be", "closed"],
	&["close", "this"],
	&["close", "the", "ticket"],
	&["all", "good"],
	&["nvm"],
	&["never", "mind"]
];
const FIX_DOUBTS: &[&str] = &[
	"not", "isn't", "isnt", "didn't", "didnt", "doesn't", "doesnt", "still", "can't",
	"cant", "won't", "wont", "but", "again", "anymore"
];
const FIX_MAX_CHARS: usize = 200;

pub(super) fn reads_like_fix(content: &str) -> bool {
	if content.contains('?') || content.chars().count() > FIX_MAX_CHARS {
		return false;
	}
	let lower = content.to_lowercase().replace('\u{2019}', "'");
	let words: Vec<&str> = lower
		.split(|character: char| !(character.is_alphanumeric() || character == '\''))
		.filter(|word| !word.is_empty())
		.collect();
	if words.iter().any(|word| FIX_DOUBTS.contains(word)) {
		return false;
	}
	FIX_PHRASES
		.iter()
		.any(|phrase| words.windows(phrase.len()).any(|window| window == *phrase))
}

fn discord_markup_len(rest: &str) -> Option<usize> {
	let end = rest.find('>')?;
	let inner = &rest[1..end];
	let id_only = |text: &str| !text.is_empty() && text.chars().all(|c| c.is_ascii_digit());
	let markup = if let Some(id) = inner
		.strip_prefix("@!")
		.or_else(|| inner.strip_prefix("@&"))
		.or_else(|| inner.strip_prefix('@'))
		.or_else(|| inner.strip_prefix('#'))
	{
		id_only(id)
	} else if let Some(stamp) = inner.strip_prefix("t:") {
		stamp
			.split(':')
			.next()
			.is_some_and(|number| id_only(number.trim_start_matches('-')))
	} else {
		let emoji = inner.strip_prefix("a:").unwrap_or(inner);
		emoji.strip_prefix(':').unwrap_or(emoji).rsplit_once(':').is_some_and(
			|(name, id)| {
				!name.is_empty()
					&& name.chars().all(|c| c.is_alphanumeric() || c == '_')
					&& id_only(id)
			}
		)
	};
	markup.then_some(end + 1)
}

fn without_discord_markup(line: &str) -> String {
	let mut out = String::with_capacity(line.len());
	let mut rest = line;
	while let Some(start) = rest.find('<') {
		out.push_str(&rest[..start]);
		rest = &rest[start..];
		match discord_markup_len(rest) {
			Some(len) => {
				out.push(' ');
				rest = &rest[len..];
			}
			None => {
				out.push('<');
				rest = &rest[1..];
			}
		}
	}
	out.push_str(rest);
	out
}

fn is_link(word: &str) -> bool {
	let lower = word
		.trim_start_matches(['<', '(', '['])
		.to_lowercase();
	lower.contains("://") || lower.starts_with("www.") || lower == "@everyone" || lower == "@here"
}

fn readable(line: &str) -> String {
	without_discord_markup(line)
		.split_whitespace()
		.filter(|word| !is_link(word))
		.collect::<Vec<_>>()
		.join(" ")
}

pub(super) fn subject_from(content: &str) -> String {
	let line = content
		.lines()
		.map(readable)
		.find(|line| line.chars().any(char::is_alphanumeric))
		.unwrap_or_default();
	let subject: String = line.chars().take(120).collect();
	if subject.is_empty() {
		copy::NEW_TICKET_SUBJECT.to_owned()
	} else {
		subject
	}
}

pub(super) fn subject_for(content: &str, agent: &SupportAgentSettings) -> String {
	if guardrails::has_phrase(content, &agent.self_harm_keywords) {
		copy::NEW_TICKET_SUBJECT.to_owned()
	} else {
		subject_from(content)
	}
}

#[cfg(test)]
mod tests {
	use super::{is_acknowledgement, reads_like_fix, subject_from};

	#[test]
	fn acknowledgements_are_short_with_no_question_or_file() {
		assert!(is_acknowledgement("thanks", 0));
		assert!(is_acknowledgement("ty 👍", 0));
		assert!(!is_acknowledgement("thanks", 1));
		assert!(!is_acknowledgement("is it fixed?", 0));
		assert!(!is_acknowledgement(
			"it still crashes when I open the menu",
			0
		));
	}

	#[test]
	fn fix_like_messages_are_short_sure_and_not_questions() {
		assert!(reads_like_fix("works now, thanks!"));
		assert!(reads_like_fix("Fixed it by updating Java"));
		assert!(reads_like_fix("you can close this"));
		assert!(reads_like_fix("nvm I figured it out"));
		assert!(!reads_like_fix("is it fixed?"));
		assert!(!reads_like_fix("still not fixed"));
		assert!(!reads_like_fix("I fixed the config but it crashes again"));
		assert!(!reads_like_fix("it doesn\u{2019}t work now"));
		assert!(!reads_like_fix("the game crashes when I open my inventory"));
		assert!(!reads_like_fix(&format!("fixed {}", "a".repeat(250))));
	}

	#[test]
	fn subjects_use_the_first_line_up_to_120_characters() {
		assert_eq!(subject_from("\n  Game crashes\nmore"), "Game crashes");
		assert_eq!(subject_from(&"a".repeat(200)).chars().count(), 120);
		assert_eq!(subject_from("   "), "New ticket");
		assert_eq!(subject_from("https://example.com/x"), "New ticket");
		assert_eq!(subject_from("<@1582034545883095322>"), "New ticket");
		assert_eq!(
			subject_from("<@!12> hi <#34> <:pepe:56> game crashes https://x.y"),
			"hi game crashes"
		);
		assert_eq!(subject_from("https://x.y\nCrash on start"), "Crash on start");
		assert_eq!(subject_from("a <b> c"), "a <b> c");
	}
}
