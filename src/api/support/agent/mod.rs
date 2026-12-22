pub(in crate::api) mod approvals;
pub(in crate::api) mod assign;
pub(in crate::api) mod audit;
pub(in crate::api) mod canary;
mod code;
mod drafts;
mod escalate;
pub(in crate::api) mod evals;
pub(in crate::api) mod events;
pub(in crate::api) mod fanout;
mod files;
pub(in crate::api) mod findings;
mod gaps;
pub(in crate::api) mod handoff;
pub(in crate::api::support) mod issues;
mod library;
pub(in crate::api) mod org_usage;
pub(in crate::api) mod pacing;
pub(in crate::api) mod quality;
pub(in crate::api) mod regression;
mod releases;
mod reply;
mod requests;
mod screen;
mod tickets;
pub(in crate::api) mod tracked;
pub(in crate::api) mod triage;
pub(in crate::api) mod turns;
mod update;
mod usage;
pub(in crate::api) mod watchdog;

pub(in crate::api) use turns::live;

use std::{
	net::IpAddr,
	sync::{
		Arc,
		atomic::{AtomicBool, AtomicI64, Ordering}
	}
};

use aide::{
	axum::{
		ApiRouter,
		routing::{delete_with, get_with, post_with, put_with}
	},
	generate::GenContext,
	openapi::{Operation, SecurityRequirement},
	operation::OperationInput
};
use axum::{extract::FromRequestParts, http::request::Parts};
use chrono::Utc;
use entities::support_tickets;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::api::{
	ApiState,
	api_tokens::{
		OPENAPI_SECURITY_NAME,
		ResolvedToken,
		SCOPE_SUPPORT_AGENT,
		TOKEN_HEADER
	},
	permissions::perm,
	rate_limit::{ClientAddress, address_key},
	settings::Settings,
	support::{SupportError, SupportResult, alerts, settings::AgentMode}
};

pub(in crate::api) const RUN_HEADER: &str = "x-agent-run";
const TOKEN_ALERT_GAP_SECS: i64 = 60;

static TOKEN_ALERT_OPEN: AtomicBool = AtomicBool::new(true);
static TOKEN_ALERT_AT: AtomicI64 = AtomicI64::new(0);

fn token_refused(state: &ApiState, parts: &Parts, error: &SupportError) {
	if !parts.headers.contains_key(RUN_HEADER) {
		return;
	}
	let now = Utc::now().timestamp();
	let last = TOKEN_ALERT_AT.load(Ordering::Relaxed);
	if now - last < TOKEN_ALERT_GAP_SECS
		|| TOKEN_ALERT_AT
			.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
			.is_err()
	{
		return;
	}
	TOKEN_ALERT_OPEN.store(true, Ordering::Relaxed);
	let state = state.clone();
	let reason = error.to_string();
	tokio::spawn(async move {
		if let Err(error) = pacing::raise_once(
			&state,
			alerts::AGENT_TOKEN_REJECTED,
			json!({ "reason": reason })
		)
		.await
		{
			tracing::warn!(%error, "couldn't raise the agent token alert");
		}
	});
}

fn token_accepted(state: &ApiState) {
	if !TOKEN_ALERT_OPEN.swap(false, Ordering::Relaxed) {
		return;
	}
	let state = state.clone();
	tokio::spawn(async move {
		if let Err(error) = pacing::settle(&state, alerts::AGENT_TOKEN_REJECTED).await {
			TOKEN_ALERT_OPEN.store(true, Ordering::Relaxed);
			tracing::warn!(%error, "couldn't settle the agent token alert");
		}
	});
}

#[derive(Debug, Clone)]
pub(in crate::api) struct AgentCaller {
	pub(in crate::api) run_id: Uuid,
	token: String,
	ip: IpAddr
}

impl OperationInput for AgentCaller {
	fn operation_input(_ctx: &mut GenContext, operation: &mut Operation) {
		operation.security.push(SecurityRequirement::from([(
			OPENAPI_SECURITY_NAME.to_owned(),
			Vec::new()
		)]));
		operation
			.extensions
			.insert("x-required-scope".into(), SCOPE_SUPPORT_AGENT.into());
	}
}

impl FromRequestParts<ApiState> for AgentCaller {
	type Rejection = SupportError;

	async fn from_request_parts(
		parts: &mut Parts,
		state: &ApiState
	) -> Result<Self, SupportError> {
		Self::from_parts(parts, state, true)
			.await
			.map(|(caller, _)| caller)
	}
}

