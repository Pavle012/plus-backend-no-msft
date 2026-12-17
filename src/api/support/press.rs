use std::time::Duration;

use aide::axum::{ApiRouter, routing::post_with};
use axum::{Json, extract::State};
use chrono::{DateTime, FixedOffset, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportChoiceOutcome,
		SupportDeliveryKind,
		SupportExampleLabel,
		SupportExampleSource,
		SupportPointerActor,
		SupportPointerStatus
	},
	support_contacts,
	support_deliveries,
	support_pointer_replies,
	user
};
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	TransactionTrait,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::{
		SupportError,
		SupportResult,
		bridge::{BotReply, BridgeToken, announce_opened},
		choices::{self, Decided},
		contacts::{self, DiscordContact},
		copy,
		deliveries,
		discord::{self, Say},
		encrypted::PointerText,
		intake::Context,
		limits::{self, AltFacts, NewTicketCheck, Refusal},
		link,
		outage,
		panel,
		pointer::{self, NewExample},
		settings::SupportSettings,
		stream::{AckOutcome, AckWaiter, FORBIDDEN}
	}
};

const PRESS_WAIT: Duration = Duration::from_secs(10);
const CANNOT_DM: &str = "cannot_dm";
const SOURCE_PANEL: &str = "panel";
const SOURCE_POINTER: &str = "pointer";

#[derive(Debug, Deserialize, JsonSchema)]
struct ServerInteraction {
	discord_user_id: String,
	name: String,
	#[serde(default)]
	roles: Vec<String>,
	#[serde(default)]
	guild_joined_at: Option<DateTime<Utc>>,
	message_id: String,
	custom_id: String,
	#[serde(default)]
	locale: Option<String>
}

#[derive(Debug, Default, Serialize, JsonSchema)]
struct ServerInteractionResult {
	#[serde(skip_serializing_if = "Option::is_none")]
	ephemeral: Option<BotReply>,
	#[serde(skip_serializing_if = "Option::is_none")]
	delete_message_id: Option<String>
}

impl ServerInteractionResult {
	fn say(reply: BotReply) -> Json<Self> {
		Json(Self {
			ephemeral: Some(reply),
			delete_message_id: None
		})
	}
}

#[derive(Debug, PartialEq, Eq)]
enum ServerButton {
	PanelOpen,
	PointerOpen { pointer_id: Uuid, author_id: String },
	PointerNo { pointer_id: Uuid, author_id: String },
	Link { discord_user_id: String }
}

fn parse(custom_id: &str) -> Option<ServerButton> {
	if custom_id == panel::OPEN_ID {
		return Some(ServerButton::PanelOpen);
	}
	let mut parts = custom_id.splitn(3, ':');
	let kind = parts.next()?;
	let first = parts.next()?;
	let rest = parts.next();
	let pointer = || -> Option<(Uuid, String)> {
		let author_id = rest.filter(|id| !id.is_empty())?.to_owned();
		Some((Uuid::parse_str(first).ok()?, author_id))
	};
	Some(match kind {
		"pointer_open" => {
			let (pointer_id, author_id) = pointer()?;
			ServerButton::PointerOpen {
				pointer_id,
				author_id
			}
		}
		"pointer_no" => {
			let (pointer_id, author_id) = pointer()?;
			ServerButton::PointerNo {
				pointer_id,
				author_id
			}
		}
		"link" if rest.is_none() => ServerButton::Link {
			discord_user_id: first.to_owned()
		},
		_ => return None
	})
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route(
		"/support/bridge/discord/server-interaction",
		post_with(server_interaction, |op| {
			op.id("supportBridgeServerInteraction")
				.summary("A button press in the Polyfrost server")
				.description(
					"The support bot's server buttons: the panel's **Open a ticket** \
					 (`panel_open`), a pointer reply's **Open a ticket** \
					 (`pointer_open:{pointer_id}:{author_id}`) and **Not a question** \
					 (`pointer_no:{pointer_id}:{author_id}`), and **Link Minecraft \
					 account** inside a press's ephemeral. An **Open a ticket** press \
					 waits up to 10 seconds for its DM's ack before it answers, and a \
					 `cannot_dm` or `forbidden` ack gets the DMs-closed answer. \
					 `delete_message_id` tells the bot to delete its pointer reply."
				)
				.tag("support-bridge")
		})
	)
}

fn mention(discord_user_id: &str) -> String { format!("<@{discord_user_id}>") }

