use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode
};
use chrono::{TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAuthorKind,
		SupportDraftState,
		SupportLinkApprovalStatus,
		SupportMessageDelivery
	},
	support_agent_turns,
	support_contacts,
	support_link_approvals,
	support_messages,
	support_requests,
	support_test_builds,
	support_tickets
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	Set,
	TransactionTrait,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		support::{
			SupportError,
			SupportResult,
			agent::{
				AgentCaller,
				AgentTicketPath,
				drafts::{self, draft_mode},
				handoff::{self, Handoff, Outcome, hand_off},
				requests,
				require_category,
				require_on,
				tickets::checked_text,
				turns::hold_turn,
				update
			},
			contacts,
			events,
			guardrails::{self, Target},
			held::LINK_APPROVAL,
			kb::{article_for_link, cutoff, is_fresh},
			macros::{MacroActions, fill_player},
			messages::{self, NewMessage},
			persona,
			player::announce_messages,
			requests as ticket_requests,
			settings::SupportAgentSettings,
			staff::{
				events::StaffEvent,
				replies::{Reply, after_reply, send_reply}
			}
		}
	},
	utils::encryption::MessageCipher
};

pub(super) const HELD_REPLY: &str = "held_reply";
const GUARDRAIL: &str = "guardrail";
const APPLIED: &str = "applied";
const WAITING: &str = "waiting";

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct AgentReply {
	turn_id: Uuid,
	content: String,
	macro_id: Option<Uuid>,
	article_id: Option<Uuid>,
	#[serde(default)]
	macro_resolve: bool,
	#[serde(default)]
	offers_fix: bool
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Replied {
	message_id: i64,
	delivery: &'static str,
	#[serde(skip_serializing_if = "Option::is_none")]
	held: Option<&'static str>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	approval_ids: Vec<Uuid>,
	#[serde(skip_serializing_if = "Option::is_none")]
	macro_resolve: Option<&'static str>
}

pub(super) fn reply_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportAgentReply")
		.summary("Reply to the player")
		.description(
			"One reply per turn (`409 already_replied`). `409 category_first` in `send` \
			 mode when the default mode is off and the ticket has no category yet. \
			 In `send` mode the reply goes to the player after the guardrails: a mention, a request for secrets, \
			 a promise of money, items or a refund, or a build page that isn't this ticket's keeps the reply as \
			 an internal note and hands the ticket off (`409 guardrail`). A link off \
			 the allowlist holds the reply for staff approval and answers `delivery: \
			 held` with `held: link_approval` and `approval_ids`. In `shadow` and \
			 `draft` modes the reply is saved as an agent draft (`delivery: draft`) and \
			 the turn's later actions wait with it. `409 turn_stale` when the turn no \
			 longer holds the ticket, `422 too_long` over the message limit. \
			 `article_id` attaches a help article to the reply, kept on a draft until \
			 it's sent; an article older than the fresh cutoff is left off and the \
			 reply goes out without it. Without `article_id`, a `macro_id` whose \
			 Knowledgebase link points at a fresh article attaches that article. \
			 `{{player}}` in `content` becomes the player's name. `offers_fix` marks a \
			 reply that gives the player a fix or a step that should solve the problem; \
			 on Discord it carries the It's fixed and I fixed it myself buttons. Leave \
			 it false for questions and requests. `macro_resolve: true` with a `macro_id` \
			 whose only action is resolving resolves the ticket with the macro's \
			 resolution in the same write as the reply (`macro_resolve: applied`). A \
			 held reply or a draft carries the resolve and applies it only once it goes \
			 out (`macro_resolve: waiting`); it's dropped with the reply. The resolve \
			 passes the same checks as `updateSupportAgentTicket`, and the reply fails \
			 with it. On Discord a reply of two to six lines goes out as one message \
			 per line, spaced like typing: blank lines are dropped, a code block stays \
			 whole and the buttons go on the last. A player with several open tickets \
			 gets one message. It's still one reply, and one message in game."
		)
		.tag("support-agent")
}