impl AgentCaller {
	pub(super) async fn from_parts(
		parts: &mut Parts,
		state: &ApiState,
		require_on: bool
	) -> Result<(Self, Arc<ResolvedToken>), SupportError> {
		let token = parts
			.headers
			.get(TOKEN_HEADER)
			.and_then(|value| value.to_str().ok())
			.ok_or(SupportError::Forbidden(
				"Send the agent token as X-Api-Token"
			))?
			.to_owned();
		let Ok(ClientAddress(ip)) = ClientAddress::from_request_parts(parts, state).await;
		let ip = address_key(ip.unwrap_or(IpAddr::from([0, 0, 0, 0])));
		let caller = Self {
			run_id: Uuid::nil(),
			token,
			ip
		};
		let resolved = match caller.token(state).await {
			Ok(resolved) => {
				token_accepted(state);
				resolved
			}
			Err(error) => {
				token_refused(state, parts, &error);
				return Err(error);
			}
		};
		if require_on {
			Self::require_agent_on(state)?;
		}
		let run_id = parts
			.headers
			.get(RUN_HEADER)
			.and_then(|value| value.to_str().ok())
			.and_then(|value| Uuid::parse_str(value.trim()).ok())
			.filter(|id| !id.is_nil())
			.ok_or_else(|| SupportError::invalid("Send the run's UUID as X-Agent-Run"))?;
		Ok((Self { run_id, ..caller }, resolved))
	}

	pub(in crate::api) async fn check(&self, state: &ApiState) -> SupportResult<()> {
		self.token(state).await?;
		Self::require_agent_on(state)
	}

	fn require_agent_on(state: &ApiState) -> SupportResult<()> {
		if !state.settings.get().support_agent.any_on() {
			return Err(SupportError::Forbidden("The support agent is off"));
		}
		Ok(())
	}

	async fn token(&self, state: &ApiState) -> SupportResult<Arc<ResolvedToken>> {
		let resolved = state
			.api_tokens
			.resolve(&self.token, self.ip)
			.await
			.ok_or(SupportError::Forbidden("Invalid or revoked API token"))?;
		if !resolved.has_scope(SCOPE_SUPPORT_AGENT)
			|| resolved.permissions & perm::SUPPORT_AGENT == 0
		{
			return Err(SupportError::Forbidden(
				"This token can't use the support agent API"
			));
		}
		Ok(resolved)
	}
}

pub(super) fn ticket_mode(
	settings: &Settings,
	ticket: &support_tickets::Model
) -> AgentMode {
	settings
		.support_agent
		.effective_mode(ticket.category.as_deref(), &ticket.project_ids)
}

pub(super) fn require_on(
	settings: &Settings,
	ticket: &support_tickets::Model
) -> SupportResult<AgentMode> {
	match ticket_mode(settings, ticket) {
		AgentMode::Off => Err(SupportError::conflict(
			"agent_off",
			"The support agent is off for this ticket"
		)),
		mode => Ok(mode)
	}
}