async fn server_interaction(
	State(state): State<ApiState>,
	_token: BridgeToken,
	Json(body): Json<ServerInteraction>
) -> SupportResult<Json<ServerInteractionResult>> {
	state.support_runtime.cipher()?;
	contacts::record_discord_facts(
		&state.database,
		&body.discord_user_id,
		Some(&body.name),
		body.guild_joined_at
	)
	.await?;
	let Some(button) = parse(&body.custom_id) else {
		return Ok(Json(ServerInteractionResult::default()));
	};
	match button {
		ServerButton::Link { discord_user_id } =>
			link_press(&state, &body, &discord_user_id).await,
		ServerButton::PanelOpen =>
			during_outage(&state, open(&state, &body, SOURCE_PANEL).await?).await,
		ServerButton::PointerOpen {
			pointer_id,
			author_id
		} => {
			let row = pointer_row(&state.database, pointer_id, &author_id).await?;
			if body.discord_user_id != author_id {
				let name = row
					.map(|row| row.author_name)
					.unwrap_or_else(|| mention(&author_id));
				return Ok(ServerInteractionResult::say(BotReply::text(
					copy::pointer_not_yours(&name)
				)));
			}
			if row.is_some() {
				SupportPointerReplies::update_many()
					.col_expr(
						support_pointer_replies::Column::OpenPressedAt,
						Expr::value(Utc::now().fixed_offset())
					)
					.filter(support_pointer_replies::Column::Id.eq(pointer_id))
					.filter(support_pointer_replies::Column::OpenPressedAt.is_null())
					.exec(&state.database)
					.await?;
			}
			during_outage(&state, open(&state, &body, SOURCE_POINTER).await?).await
		}
		ServerButton::PointerNo {
			pointer_id,
			author_id
		} => not_a_question(&state, &body, pointer_id, &author_id).await
	}
}

async fn during_outage(
	state: &ApiState,
	Json(result): Json<ServerInteractionResult>
) -> SupportResult<Json<ServerInteractionResult>> {
	let Some(outage) = outage::current(&state.database).await? else {
		return Ok(Json(result));
	};
	Ok(Json(ServerInteractionResult {
		ephemeral: result.ephemeral.map(|reply| outage.wrap(reply)),
		..result
	}))
}

async fn pointer_row(
	db: &impl ConnectionTrait,
	pointer_id: Uuid,
	author_id: &str
) -> Result<Option<support_pointer_replies::Model>, DbErr> {
	Ok(SupportPointerReplies::find_by_id(pointer_id)
		.one(db)
		.await?
		.filter(|row| row.author_discord_user_id == author_id))
}

async fn link_press(
	state: &ApiState,
	body: &ServerInteraction,
	discord_user_id: &str
) -> SupportResult<Json<ServerInteractionResult>> {
	if discord_user_id != body.discord_user_id {
		return Ok(Json(ServerInteractionResult::default()));
	}
	if let Some(DiscordContact::Linked { .. }) =
		contacts::resolve_discord(&state.database, discord_user_id, None, false).await?
	{
		return Ok(ServerInteractionResult::say(BotReply::text(
			copy::ALREADY_LINKED
		)));
	}
	let url = link::discord_link_url(&state.support_runtime, discord_user_id).await;
	Ok(ServerInteractionResult::say(BotReply {
		content: Some(copy::LINK_BUTTON_PROMPT.to_owned()),
		components: Some(json!([{
			"type": 1,
			"components": [deliveries::link_button(copy::OPEN_LINK, &url)],
		}])),
		update: false,
		..Default::default()
	}))
}

fn refusal_reply(
	refusal: &Refusal,
	settings: &SupportSettings,
	discord_user_id: &str
) -> Json<ServerInteractionResult> {
	let text = refusal.press_text(settings);
	ServerInteractionResult::say(match refusal {
		Refusal::AltAccount | Refusal::AltUnsolved => BotReply {
			content: Some(text),
			components: Some(json!([discord::link_row(discord_user_id)])),
			update: false,
			..Default::default()
		},
		_ => BotReply::text(text)
	})
}