pub(super) enum Check {
	Clean,
	Failed(&'static str),
	Approve(Vec<(String, Target)>)
}

pub(super) async fn check_links(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model,
	content: &str,
	agent: &SupportAgentSettings,
	public_url: &str
) -> SupportResult<Check> {
	if let Err(problem) = guardrails::check_agent_text(content, agent) {
		return Ok(Check::Failed(problem.code()));
	}
	let Some(links) = guardrails::links(content) else {
		return Ok(Check::Failed("unchecked"));
	};
	let mut approve = Vec::new();
	for link in links {
		let Some(target) = guardrails::target(&link) else {
			return Ok(Check::Failed("link"));
		};
		if let Some(build) = guardrails::build_page(&target, public_url) {
			let Some(build) = build else {
				return Ok(Check::Failed("build_link"));
			};
			let own = SupportTestBuilds::find_by_id(build)
				.filter(support_test_builds::Column::TicketId.eq(ticket.id))
				.filter(support_test_builds::Column::SentAt.is_not_null())
				.count(db)
				.await?;
			if own == 0 {
				return Ok(Check::Failed("build_link"));
			}
			continue;
		}
		if guardrails::allowed(&target, &agent.link_allowlist) {
			continue;
		}
		if !approve.iter().any(|(seen, _)| *seen == link) {
			approve.push((link, target));
		}
	}
	Ok(if approve.is_empty() {
		Check::Clean
	} else {
		Check::Approve(approve)
	})
}

pub(super) fn guardrail_failed() -> SupportError {
	SupportError::conflict(
		"guardrail",
		"The reply failed a guardrail, so it was kept as a note and the ticket went to \
		 a person"
	)
}

pub(super) async fn fail_guardrail(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	ticket: support_tickets::Model,
	message_id: i64,
	problem: &str,
	run_id: Option<Uuid>,
	turn_id: Option<Uuid>
) -> SupportResult<Outcome> {
	events::write(
		db,
		ticket.id,
		None,
		HELD_REPLY,
		json!({ "problem": problem, "message_id": message_id, "turn_id": turn_id })
	)
	.await?;
	hand_off(db, cipher, ticket, Handoff {
		reason: GUARDRAIL,
		note: None,
		run_id,
		turn_id,
		extra: json!({ "by": "backend", "problem": problem, "message_id": message_id })
	})
	.await
}

pub(super) async fn open_approvals(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	message_id: i64,
	links: Vec<(String, Target)>,
	agent: &SupportAgentSettings
) -> SupportResult<Vec<Uuid>> {
	let now = Utc::now().fixed_offset();
	let timeout = i64::try_from(agent.link_approval_timeout_secs)
		.ok()
		.and_then(TimeDelta::try_seconds)
		.unwrap_or(TimeDelta::minutes(10));
	let mut approval_ids = Vec::with_capacity(links.len());
	for (url, target) in links {
		let id = Uuid::now_v7();
		SupportLinkApprovals::insert(support_link_approvals::ActiveModel {
			id: Set(id),
			ticket_id: Set(ticket_id),
			message_id: Set(message_id),
			url: Set(url),
			host: Set(target.host),
			status: Set(SupportLinkApprovalStatus::Open),
			decided_by: Set(None),
			always_allow: Set(false),
			created_at: Set(now),
			expires_at: Set(now + timeout),
			decided_at: Set(None)
		})
		.exec(db)
		.await?;
		approval_ids.push(id);
	}
	events::write(
		db,
		ticket_id,
		None,
		LINK_APPROVAL,
		json!({ "action": "opened", "message_id": message_id, "approval_ids": approval_ids })
	)
	.await?;
	Ok(approval_ids)
}

pub(super) fn announce_approvals(
	state: &ApiState,
	ticket: &support_tickets::Model,
	message: &support_messages::Model,
	approval_ids: &[Uuid]
) {
	state
		.support_runtime
		.push()
		.link_approvals(ticket, approval_ids);
	let staff = state.support_runtime.staff_events();
	staff.message(ticket, message);
	staff.publish(StaffEvent {
		name: LINK_APPROVAL,
		ticket_id: ticket.id,
		appeal: false,
		data: json!({ "action": "opened", "message_id": message.id, "approval_ids": approval_ids })
	});
}

async fn mark_replied(db: &impl ConnectionTrait, turn_id: Uuid) -> SupportResult<()> {
	SupportAgentTurns::update_many()
		.col_expr(support_agent_turns::Column::Replied, Expr::value(true))
		.filter(support_agent_turns::Column::Id.eq(turn_id))
		.exec(db)
		.await?;
	Ok(())
}

async fn tell_files(
	state: &ApiState,
	ticket: &support_tickets::Model,
	contact: &support_contacts::Model,
	added: &[support_requests::Model]
) {
	if let Err(error) =
		ticket_requests::tell_discord(state, &state.database, ticket, contact, added)
			.await
	{
		tracing::warn!(%error, "couldn't send a support request to Discord");
	}
}

pub(super) async fn reply(
	State(state): State<ApiState>,
	caller: AgentCaller,
	Path(path): Path<AgentTicketPath>,
	Json(body): Json<AgentReply>
) -> SupportResult<(StatusCode, Json<Replied>)> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let agent = &settings.support_agent;
	let max_chars = settings.support.limits.max_message_chars;
	checked_text(&body.content, max_chars)?;
	let txn = state.database.begin().await?;
	let held = hold_turn(&txn, &settings, path.id, body.turn_id).await?;
	if held.turn.replied {
		return Err(SupportError::conflict(
			"already_replied",
			"This turn already sent its reply"
		));
	}
	let mode = require_on(&settings, &held.ticket)?;
	require_category(&settings, &held.ticket, mode)?;
	let picked = match body.macro_id {
		Some(macro_id) => Some(
			SupportMacros::find_by_id(macro_id)
				.one(&txn)
				.await?
				.ok_or_else(|| SupportError::invalid("Unknown macro"))?
		),
		None => None
	};
	let fresh_since = cutoff(settings.support_kb.fresh_since);
	let mut asked = None;
	if let Some(article_id) = body.article_id {
		let article = SupportKbArticles::find_by_id(article_id)
			.one(&txn)
			.await?
			.ok_or_else(|| SupportError::invalid("Unknown help article"))?;
		asked = Some(is_fresh(&article, fresh_since).then_some(article.id));
	}
	let resolve = match (&picked, body.macro_resolve) {
		(Some(found), true) => Some(
			update::macro_resolve(
				&txn,
				&settings,
				&held.ticket,
				&MacroActions::read(&found.actions)
			)
			.await?
		),
		(None, true) =>
			return Err(SupportError::invalid("macro_resolve needs a macro_id")),
		(_, false) => None
	};
	let article_id = match (asked, picked.and_then(|found| found.kb_url)) {
		(Some(id), _) => id,
		(None, Some(link)) => {
			let articles = SupportKbArticles::find().all(&txn).await?;
			article_for_link(&articles, &link)
				.filter(|article| is_fresh(article, fresh_since))
				.map(|article| article.id)
		}
		(None, None) => None
	};
	let contact = contacts::by_id(&txn, held.ticket.contact_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	let filled = fill_player(&body.content, &contact.display_name);
	let content = checked_text(&filled, max_chars)?;
	mark_replied(&txn, held.turn.id).await?;
	let asked_files = requests::unannounced(&txn, &held.turn).await?;
	let ticket = held.ticket;
	let new_message = |internal: bool| NewMessage {
		ticket_id: ticket.id,
		author_kind: Some(SupportAuthorKind::Agent),
		content,
		internal,
		macro_id: body.macro_id,
		article_id,
		agent_run_id: Some(caller.run_id),
		offers_fix: body.offers_fix,
		..Default::default()
	};

	if draft_mode(mode) {
		let message = messages::insert(&txn, cipher, new_message(true)).await?;
		let mut active: support_messages::ActiveModel = message.into();
		active.draft_state = Set(Some(SupportDraftState::Pending));
		active.draft_actions =
			Set(Some(json!({ "turn_id": held.turn.id, "actions": [] })));
		let message = active.update(&txn).await?;
		if let Some(fields) = &resolve {
			update::wait_with(
				&txn,
				cipher,
				&settings,
				ticket.clone(),
				fields,
				&message,
				caller.run_id
			)
			.await?;
		}
		events::write(
			&txn,
			ticket.id,
			None,
			drafts::EVENT,
			json!({ "action": "saved", "message_id": message.id, "turn_id": held.turn.id })
		)
		.await?;
		txn.commit().await?;
		let runtime = state.support_runtime.staff_events();
		runtime.message(&ticket, &message);
		runtime.ticket_updated(&ticket);
		return Ok((
			StatusCode::CREATED,
			Json(Replied {
				message_id: message.id,
				delivery: "draft",
				held: None,
				approval_ids: Vec::new(),
				macro_resolve: resolve.is_some().then_some(WAITING)
			})
		));
	}

	match check_links(
		&txn,
		&ticket,
		content,
		agent,
		state.support_runtime.public_url()
	)
	.await?
	{
		Check::Failed(problem) => {
			let message = messages::insert(&txn, cipher, new_message(true)).await?;
			let outcome = fail_guardrail(
				&txn,
				cipher,
				ticket,
				message.id,
				problem,
				Some(caller.run_id),
				Some(held.turn.id)
			)
			.await?;
			txn.commit().await?;
			state
				.support_runtime
				.staff_events()
				.message(outcome.ticket(), &message);
			tell_files(&state, outcome.ticket(), &contact, &asked_files).await;
			handoff::after(&state, &outcome).await;
			Err(guardrail_failed())
		}
		Check::Approve(links) => {
			let message = messages::insert(&txn, cipher, new_message(false)).await?;
			let mut active: support_messages::ActiveModel = message.into();
			active.delivery = Set(SupportMessageDelivery::Held);
			let message = active.update(&txn).await?;
			let approval_ids =
				open_approvals(&txn, ticket.id, message.id, links, agent).await?;
			if let Some(fields) = &resolve {
				update::wait_with(
					&txn,
					cipher,
					&settings,
					ticket.clone(),
					fields,
					&message,
					caller.run_id
				)
				.await?;
			}
			txn.commit().await?;
			announce_approvals(&state, &ticket, &message, &approval_ids);
			tell_files(&state, &ticket, &contact, &asked_files).await;
			Ok((
				StatusCode::ACCEPTED,
				Json(Replied {
					message_id: message.id,
					delivery: "held",
					held: Some(LINK_APPROVAL),
					approval_ids,
					macro_resolve: resolve.is_some().then_some(WAITING)
				})
			))
		}
		Check::Clean => {
			let files_ask = ticket_requests::discord_ask(
				&state,
				&txn,
				&ticket,
				&contact,
				&asked_files
			)
			.await?;
			let split_lines = persona::splits_lines(agent, persona::name(&ticket));
			let mut sent = send_reply(&txn, cipher, ticket, Reply {
				author_kind: SupportAuthorKind::Agent,
				author_user_id: None,
				card: None,
				content,
				macro_id: body.macro_id,
				article_id,
				agent_run_id: Some(caller.run_id),
				keep_status: false,
				offers_fix: body.offers_fix,
				files_ask,
				split_lines
			})
			.await?;
			let lines = match resolve.clone() {
				Some(fields) => {
					let applied = update::apply(
						&txn,
						cipher,
						&settings,
						sent.ticket.clone(),
						fields,
						Some(caller.run_id)
					)
					.await?;
					sent.ticket = applied.ticket;
					applied.lines
				}
				None => Vec::new()
			};
			txn.commit().await?;
			after_reply(&state, &sent).await;
			if !lines.is_empty() {
				state
					.support_runtime
					.staff_events()
					.messages(&sent.ticket, lines.iter());
				if let Some(user) = &sent.user {
					announce_messages(&state, user, &sent.ticket, lines).await;
				}
			}
			Ok((
				StatusCode::CREATED,
				Json(Replied {
					message_id: sent.message.id,
					delivery: "sent",
					held: None,
					approval_ids: Vec::new(),
					macro_resolve: resolve.is_some().then_some(APPLIED)
				})
			))
		}
	}
}