/// Drafts pass, because staff read them before the player does.
pub(super) fn require_category(
	settings: &Settings,
	ticket: &support_tickets::Model,
	mode: AgentMode
) -> SupportResult<()> {
	if mode == AgentMode::Send
		&& settings
			.support_agent
			.needs_category(ticket.category.as_deref())
	{
		return Err(SupportError::conflict(
			"category_first",
			format!(
				"Set the ticket's category with update_ticket first, then try again. \
				 Categories: {}",
				settings.support.categories.join(", ")
			)
		));
	}
	Ok(())
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct AgentTicketPath {
	pub(super) id: Uuid
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct TurnPath {
	pub(super) id: Uuid,
	pub(super) turn_id: Uuid
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct HistoryPath {
	pub(super) ticket_id: Uuid
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route(
			"/agent/support/events",
			get_with(events::events, events::doc)
		)
		.api_route(
			"/agent/support/work",
			get_with(tickets::work, tickets::work_doc)
		)
		.api_route(
			"/agent/support/tickets/{id}",
			get_with(tickets::get, tickets::get_doc)
				.put_with(update::put, update::put_doc)
		)
		.api_route(
			"/agent/support/tickets/{id}/reply",
			post_with(reply::reply, reply::reply_doc)
		)
		.api_route(
			"/agent/support/tickets/{id}/requests",
			post_with(requests::add, requests::add_doc)
		)
		.api_route(
			"/agent/support/usage",
			post_with(usage::usage, usage::usage_doc)
		)
		.api_route(
			"/agent/support/eval-runs",
			post_with(evals::record, evals::record_doc)
		)
		.api_route(
			"/agent/support/tickets/{id}/turn/{turn_id}/key",
			post_with(usage::key_empty, usage::key_doc)
		)
		.api_route(
			"/admin/support/link-approvals",
			get_with(approvals::list, approvals::list_doc)
		)
		.api_route(
			"/admin/support/link-approvals/{id}",
			put_with(approvals::decide, approvals::decide_doc)
		)
		.api_route(
			"/admin/support/tickets/{id}/drafts/{message_id}/send",
			post_with(drafts::send, drafts::send_doc)
		)
		.api_route(
			"/agent/support/tickets/{id}/turn",
			post_with(turns::start, turns::start_doc)
		)
		.api_route(
			"/agent/support/tickets/{id}/turn/{turn_id}",
			delete_with(turns::end, turns::end_doc)
		)
		.api_route(
			"/agent/support/tickets/{id}/screen",
			post_with(screen::screen, screen::screen_doc)
		)
		.api_route(
			"/agent/support/tickets/{id}/note",
			post_with(tickets::note, tickets::note_doc)
		)
		.api_route(
			"/agent/support/tickets/{id}/handoff",
			post_with(tickets::handoff, tickets::handoff_doc)
		)
		.api_route(
			"/agent/support/tickets/{id}/escalate",
			post_with(escalate::escalate, escalate::escalate_doc)
		)
		.api_route(
			"/agent/support/tickets/{id}/release-watches",
			post_with(releases::add, releases::add_doc)
		)
		.api_route(
			"/agent/support/tickets/{id}/release-watches/{watch_id}",
			delete_with(releases::remove, releases::remove_doc)
		)
		.api_route(
			"/agent/support/tickets/{id}/incident",
			post_with(releases::incident, releases::incident_doc)
		)
		.api_route(
			"/agent/support/findings",
			get_with(findings::findings, findings::findings_doc)
				.post_with(findings::write, findings::write_doc)
		)
		.api_route(
			"/agent/support/tracked-issues",
			post_with(tracked::upsert, tracked::upsert_doc)
		)
		.api_route(
			"/agent/support/kb-gaps",
			post_with(gaps::kb_gap, gaps::kb_gap_doc)
		)
		.api_route(
			"/agent/support/incident-candidates",
			post_with(gaps::incident_candidate, gaps::incident_candidate_doc)
		)
		.api_route(
			"/agent/support/contacts/{ticket_id}/history",
			get_with(tickets::history, tickets::history_doc)
		)
		.api_route(
			"/agent/support/attachments/{id}/text",
			get_with(files::slice, files::slice_doc)
		)
		.api_route(
			"/agent/support/attachments/{id}/media",
			get_with(files::media, files::media_doc)
		)
		.api_route(
			"/agent/support/articles",
			get_with(library::articles, library::articles_doc)
		)
		.api_route(
			"/agent/support/articles/{id}",
			get_with(library::article, library::article_doc)
		)
		.api_route(
			"/agent/support/macros",
			get_with(library::macros, library::macros_doc)
		)
		.api_route(
			"/agent/support/macros/{id}",
			get_with(library::macro_one, library::macro_doc)
		)
		.api_route(
			"/agent/support/incidents",
			get_with(library::incidents, library::incidents_doc)
		)
		.api_route(
			"/agent/support/release-notes",
			get_with(library::notes, library::notes_doc)
		)
		.api_route(
			"/agent/support/projects",
			get_with(library::projects, library::projects_doc)
		)
		.api_route(
			"/agent/support/issues",
			get_with(issues::search, issues::search_doc)
		)
		.api_route(
			"/agent/support/tickets/{id}/issue",
			post_with(issues::file, issues::file_doc)
		)
		.api_route(
			"/agent/support/tickets/{id}/issue-link",
			post_with(issues::link, issues::link_doc)
		)
		.api_route(
			"/agent/support/code/search",
			get_with(code::search, code::search_doc)
		)
		.api_route(
			"/agent/support/code/file",
			get_with(code::file, code::file_doc)
		)
		.api_route(
			"/admin/support/agent/canary",
			get_with(canary::get, canary::get_doc)
				.put_with(canary::put, canary::put_doc)
				.delete_with(canary::delete, canary::delete_doc)
		)
		.api_route(
			"/admin/support/agent/canary/options",
			get_with(canary::options, canary::options_doc)
		)
		.api_route(
			"/admin/support/agent/canary/promote",
			post_with(canary::promote, canary::promote_doc)
		)
		.api_route(
			"/admin/support/reviews/{id}/regression-case",
			post_with(regression::add, regression::add_doc)
		)
		.api_route(
			"/admin/support/regression-cases",
			get_with(regression::list, regression::list_doc)
		)
		.api_route(
			"/admin/support/regression-cases/export",
			get_with(regression::export, regression::export_doc)
		)
		.api_route(
			"/admin/support/regression-cases/{id}",
			delete_with(regression::delete, regression::delete_doc)
		)
}