async fn first_delivery(
	db: &impl ConnectionTrait,
	discord_user_id: &str,
	since: DateTime<FixedOffset>
) -> Result<Option<Uuid>, DbErr> {
	SupportDeliveries::find()
		.select_only()
		.column(support_deliveries::Column::Id)
		.filter(support_deliveries::Column::DiscordUserId.eq(discord_user_id))
		.filter(support_deliveries::Column::Kind.eq(SupportDeliveryKind::Deliver))
		.filter(support_deliveries::Column::CreatedAt.gte(since))
		.order_by_asc(support_deliveries::Column::CreatedAt)
		.order_by_asc(support_deliveries::Column::Id)
		.into_tuple()
		.one(db)
		.await
}

async fn delivered(waiter: Option<AckWaiter<'_>>) -> bool {
	let Some(waiter) = waiter else {
		return true;
	};
	!matches!(
		waiter.wait(PRESS_WAIT).await,
		Some(AckOutcome::Failed { error }) if error == CANNOT_DM || error == FORBIDDEN
	)
}

fn dm_answer(reached: bool) -> Json<ServerInteractionResult> {
	ServerInteractionResult::say(BotReply::text(if reached {
		copy::CHECK_DMS
	} else {
		copy::CANNOT_DM_PRESS
	}))
}

async fn open(
	state: &ApiState,
	body: &ServerInteraction,
	source: &'static str
) -> SupportResult<Json<ServerInteractionResult>> {
	let cipher = state.support_runtime.cipher()?;
	let all = state.settings.get();
	let settings = &all.support;
	let discord_user_id = body.discord_user_id.as_str();
	let hub = state.support_runtime.stream();
	let txn = state.database.begin().await?;
	let resolved =
		contacts::resolve_discord(&txn, discord_user_id, Some(&body.name), true)
			.await?
			.ok_or_else(|| SupportError::internal("couldn't create a support contact"))?;
	let user: Option<user::Model> = resolved.user().cloned();
	let contact = contacts::lock(&txn, resolved.into_contact().id)
		.await?
		.ok_or(SupportError::Unavailable)?;
	let alt = AltFacts {
		guild_joined_at: body.guild_joined_at.or_else(|| {
			contact
				.guild_joined_at
				.map(|joined| joined.with_timezone(&Utc))
		})
	};
	let refusal = limits::check_new_ticket(
		&txn,
		settings,
		&contact,
		user.as_ref(),
		NewTicketCheck {
			follow_up: false,
			open_cap: true,
			alt: Some(alt)
		}
	)
	.await?;
	if let Some(refusal) = refusal {
		txn.commit().await?;
		return Ok(refusal_reply(&refusal, settings, discord_user_id));
	}

	if let Some(choice) = choices::waiting_for(&txn, contact.id).await? {
		let context = Context {
			cipher,
			settings,
			agent: &all.support_agent,
			contact: &contact,
			user: user.as_ref(),
			alt: Some(alt)
		};
		let since = Utc::now().fixed_offset();
		let decided =
			choices::decide_as_new(&txn, &context, choice, SupportChoiceOutcome::New)
				.await?;
		let first = first_delivery(&txn, discord_user_id, since).await?;
		let waiter = first.map(|id| hub.expect_ack(id));
		txn.commit().await?;
		hub.wake();
		return match decided {
			Decided::Opened(opened) => {
				announce_opened(state, user.as_ref(), *opened, body.locale.as_deref())
					.await?;
				Ok(dm_answer(delivered(waiter).await))
			}
			Decided::Refused(refused) => {
				choices::delete_dropped(state, &refused.dropped_keys).await;
				Ok(refusal_reply(&refused.refusal, settings, discord_user_id))
			}
		};
	}

	let greeted = contact.panel_greeting.is_some();
	let mut greeting = None;
	if !greeted {
		let outage = outage::current(&txn).await?;
		let text = match &outage {
			Some(outage) => outage.before(copy::PANEL_GREETING),
			None => copy::PANEL_GREETING.to_owned()
		};
		let delivery_id = discord::say(&txn, cipher, discord_user_id, Say {
			components: outage
				.map(|outage| outage.with_rows(json!([])))
				.unwrap_or_else(|| json!([])),
			..Say::text(None, &text)
		})
		.await?;
		SupportContacts::update_many()
			.col_expr(
				support_contacts::Column::PanelGreeting,
				Expr::value(json!({
					"delivery_id": delivery_id,
					"source": source,
					"at": Utc::now(),
				}))
			)
			.filter(support_contacts::Column::Id.eq(contact.id))
			.exec(&txn)
			.await?;
		greeting = Some(delivery_id);
	}
	SupportContacts::update_many()
		.col_expr(
			support_contacts::Column::NewTicketAt,
			Expr::value(Utc::now().fixed_offset())
		)
		.filter(support_contacts::Column::Id.eq(contact.id))
		.exec(&txn)
		.await?;
	let waiter = greeting.map(|id| hub.expect_ack(id));
	txn.commit().await?;
	hub.wake();
	Ok(dm_answer(delivered(waiter).await))
}

