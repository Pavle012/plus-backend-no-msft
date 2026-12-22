use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State}
};
use chrono::Utc;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::{
	ApiState,
	mcp::untrusted::{Source, wrap},
	support::{
		SupportError,
		SupportResult,
		agent::{
			AgentCaller,
			AgentTicketPath,
			require_on,
			turns::{may_act, not_actionable}
		},
		screening::{self, Item, Mode, Probe},
		tickets
	}
};

const MAX_DIGEST_CHARS: usize = 64_000;

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ScreenDigest {
	text: String,
	attachment_id: Option<Uuid>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct DigestScreened {
	clean: bool,
	digest: Option<String>
}

pub(super) fn screen_doc(op: TransformOperation) -> TransformOperation {
	op.id("screenSupportAgentDigest")
		.summary("Screen a log digest")
		.description(
			"Screens Haiku's log digest before Sonnet or Opus sees it: the local \
			 filter, then the moderation classifier. Clean answers `{clean: true, \
			 digest}` with the digest escaped and wrapped as `<untrusted \
			 source=\"log\">`. A hit answers `{clean: false}`, writes a `screen` event \
			 and hands the ticket to a person with reason `screened`. Pass the log's \
			 `attachment_id` so one log flags once. `503 screening_unavailable` when \
			 the classifier can't answer: the turn fails like any other, without \
			 counting toward the circuit breaker. `409 not_agent_owned` when the agent \
			 can't act on the ticket."
		)
		.tag("support-agent")
}

pub(super) async fn screen(
	State(state): State<ApiState>,
	_caller: AgentCaller,
	Path(path): Path<AgentTicketPath>,
	Json(body): Json<ScreenDigest>
) -> SupportResult<Json<DigestScreened>> {
	let settings = state.settings.get();
	if body.text.trim().is_empty() {
		return Err(SupportError::invalid("text can't be empty"));
	}
	if body.text.chars().count() > MAX_DIGEST_CHARS {
		return Err(SupportError::unprocessable(
			"too_long",
			"A digest can be at most 64,000 characters"
		));
	}
	let ticket = tickets::by_id(&state.database, path.id)
		.await?
		.ok_or(SupportError::NotFound)?;
	require_on(&settings, &ticket)?;
	let now = Utc::now().fixed_offset();
	if !may_act(&ticket, now) {
		return Err(not_actionable(&ticket, now));
	}
	let item = Item::digest(body.attachment_id, &body.text);
	let probe = Probe::new(item.clone(), body.text.clone(), Mode::Full);
	let screened = screening::screen(&state, &ticket, vec![probe], true).await?;
	if screened.flagged > 0 {
		return Ok(Json(DigestScreened {
			clean: false,
			digest: None
		}));
	}
	if screened.pending > 0 {
		return Err(SupportError::ScreeningUnavailable);
	}
	let known = screening::Known::load(&state.database, &[&item]).await?;
	if known.seen(&item, &body.text) == screening::Seen::Withheld {
		return Ok(Json(DigestScreened {
			clean: false,
			digest: None
		}));
	}
	Ok(Json(DigestScreened {
		clean: true,
		digest: Some(wrap(Source::Log, &body.text))
	}))
}
