pub(in crate::api) mod access;
mod agent_settings;
pub(in crate::api) mod attachments;
mod contacts;
pub(in crate::api) mod crashes;
mod escalation;
pub(in crate::api) mod events;
pub(in crate::api::support) mod exports;
mod handover;
mod images;
mod incidents;
pub(in crate::api::support) mod issue_admin;
pub(in crate::api::support) mod issues;
mod kb;
pub(in crate::api) mod macros;
mod needs_you;
mod notify;
mod ownership;
pub(in crate::api) mod pause;
mod privacy;
pub(in crate::api::support) mod projects;
pub(in crate::api::support) mod public_name;
mod release_notes;
mod releases;
pub(in crate::api) mod replies;
mod reviews;
mod rollout;
mod roster;
mod rules;
mod screening;
mod server;
mod split;
mod stats;
pub(in crate::api::support) mod test_builds;
pub(in crate::api) mod tickets;
mod tracked;
pub(in crate::api) mod views;

use aide::axum::{
	ApiRouter,
	routing::{delete_with, get_with, post_with, put_with}
};
use axum::extract::DefaultBodyLimit;
use schemars::JsonSchema;
use serde::Deserialize;
use uuid::Uuid;

use crate::api::ApiState;

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct TicketPath {
	pub(super) id: Uuid
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct MessagePath {
	pub(super) id: Uuid,
	pub(super) message_id: i64
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route(
			"/admin/support/tickets",
			get_with(tickets::list, tickets::list_doc)
		)
		.api_route(
			"/admin/support/tickets/{id}",
			get_with(tickets::get, tickets::get_doc)
				.put_with(tickets::put, tickets::put_doc)
		)
		.api_route(
			"/admin/support/tickets/{id}/claim",
			post_with(ownership::claim, ownership::claim_doc)
				.delete_with(ownership::release, ownership::release_doc)
		)
		.api_route(
			"/admin/support/tickets/{id}/takeover",
			post_with(ownership::take_over, ownership::takeover_doc)
		)
		.api_route(
			"/admin/support/tickets/{id}/hand-back",
			post_with(ownership::hand_back, ownership::hand_back_doc)
		)
		.api_route(
			"/admin/support/tickets/{id}/agent-pause",
			put_with(pause::pause, pause::pause_doc)
				.delete_with(pause::resume_now, pause::resume_doc)
		)
		.api_route(
			"/admin/support/messages/{id}/flag",
			post_with(reviews::flag, reviews::flag_doc)
		)
		.api_route(
			"/admin/support/reviews",
			get_with(reviews::list, reviews::list_doc)
		)
		.api_route(
			"/admin/support/reviews/{id}",
			put_with(reviews::put, reviews::put_doc)
		)
		.api_route(
			"/admin/support/agent/kb-gaps",
			get_with(reviews::gaps, reviews::gaps_doc)
		)
		.api_route(
			"/admin/support/agent/incident-candidates",
			get_with(reviews::candidates, reviews::candidates_doc)
		)
		.api_route(
			"/admin/support/agent/incident-candidates/{id}",
			delete_with(reviews::dismiss_candidate, reviews::dismiss_candidate_doc)
		)
		.api_route(
			"/admin/support/tickets/{id}/handover-request",
			post_with(handover::request, handover::request_doc)
		)
		.api_route(
			"/admin/support/tickets/{id}/handover-request/{request_id}/accept",
			post_with(handover::accept, handover::accept_doc)
		)
		.api_route(
			"/admin/support/tickets/{id}/handover-request/{request_id}/keep",
			post_with(handover::keep, handover::keep_doc)
		)
		.api_route(
			"/admin/support/tickets/{id}/messages",
			post_with(replies::post_message, replies::post_doc)
		)
		.api_route(
			"/admin/support/tickets/{id}/messages/{message_id}",
			put_with(replies::edit_message, replies::edit_doc)
				.delete_with(replies::delete_message, replies::delete_doc)
		)
		.api_route(
			"/admin/support/attachments/{id}/content",
			get_with(attachments::content, attachments::doc)
		)
		.api_route(
			"/admin/support/tickets/{id}/split",
			post_with(split::split, split::split_doc)
		)
		.api_route(
			"/admin/support/tickets/{id}/merge",
			post_with(split::merge, split::merge_doc)
		)
		.api_route(
			"/admin/support/contacts/{id}/block",
			put_with(contacts::block, contacts::block_doc)
				.delete_with(contacts::unblock, contacts::unblock_doc)
		)
		.api_route(
			"/admin/support/contacts/{id}/link",
			post_with(contacts::link_button, contacts::link_doc)
		)
		.api_route(
			"/admin/support/contacts/{id}/export",
			post_with(exports::start, exports::start_doc)
		)
		.api_route(
			"/admin/support/contacts/{id}/exports",
			get_with(exports::list, exports::list_doc)
		)
		.api_route(
			"/admin/support/exports/{id}",
			get_with(exports::get, exports::get_doc)
		)
		.api_route(
			"/admin/support/crashes",
			get_with(crashes::list, crashes::list_doc)
		)
		.api_route(
			"/admin/support/crashes/{fingerprint}",
			get_with(crashes::get, crashes::get_doc)
		)
		.api_route(
			"/admin/support/crashes/{fingerprint}/link",
			post_with(crashes::link, crashes::link_doc)
		)
		.api_route(
			"/admin/support/crashes/{fingerprint}/ignore",
			put_with(crashes::ignore, crashes::ignore_doc)
				.delete_with(crashes::unignore, crashes::unignore_doc)
		)
		.api_route(
			"/admin/support/tickets/{id}/github-issue",
			post_with(issues::file, issues::file_doc)
		)
		.api_route("/admin/support/stats", get_with(stats::stats, stats::doc))
		.api_route(
			"/admin/support/tickets/{id}/suggestions",
			get_with(rules::suggestions, rules::suggestions_doc)
		)
		.api_route(
			"/admin/support/macros",
			get_with(macros::list, macros::list_doc)
				.post_with(macros::post, macros::post_doc)
		)
		.api_route(
			"/admin/support/macros/{id}",
			get_with(macros::get, macros::get_doc)
				.put_with(macros::put, macros::put_doc)
				.delete_with(macros::delete, macros::delete_doc)
		)
		.api_route(
			"/admin/support/macros/{id}/render",
			get_with(macros::render, macros::render_doc)
		)
		.api_route(
			"/admin/support/rules",
			get_with(rules::list, rules::list_doc)
				.post_with(rules::post, rules::post_doc)
		)
		.api_route(
			"/admin/support/rules/test",
			post_with(rules::test, rules::test_doc)
		)
		.api_route(
			"/admin/support/rules/{id}",
			get_with(rules::get, rules::get_doc)
				.put_with(rules::put, rules::put_doc)
				.delete_with(rules::delete, rules::delete_doc)
		)
		.api_route(
			"/admin/support/kb/articles",
			get_with(kb::list, kb::list_doc)
		)
		.api_route(
			"/admin/support/kb/articles/{id}/confirm",
			post_with(kb::confirm, kb::confirm_doc)
		)
		.api_route("/admin/support/kb/sync", post_with(kb::sync, kb::sync_doc))
		.api_route(
			"/admin/support/kb/coverage",
			get_with(kb::coverage, kb::coverage_doc)
		)
		.api_route(
			"/admin/support/events",
			get_with(events::events, events::doc)
		)
		.api_route(
			"/admin/support/agent/settings",
			get_with(agent_settings::get, agent_settings::get_doc)
				.put_with(agent_settings::put, agent_settings::put_doc)
		)
		.api_route(
			"/admin/support/agent/status",
			get_with(rollout::status, rollout::status_doc)
		)
		.api_route(
			"/admin/support/agent/legal-check",
			post_with(rollout::legal_check, rollout::legal_check_doc)
		)
		.api_route(
			"/admin/support/agent/rollout",
			get_with(rollout::rollout, rollout::rollout_doc)
		)
		.api_route(
			"/admin/support/agent/rollout/persona-test/pick",
			post_with(rollout::pick, rollout::pick_doc)
		)
		.api_route(
			"/admin/support/tickets/{id}/screen-flags/{event_id}/clear",
			post_with(screening::clear, screening::clear_doc)
		)
		.api_route(
			"/admin/support/settings/history",
			get_with(agent_settings::history, agent_settings::history_doc)
		)
		.api_route(
			"/admin/support/settings/waits",
			get_with(agent_settings::waits, agent_settings::waits_doc)
				.patch_with(agent_settings::patch_waits, agent_settings::patch_waits_doc)
		)
		.api_route(
			"/admin/support/incidents/{id}/overflow/confirm",
			post_with(
				agent_settings::confirm_overflow,
				agent_settings::overflow_doc
			)
		)
		.api_route(
			"/admin/support/feed",
			get_with(notify::get_feed, notify::feed_doc)
		)
		.api_route(
			"/admin/support/me/status",
			get_with(notify::get_status, notify::get_status_doc)
				.put_with(notify::put_status, notify::put_status_doc)
		)
		.api_route(
			"/admin/support/me/public-name",
			get_with(public_name::get, public_name::get_doc)
				.put_with(public_name::put, public_name::put_doc)
		)
		.api_route(
			"/admin/support/staff",
			get_with(roster::list, roster::list_doc)
		)
		.api_route(
			"/admin/support/me/push",
			post_with(notify::subscribe, notify::subscribe_doc)
				.delete_with(notify::unsubscribe, notify::unsubscribe_doc)
		)
		.api_route(
			"/admin/support/tickets/{id}/watch",
			put_with(notify::watch, notify::watch_doc)
				.delete_with(notify::unwatch, notify::unwatch_doc)
		)
		.api_route(
			"/admin/support/tickets/{id}/escalate",
			post_with(escalation::escalate, escalation::escalate_doc)
				.delete_with(escalation::clear, escalation::clear_doc)
		)
		.api_route(
			"/admin/support/tickets/{id}/escalate/pass",
			post_with(escalation::pass, escalation::pass_doc)
		)
		.api_route(
			"/admin/support/projects",
			get_with(projects::list, projects::list_doc)
				.post_with(projects::post, projects::post_doc)
		)
		.api_route(
			"/admin/support/projects/{id}",
			get_with(projects::get, projects::get_doc)
				.put_with(projects::put, projects::put_doc)
				.delete_with(projects::delete, projects::delete_doc)
		)
		.api_route(
			"/admin/support/test-builds",
			get_with(test_builds::list, test_builds::list_doc)
				.post_with(test_builds::create, test_builds::create_doc)
		)
		.api_route(
			"/admin/support/test-builds/{id}",
			put_with(test_builds::update, test_builds::update_doc)
		)
		.api_route(
			"/admin/support/tickets/{id}/release-watches",
			get_with(releases::list, releases::list_doc)
				.post_with(releases::add, releases::add_doc)
		)
		.api_route(
			"/admin/support/tickets/{id}/release-watches/{watch_id}",
			delete_with(releases::remove, releases::remove_doc)
		)
		.api_route(
			"/admin/support/tickets/{id}/tracked-issues/{key}",
			put_with(tracked::put, tracked::put_doc)
				.delete_with(tracked::delete, tracked::delete_doc)
		)
		.api_route(
			"/admin/support/projects/{id}/shipped",
			post_with(releases::ship_project, releases::project_doc)
		)
		.api_route(
			"/admin/support/issues/{id}/shipped",
			post_with(releases::ship_issue, releases::issue_doc)
		)
		.api_route(
			"/admin/support/incidents",
			get_with(incidents::list, incidents::list_doc)
				.post_with(incidents::create, incidents::create_doc)
		)
		.api_route(
			"/admin/support/incidents/{id}",
			get_with(incidents::get, incidents::get_doc)
				.put_with(incidents::put, incidents::put_doc)
		)
		.api_route(
			"/admin/support/incidents/{id}/tickets",
			post_with(incidents::add_tickets, incidents::add_tickets_doc)
		)
		.api_route(
			"/admin/support/incidents/{id}/tickets/{ticket_id}",
			delete_with(incidents::detach, incidents::detach_doc)
		)
		.api_route(
			"/admin/support/incidents/{id}/fix",
			post_with(incidents::fix, incidents::fix_doc)
		)
		.api_route(
			"/admin/support/needs-you",
			get_with(needs_you::list, needs_you::list_doc)
		)
		.api_route(
			"/admin/support/needs-you/{id}/done",
			post_with(needs_you::done, needs_you::done_doc)
		)
		.api_route(
			"/admin/support/release-notes",
			get_with(release_notes::list, release_notes::list_doc)
		)
		.api_route(
			"/admin/support/privacy/deletions",
			post_with(privacy::delete, privacy::delete_doc)
		)
		.api_route(
			"/admin/support/discord/server",
			get_with(server::server, server::server_doc)
		)
		.api_route(
			"/admin/support/panel",
			get_with(server::get_panel, server::get_panel_doc)
				.post_with(server::post_panel, server::post_panel_doc)
		)
		.api_route(
			"/admin/support/pointer/settings",
			get_with(server::get_pointer, server::get_pointer_doc)
				.put_with(server::put_pointer, server::put_pointer_doc)
		)
		.api_route(
			"/admin/support/pointer/replies",
			get_with(server::replies, server::replies_doc)
		)
		.api_route(
			"/admin/support/pointer/replies/{id}/example",
			post_with(server::reply_example, server::reply_example_doc)
		)
		.api_route(
			"/admin/support/pointer/examples",
			get_with(server::list_examples, server::list_examples_doc)
				.post_with(server::post_example, server::post_example_doc)
		)
		.api_route(
			"/admin/support/pointer/examples/export",
			get_with(server::export, server::export_doc)
		)
		.api_route(
			"/admin/support/pointer/examples/{id}",
			put_with(server::put_example, server::put_example_doc)
				.delete_with(server::delete_example, server::delete_example_doc)
		)
		.merge(issue_admin::router())
		.merge(
			ApiRouter::new()
				.api_route(
					"/admin/support/tickets/{id}/images",
					post_with(images::upload, images::upload_doc)
				)
				.layer(DefaultBodyLimit::max(images::BODY_LIMIT))
		)
}