async fn not_a_question(
	state: &ApiState,
	body: &ServerInteraction,
	pointer_id: Uuid,
	author_id: &str
) -> SupportResult<Json<ServerInteractionResult>> {
	let cipher = state.support_runtime.cipher()?;
	let settings = state.settings.get();
	let is_author = body.discord_user_id == author_id;
	let is_staff = body
		.roles
		.iter()
		.any(|role| settings.support.pointer.staff_roles.contains(role));
	let done = Json(ServerInteractionResult {
		ephemeral: None,
		delete_message_id: Some(body.message_id.clone())
	});
	if !is_author && !is_staff {
		let name = pointer_row(&state.database, pointer_id, author_id)
			.await?
			.map(|row| row.author_name)
			.unwrap_or_else(|| mention(author_id));
		return Ok(ServerInteractionResult::say(BotReply::text(
			copy::pointer_only(&name)
		)));
	}
	let txn = state.database.begin().await?;
	let Some(row) = SupportPointerReplies::find_by_id(pointer_id)
		.lock_exclusive()
		.one(&txn)
		.await?
		.filter(|row| row.author_discord_user_id == author_id)
	else {
		return Ok(done);
	};
	if row.status == SupportPointerStatus::Deleted {
		return Ok(done);
	}
	let now = Utc::now().fixed_offset();
	let mut example_id = None;
	if row.example_id.is_none() && row.content.is_some() {
		let text = PointerText::open(cipher, &row)?;
		let names = pointer::names_of(Some(&row.author_name), &text);
		let example = pointer::save_example(&txn, NewExample {
			label: SupportExampleLabel::No,
			text: text.content.as_deref().unwrap_or_default(),
			replied_to_text: text.replied_to_content.as_deref(),
			reply_to_author: row.reply_to_author,
			source: SupportExampleSource::NotAQuestion,
			created_by: None,
			names: &names
		})
		.await?;
		let claimed = SupportPointerReplies::update_many()
			.col_expr(
				support_pointer_replies::Column::ExampleId,
				Expr::value(example.id)
			)
			.filter(support_pointer_replies::Column::Id.eq(row.id))
			.filter(support_pointer_replies::Column::ExampleId.is_null())
			.exec(&txn)
			.await?;
		if claimed.rows_affected == 0 {
			SupportPointerExamples::delete_by_id(example.id)
				.exec(&txn)
				.await?;
		} else {
			example_id = Some(example.id);
		}
	}
	let mut active: support_pointer_replies::ActiveModel = row.into();
	active.status = Set(SupportPointerStatus::Deleted);
	active.not_a_question_at = Set(Some(now));
	active.not_a_question_by = Set(Some(
		if is_author {
			SupportPointerActor::Author
		} else {
			SupportPointerActor::Staff
		}
	));
	if let Some(example_id) = example_id {
		active.example_id = Set(Some(example_id));
	}
	active.update(&txn).await?;
	txn.commit().await?;
	Ok(done)
}

#[cfg(test)]
mod tests {
	use uuid::Uuid;

	use super::{ServerButton, parse};
	use crate::api::support::pointer::{no_id, open_id};

	#[test]
	fn server_button_ids_round_trip() {
		let pointer_id = Uuid::now_v7();
		assert_eq!(parse("panel_open"), Some(ServerButton::PanelOpen));
		assert_eq!(
			parse(&open_id(pointer_id, "123456789012345678")),
			Some(ServerButton::PointerOpen {
				pointer_id,
				author_id: "123456789012345678".to_owned()
			})
		);
		assert_eq!(
			parse(&no_id(pointer_id, "123456789012345678")),
			Some(ServerButton::PointerNo {
				pointer_id,
				author_id: "123456789012345678".to_owned()
			})
		);
		assert_eq!(
			parse("link:123456789012345678"),
			Some(ServerButton::Link {
				discord_user_id: "123456789012345678".to_owned()
			})
		);
		assert_eq!(parse(&format!("pointer_no:{}", pointer_id.simple())), None);
		assert_eq!(parse("pointer_open:nope:1"), None);
		assert_eq!(parse("cat:x:y"), None);
	}
}
