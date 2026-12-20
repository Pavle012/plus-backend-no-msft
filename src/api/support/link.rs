use std::{collections::HashSet, sync::Arc, time::Duration};

use aide::{
	axum::{
		ApiRouter,
		routing::{get_with, post_with}
	},
	transform::TransformOperation
};
use axum::{
	Json,
	extract::{Query, State},
	http::StatusCode,
	response::{Html, IntoResponse, Redirect, Response}
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	linked_account,
	prelude::*,
	sea_orm_active_enums::{
		LinkProvider,
		SupportChannel,
		SupportChoiceOutcome,
		SupportTicketStatus
	},
	support_alerts,
	support_contacts,
	support_dm_choices,
	support_events,
	support_messages,
	support_queued_messages,
	support_regression_cases,
	support_test_build_installs,
	support_tickets,
	support_uploads,
	user
};
use hmac::{Hmac, Mac};
use moka::future::Cache;
use rand::Rng as _;
use reqwest::Url;
use schemars::JsonSchema;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	QueryFilter,
	QuerySelect,
	Set,
	SqlErr,
	TransactionTrait,
	sea_query::{Expr, OnConflict}
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		v0::cosmetics::grant::grant_link_unlocks,
		support::{
			SupportError,
			SupportResult,
			SupportRuntime,
			agent::findings,
			alerts,
			choices,
			contacts,
			copy::{self, LinkPageText},
			deliveries::{self, Outgoing},
			events,
			outcomes,
			player::{SupportClient, SupportPlayer},
			realtime::{self, LinkNoticeKind, SupportPacketNotice},
			settings::SupportSettings,
			tickets::{self, Release}
		},
		v0::websocket::structs::ClientBoundPacket
	},
	database::DatabaseUserExt
};

const STATE_TTL: Duration = Duration::from_secs(15 * 60);
const CACHE_TTL: Duration = Duration::from_secs(60 * 60);
const MAX_SESSIONS: u64 = 50_000;
const CODE_LEN: usize = 6;
const CODE_ATTEMPTS: u8 = 5;
const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const PROVIDER_TIMEOUT: Duration = Duration::from_secs(10);
const LINK_PAGE: &str = include_str!("pages/link.html");
const NOT_ME_PAGE: &str = include_str!("pages/not_me.html");

#[derive(Clone, Debug)]
pub(in crate::api) enum LinkOrigin {
	Discord {
		discord_user_id: String
	},
	Game {
		user_id: i32,
		client: SupportClient
	}
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub(in crate::api) struct DiscordIdentity {
	pub(in crate::api) id: String,
	pub(in crate::api) username: String,
	pub(in crate::api) display_name: String,
	pub(in crate::api) avatar: Option<String>
}

impl DiscordIdentity {
	pub(in crate::api) fn avatar_url(id: &str, hash: Option<&str>) -> Option<String> {
		hash.map(|hash| {
			format!("https://cdn.discordapp.com/avatars/{id}/{hash}.png?size=128")
		})
	}
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
struct MinecraftIdentity {
	uuid: Uuid,
	name: String
}

#[derive(Debug)]
struct LinkSession {
	origin: LinkOrigin,
	created_at: DateTime<Utc>,
	discord: Option<DiscordIdentity>,
	minecraft: Option<MinecraftIdentity>,
	code: Option<String>,
	attempts: u8,
	finished: bool,
	linked: bool,
	refusal: Option<LinkPageText>
}

impl LinkSession {
	fn expired(&self) -> bool {
		TimeDelta::from_std(STATE_TTL)
			.map(|ttl| Utc::now() - self.created_at > ttl)
			.unwrap_or(true)
	}

	fn started_in_game(&self) -> bool { matches!(self.origin, LinkOrigin::Game { .. }) }

	fn closed(&self) -> bool { self.finished || self.expired() }
}

#[derive(Clone, Debug)]
pub(in crate::api) struct LinkSessions {
	sessions: Cache<String, Arc<Mutex<LinkSession>>>,
	game: Cache<i32, String>
}

impl LinkSessions {
	pub(in crate::api) fn new() -> Self {
		Self {
			sessions: Cache::builder()
				.time_to_live(CACHE_TTL)
				.max_capacity(MAX_SESSIONS)
				.build(),
			game: Cache::builder()
				.time_to_live(CACHE_TTL)
				.max_capacity(MAX_SESSIONS)
				.build()
		}
	}

	pub(in crate::api) async fn issue(&self, origin: LinkOrigin) -> String {
		let mut bytes = [0u8; 24];
		rand::rng().fill(&mut bytes);
		let state = URL_SAFE_NO_PAD.encode(bytes);
		if let LinkOrigin::Game { user_id, .. } = &origin {
			if let Some(previous) = self.game.get(user_id).await {
				self.sessions.invalidate(&previous).await;
			}
			self.game.insert(*user_id, state.clone()).await;
		}
		self.sessions
			.insert(
				state.clone(),
				Arc::new(Mutex::new(LinkSession {
					origin,
					created_at: Utc::now(),
					discord: None,
					minecraft: None,
					code: None,
					attempts: 0,
					finished: false,
					linked: false,
					refusal: None
				}))
			)
			.await;
		state
	}

	async fn get(&self, state: &str) -> Option<Arc<Mutex<LinkSession>>> {
		self.sessions.get(state).await
	}
}

fn link_url(runtime: &SupportRuntime, link_state: &str) -> String {
	format!("{}/support/link?state={link_state}", runtime.public_url())
}

pub(in crate::api) async fn discord_link_url(
	runtime: &SupportRuntime,
	discord_user_id: &str
) -> String {
	let link_state = runtime
		.links()
		.issue(LinkOrigin::Discord {
			discord_user_id: discord_user_id.to_owned()
		})
		.await;
	link_url(runtime, &link_state)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::api) enum DiscordLinkSource {
	DmButton,
	Game,
	AccountSettings,
	Admin,
	NotMe
}

#[derive(Debug)]
pub(in crate::api) enum LinkRefusal {
	DiscordTaken { minecraft: String },
	MinecraftTaken
}

impl LinkRefusal {
	pub(in crate::api) fn code(&self) -> &'static str {
		match self {
			Self::DiscordTaken { .. } => "discord_taken",
			Self::MinecraftTaken => "minecraft_taken"
		}
	}

	fn page(&self, discord: &str, minecraft: &str, from_game: bool) -> LinkPageText {
		match self {
			Self::DiscordTaken { minecraft: other } =>
				copy::link_page_discord_taken(discord, other),
			Self::MinecraftTaken => copy::link_page_minecraft_taken(minecraft, from_game)
		}
	}

	fn into_error(self) -> SupportError {
		let message = match &self {
			Self::DiscordTaken { .. } =>
				"That Discord account is linked to another player",
			Self::MinecraftTaken =>
				"This account is already linked to another Discord account",
		};
		SupportError::conflict(self.code(), message)
	}
}

pub(in crate::api) async fn check_discord_link(
	db: &impl ConnectionTrait,
	user_id: i32,
	discord_user_id: &str
) -> Result<Option<LinkRefusal>, DbErr> {
	if let Some(existing) = LinkedAccount::find()
		.filter(linked_account::Column::Provider.eq(LinkProvider::Discord))
		.filter(linked_account::Column::ProviderUserId.eq(discord_user_id))
		.one(db)
		.await?
		&& existing.user_id != user_id
	{
		let minecraft = User::find_by_id(existing.user_id)
			.one(db)
			.await?
			.map(|other| contacts::display_name(&other))
			.unwrap_or_else(|| existing.user_id.to_string());
		return Ok(Some(LinkRefusal::DiscordTaken { minecraft }));
	}
	if let Some(own) = contacts::discord_link_of(db, user_id).await?
		&& own.provider_user_id != discord_user_id
	{
		return Ok(Some(LinkRefusal::MinecraftTaken));
	}
	Ok(None)
}

struct MergeOutcome {
	contact: support_contacts::Model
}

async fn merge_discord_contact(
	db: &impl ConnectionTrait,
	user: &user::Model,
	discord: &DiscordIdentity
) -> Result<MergeOutcome, DbErr> {
	let contact = contacts::for_user(db, user).await?;
	let mut contact = contacts::lock(db, contact.id)
		.await?
		.ok_or_else(|| DbErr::RecordNotFound("support contact".to_owned()))?;
	let orphan = match contacts::by_discord(db, &discord.id)
		.await?
		.filter(|orphan| orphan.id != contact.id)
	{
		Some(orphan) => contacts::lock(db, orphan.id).await?,
		None => None
	};
	let mut discord_facts = None;

	if let Some(orphan) = orphan {
		discord_facts = Some((orphan.discord_username.clone(), orphan.guild_joined_at));
		let discord_tickets = SupportTickets::find()
			.filter(support_tickets::Column::ContactId.eq(orphan.id))
			.filter(support_tickets::Column::Status.ne(SupportTicketStatus::Closed))
			.all(db)
			.await?;
		SupportTickets::update_many()
			.col_expr(support_tickets::Column::ContactId, Expr::value(contact.id))
			.filter(support_tickets::Column::ContactId.eq(orphan.id))
			.exec(db)
			.await?;
		for ticket in &discord_tickets {
			events::write(
				db,
				ticket.id,
				None,
				"link",
				json!({
					"action": "merged",
					"from_contact": orphan.id,
					"discord_user_id": discord.id,
				})
			)
			.await?;
		}
		if choices::waiting_for(db, contact.id).await?.is_some()
			&& let Some(choice) = choices::waiting_for(db, orphan.id).await?
		{
			SupportMessages::update_many()
				.col_expr(support_messages::Column::AwaitingChoice, Expr::value(false))
				.filter(support_messages::Column::ChoiceId.eq(choice.id))
				.exec(db)
				.await?;
			let ticket_id = choice.ticket_id;
			let mut active: support_dm_choices::ActiveModel = choice.into();
			active.outcome = Set(Some(SupportChoiceOutcome::Same));
			active.decided_at = Set(Some(Utc::now().fixed_offset()));
			active.result_ticket_id = Set(Some(ticket_id));
			active.update(db).await?;
		}

		SupportQueuedMessages::update_many()
			.col_expr(
				support_queued_messages::Column::ContactId,
				Expr::value(contact.id)
			)
			.filter(support_queued_messages::Column::ContactId.eq(orphan.id))
			.exec(db)
			.await?;
		SupportDmChoices::update_many()
			.col_expr(
				support_dm_choices::Column::ContactId,
				Expr::value(contact.id)
			)
			.filter(support_dm_choices::Column::ContactId.eq(orphan.id))
			.exec(db)
			.await?;
		SupportTestBuildInstalls::update_many()
			.col_expr(
				support_test_build_installs::Column::ContactId,
				Expr::value(contact.id)
			)
			.filter(support_test_build_installs::Column::ContactId.eq(orphan.id))
			.exec(db)
			.await?;
		outcomes::move_contact(db, orphan.id, contact.id).await?;
		SupportUploads::update_many()
			.col_expr(support_uploads::Column::ContactId, Expr::value(contact.id))
			.filter(support_uploads::Column::ContactId.eq(orphan.id))
			.exec(db)
			.await?;
		SupportRegressionCases::update_many()
			.col_expr(
				support_regression_cases::Column::ContactId,
				Expr::value(contact.id)
			)
			.filter(support_regression_cases::Column::ContactId.eq(orphan.id))
			.exec(db)
			.await?;
		findings::move_contact(db, orphan.id, contact.id).await?;

		let dm_channel = orphan
			.discord_dm_channel_id
			.clone()
			.or(contact.discord_dm_channel_id.clone());
		let switcher = orphan
			.switcher_delivery_id
			.or(contact.switcher_delivery_id);
		let new_ticket_at = orphan.new_ticket_at.max(contact.new_ticket_at);
		let panel_greeting = orphan
			.panel_greeting
			.clone()
			.or(contact.panel_greeting.clone());
		let now = Utc::now();
		let active_until = |until: Option<DateTime<FixedOffset>>| {
			until.filter(|until| until.with_timezone(&Utc) > now)
		};
		let orphan_block = match (
			active_until(orphan.blocked_until),
			active_until(contact.blocked_until)
		) {
			(Some(theirs), Some(ours)) if theirs > ours =>
				Some((theirs, orphan.block_reason.clone())),
			(Some(theirs), None) => Some((theirs, orphan.block_reason.clone())),
			_ => None
		};
		SupportContacts::delete_by_id(orphan.id).exec(db).await?;
		let mut active: support_contacts::ActiveModel = contact.into();
		active.discord_dm_channel_id = Set(dm_channel);
		active.switcher_delivery_id = Set(switcher);
		active.new_ticket_at = Set(new_ticket_at);
		active.panel_greeting = Set(panel_greeting);
		if let Some((until, reason)) = orphan_block {
			active.blocked_until = Set(Some(until));
			active.block_reason = Set(reason);
		}
		contact = active.update(db).await?;
	}

	let mut active: support_contacts::ActiveModel = contact.into();
	active.discord_user_id = Set(Some(discord.id.clone()));
	if let Some((username, joined)) = discord_facts {
		active.discord_username = Set(username);
		active.guild_joined_at = Set(joined);
	}
	active.link_notice = Set(Some(json!({
		"kind": LinkNoticeKind::Linked,
		"discord_name": discord.username,
		"discord_avatar": discord.avatar,
		"at": Utc::now().fixed_offset(),
	})));
	let contact = active.update(db).await?;
	Ok(MergeOutcome { contact })
}

async fn attach_in_txn(
	db: &impl ConnectionTrait,
	runtime: &SupportRuntime,
	user: &user::Model,
	discord: &DiscordIdentity,
	source: DiscordLinkSource
) -> SupportResult<MergeOutcome> {
	let outcome = merge_discord_contact(db, user, discord).await?;
	let Ok(cipher) = runtime.cipher() else {
		return Ok(outcome);
	};
	if source == DiscordLinkSource::DmButton
		&& let Some(link) = contacts::discord_link_of(db, user.id).await?
	{
		deliveries::enqueue_message(db, cipher, Outgoing {
			discord_user_id: &discord.id,
			ticket_id: None,
			message_id: None,
			content: &copy::discord_linked(&discord.username),
			components: deliveries::rows(vec![deliveries::link_button(
				copy::NOT_ME,
				&not_me_url(runtime, &link)
			)]),
			extra: json!({})
		})
		.await?;
	}
	Ok(outcome)
}

async fn announce_link(state: &ApiState, user: &user::Model, outcome: MergeOutcome) {
	let notice = notice_for(state, &outcome.contact, user).await;
	realtime::to_player(state, user.minecraft_uuid, || {
		ClientBoundPacket::SupportLinkNoticeUpdated {
			notice: notice.clone()
		}
	})
	.await;
}

pub(in crate::api) async fn link_discord(
	state: &ApiState,
	user: &user::Model,
	discord: &DiscordIdentity,
	source: DiscordLinkSource
) -> SupportResult<()> {
	let txn = state.database.begin().await?;
	let contact = contacts::for_user(&txn, user).await?;
	contacts::lock(&txn, contact.id).await?;
	if let Some(refusal) = check_discord_link(&txn, user.id, &discord.id).await? {
		return Err(refusal.into_error());
	}
	let inserted = LinkedAccount::insert(linked_account::ActiveModel {
		user_id: Set(user.id),
		provider: Set(LinkProvider::Discord),
		provider_user_id: Set(discord.id.clone()),
		username: Set(Some(discord.username.clone())),
		linked_at: Set(Utc::now().fixed_offset())
	})
	.on_conflict(
		OnConflict::columns([
			linked_account::Column::UserId,
			linked_account::Column::Provider
		])
		.update_column(linked_account::Column::Username)
		.to_owned()
	)
	.exec_without_returning(&txn)
	.await;
	match inserted {
		Ok(_) => {}
		Err(error)
			if matches!(error.sql_err(), Some(SqlErr::UniqueConstraintViolation(_))) =>
		{
			return Err(LinkRefusal::DiscordTaken {
				minecraft: String::new()
			}
			.into_error());
		}
		Err(error) => return Err(error.into())
	}
	let outcome =
		attach_in_txn(&txn, &state.support_runtime, user, discord, source).await?;
	txn.commit().await?;
	// The link already stands, so a failed grant is only logged.
	if let Err(error) = grant_link_unlocks(state, LinkProvider::Discord, &[user.id]).await {
		tracing::warn!(%error, "couldn't grant cosmetics unlocked by linking Discord");
	}
	state.support_runtime.stream().wake();
	announce_link(state, user, outcome).await;
	Ok(())
}

pub(in crate::api) async fn after_discord_unlink(
	state: &ApiState,
	user: &user::Model,
	expected: Option<&linked_account::Model>,
	source: DiscordLinkSource
) -> SupportResult<Option<linked_account::Model>> {
	let settings = state.settings.get();
	let txn = state.database.begin().await?;
	let Some(unlinked) = unlink_in_txn(
		&txn,
		&state.support_runtime,
		&settings.support,
		user,
		expected,
		source
	)
	.await?
	else {
		return Ok(None);
	};
	txn.commit().await?;
	if let Some(detached) = &unlinked.detached {
		announce_unlink(state, user, detached).await;
	}
	Ok(Some(unlinked.removed))
}

pub(in crate::api) struct Unlinked {
	pub(in crate::api) removed: linked_account::Model,
	detached: Option<Detached>
}

pub(in crate::api) async fn unlink_in_txn(
	db: &impl ConnectionTrait,
	runtime: &SupportRuntime,
	settings: &SupportSettings,
	user: &user::Model,
	expected: Option<&linked_account::Model>,
	source: DiscordLinkSource
) -> SupportResult<Option<Unlinked>> {
	let contact = match contacts::by_user_id(db, user.id).await? {
		Some(contact) => contacts::lock(db, contact.id).await?,
		None => None
	};
	let Some(removed) = LinkedAccount::find_by_id((user.id, LinkProvider::Discord))
		.lock_exclusive()
		.one(db)
		.await?
	else {
		return Ok(None);
	};
	if let Some(expected) = expected
		&& (expected.provider_user_id != removed.provider_user_id
			|| expected.linked_at != removed.linked_at)
	{
		return Ok(None);
	}
	LinkedAccount::delete_by_id((user.id, LinkProvider::Discord))
		.exec(db)
		.await?;
	let detached = match contact {
		Some(contact) =>
			Some(
				detach_in_txn(db, runtime, settings, user, contact, &removed, source)
					.await?
			),
		None => None
	};
	Ok(Some(Unlinked { removed, detached }))
}

async fn announce_unlink(state: &ApiState, user: &user::Model, detached: &Detached) {
	let runtime = &state.support_runtime;
	runtime.stream().wake();
	if let Some(alert) = &detached.alert {
		alerts::announce(runtime, alert);
	}
	let changed = detached.ticket_ids.clone();
	if !changed.is_empty() {
		match SupportTickets::find()
			.filter(support_tickets::Column::Id.is_in(changed))
			.all(&state.database)
			.await
		{
			Ok(tickets) =>
				for ticket in &tickets {
					runtime.staff_events().ticket_updated(ticket);
				},
			Err(error) =>
				tracing::warn!(error = %error, "couldn't load detached support tickets"),
		}
	}
	let notice = notice_for(state, &detached.contact, user).await;
	realtime::to_player(state, user.minecraft_uuid, || {
		ClientBoundPacket::SupportLinkNoticeUpdated {
			notice: notice.clone()
		}
	})
	.await;
}

struct Detached {
	contact: support_contacts::Model,
	ticket_ids: Vec<Uuid>,
	alert: Option<support_alerts::Model>
}

async fn from_discord(
	db: &impl ConnectionTrait,
	contact_id: Uuid,
	removed: &linked_account::Model
) -> Result<Vec<support_tickets::Model>, DbErr> {
	let merged: HashSet<Uuid> = SupportEvents::find()
		.filter(support_events::Column::Kind.eq("link"))
		.filter(Expr::cust_with_values(
			"support_events.data->>'action' = 'merged' AND \
			 support_events.data->>'discord_user_id' = $1",
			[removed.provider_user_id.clone()]
		))
		.all(db)
		.await?
		.into_iter()
		.map(|event| event.ticket_id)
		.collect();
	let all = SupportTickets::find()
		.filter(support_tickets::Column::ContactId.eq(contact_id))
		.all(db)
		.await?;
	let splits: Vec<(Uuid, Uuid)> = SupportEvents::find()
		.filter(support_events::Column::Kind.eq("merge"))
		.filter(
			support_events::Column::TicketId
				.is_in(all.iter().map(|ticket| ticket.id).collect::<Vec<_>>())
		)
		.filter(Expr::cust("support_events.data->>'action' = 'split_from'"))
		.all(db)
		.await?
		.into_iter()
		.filter_map(|event| {
			let origin = event.data.get("ticket_id")?.as_str()?.parse().ok()?;
			Some((event.ticket_id, origin))
		})
		.collect();
	let mut came: HashSet<Uuid> = all
		.iter()
		.filter(|ticket| {
			merged.contains(&ticket.id)
				|| (ticket.source == SupportChannel::Discord
					&& ticket.created_at >= removed.linked_at)
		})
		.map(|ticket| ticket.id)
		.collect();
	loop {
		let before = came.len();
		for (split, origin) in &splits {
			if came.contains(origin) {
				came.insert(*split);
			}
		}
		if came.len() == before {
			break;
		}
	}
	Ok(all
		.into_iter()
		.filter(|ticket| {
			ticket.status != SupportTicketStatus::Closed && came.contains(&ticket.id)
		})
		.collect())
}

async fn discord_only_contact(
	db: &impl ConnectionTrait,
	discord_user_id: &str,
	name: &str,
	from: &support_contacts::Model
) -> Result<support_contacts::Model, DbErr> {
	let existing = match contacts::by_discord(db, discord_user_id).await? {
		Some(existing) if existing.user_id.is_none() =>
			contacts::lock(db, existing.id).await?,
		Some(stale) => {
			let mut active: support_contacts::ActiveModel = stale.into();
			active.discord_user_id = Set(None);
			active.update(db).await?;
			None
		}
		None => None
	};
	let dm_channel = from.discord_dm_channel_id.clone().or_else(|| {
		existing
			.as_ref()
			.and_then(|contact| contact.discord_dm_channel_id.clone())
	});
	let (blocked_until, block_reason) = match (
		existing.as_ref().and_then(|contact| contact.blocked_until),
		from.blocked_until
	) {
		(Some(own), Some(linked)) if own >= linked => (
			Some(own),
			existing
				.as_ref()
				.and_then(|contact| contact.block_reason.clone())
		),
		(_, Some(linked)) => (Some(linked), from.block_reason.clone()),
		(own, None) => (
			own,
			existing
				.as_ref()
				.and_then(|contact| contact.block_reason.clone())
		)
	};
	let panel_greeting = from.panel_greeting.clone().or_else(|| {
		existing
			.as_ref()
			.and_then(|contact| contact.panel_greeting.clone())
	});
	let discord_username = existing
		.as_ref()
		.and_then(|contact| contact.discord_username.clone())
		.or_else(|| from.discord_username.clone());
	let guild_joined_at = existing
		.as_ref()
		.and_then(|contact| contact.guild_joined_at)
		.or(from.guild_joined_at);
	match existing {
		Some(existing) => {
			let mut active: support_contacts::ActiveModel = existing.into();
			active.discord_dm_channel_id = Set(dm_channel);
			active.blocked_until = Set(blocked_until);
			active.block_reason = Set(block_reason);
			active.panel_greeting = Set(panel_greeting);
			active.discord_username = Set(discord_username);
			active.guild_joined_at = Set(guild_joined_at);
			active.update(db).await
		}
		None =>
			SupportContacts::insert(support_contacts::ActiveModel {
				id: Set(Uuid::now_v7()),
				discord_user_id: Set(Some(discord_user_id.to_owned())),
				display_name: Set(name.to_owned()),
				discord_dm_channel_id: Set(dm_channel),
				blocked_until: Set(blocked_until),
				block_reason: Set(block_reason),
				panel_greeting: Set(panel_greeting),
				discord_username: Set(discord_username),
				guild_joined_at: Set(guild_joined_at),
				created_at: Set(Utc::now().fixed_offset()),
				..Default::default()
			})
			.exec_with_returning(db)
			.await,
	}
}

async fn detach_in_txn(
	db: &impl ConnectionTrait,
	runtime: &SupportRuntime,
	settings: &SupportSettings,
	user: &user::Model,
	contact: support_contacts::Model,
	removed: &linked_account::Model,
	source: DiscordLinkSource
) -> SupportResult<Detached> {
	let discord_user_id = removed.provider_user_id.clone();
	let discord_name = removed
		.username
		.clone()
		.unwrap_or_else(|| discord_user_id.clone());
	let mut detach = from_discord(db, contact.id, removed).await?;

	let linked = contact.clone();
	let mut active: support_contacts::ActiveModel = contact.into();
	active.discord_user_id = Set(None);
	active.discord_username = Set(None);
	active.guild_joined_at = Set(None);
	active.discord_dm_channel_id = Set(None);
	active.active_ticket_id = Set(None);
	active.new_ticket_at = Set(None);
	active.switcher_delivery_id = Set(None);
	active.panel_greeting = Set(None);
	active.link_notice = Set(Some(json!({
		"kind": LinkNoticeKind::Unlinked,
		"discord_name": discord_name,
		"discord_avatar": Value::Null,
		"at": Utc::now().fixed_offset(),
	})));
	let contact = active.update(db).await?;

	let discord_contact =
		discord_only_contact(db, &discord_user_id, &discord_name, &linked).await?;
	let orphan_id = discord_contact.id;

	let orphan_waiting = choices::waiting_for(db, orphan_id).await?.is_some();
	for ticket in &mut detach {
		if orphan_waiting && !tickets::waiting_choices(db, ticket.id).await?.is_empty() {
			*ticket = tickets::reopen(
				db,
				ticket.clone(),
				None,
				"link",
				Some((
					SupportChoiceOutcome::Same,
					Release::new(runtime.cipher()?, settings)
				))
			)
			.await?
			.ticket;
		}
	}

	let ids: Vec<Uuid> = detach.iter().map(|ticket| ticket.id).collect();
	let ticket_ids = ids.clone();
	if !ids.is_empty() {
		SupportTickets::update_many()
			.col_expr(support_tickets::Column::ContactId, Expr::value(orphan_id))
			.filter(support_tickets::Column::Id.is_in(ids.clone()))
			.exec(db)
			.await?;
		SupportDmChoices::update_many()
			.col_expr(
				support_dm_choices::Column::ContactId,
				Expr::value(orphan_id)
			)
			.filter(support_dm_choices::Column::TicketId.is_in(ids.clone()))
			.exec(db)
			.await?;
		SupportQueuedMessages::update_many()
			.col_expr(
				support_queued_messages::Column::ContactId,
				Expr::value(orphan_id)
			)
			.filter(support_queued_messages::Column::TicketId.is_in(ids.clone()))
			.exec(db)
			.await?;
		outcomes::move_tickets(db, &ids, orphan_id).await?;
		findings::move_tickets(db, &ids, orphan_id).await?;
		SupportRegressionCases::update_many()
			.col_expr(
				support_regression_cases::Column::ContactId,
				Expr::value(orphan_id)
			)
			.filter(support_regression_cases::Column::TicketId.is_in(ids))
			.exec(db)
			.await?;
	}
	SupportQueuedMessages::update_many()
		.col_expr(
			support_queued_messages::Column::ContactId,
			Expr::value(orphan_id)
		)
		.filter(support_queued_messages::Column::ContactId.eq(contact.id))
		.filter(support_queued_messages::Column::TicketId.is_null())
		.filter(support_queued_messages::Column::Channel.eq(SupportChannel::Discord))
		.exec(db)
		.await?;
	let reason = match source {
		DiscordLinkSource::NotMe => "not_me",
		DiscordLinkSource::Admin => "admin_unlink",
		_ => "unlink"
	};
	for ticket in &detach {
		events::write(
			db,
			ticket.id,
			None,
			"link",
			json!({
				"action": "detached",
				"reason": reason,
				"discord_user_id": discord_user_id,
				"to_contact": orphan_id,
			})
		)
		.await?;
	}
	let cipher = runtime.cipher().ok();
	if source == DiscordLinkSource::NotMe
		&& let Some(cipher) = cipher
		&& discord_contact.discord_dm_channel_id.is_some()
	{
		deliveries::enqueue_message(db, cipher, Outgoing {
			discord_user_id: &discord_user_id,
			ticket_id: None,
			message_id: None,
			content: &copy::discord_unlinked_dm(
				&discord_name,
				&contacts::display_name(user)
			),
			components: json!([]),
			extra: json!({})
		})
		.await?;
	}
	let alert = if source == DiscordLinkSource::NotMe {
		Some(
			alerts::raise(
				db,
				alerts::NOT_ME_UNLINK,
				json!({
					"user_id": user.id,
					"minecraft_uuid": user.minecraft_uuid,
					"minecraft_name": contacts::display_name(user),
					"discord_user_id": discord_user_id,
					"discord_name": discord_name,
					"discord_contact_id": orphan_id,
					"ticket_ids": ticket_ids,
				})
			)
			.await?
		)
	} else {
		None
	};
	Ok(Detached {
		contact,
		ticket_ids,
		alert
	})
}

fn not_me_token(key: &[u8], link: &linked_account::Model) -> Option<String> {
	let mut nonce = [0u8; 12];
	rand::rng().fill(&mut nonce);
	let body = json!({
		"u": link.user_id,
		"d": link.provider_user_id,
		"l": link.linked_at.timestamp_micros(),
		"n": URL_SAFE_NO_PAD.encode(nonce),
	})
	.to_string();
	let body = URL_SAFE_NO_PAD.encode(body);
	let mut mac = Hmac::<Sha256>::new_from_slice(key).ok()?;
	mac.update(body.as_bytes());
	Some(format!(
		"{body}.{}",
		URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
	))
}

struct NotMeClaim {
	user_id: i32,
	discord_user_id: String,
	linked_at_micros: i64
}

fn verify_not_me(key: &[u8], token: &str) -> Option<NotMeClaim> {
	let (body, signature) = token.split_once('.')?;
	let mut mac = Hmac::<Sha256>::new_from_slice(key).ok()?;
	mac.update(body.as_bytes());
	mac.verify_slice(&URL_SAFE_NO_PAD.decode(signature).ok()?)
		.ok()?;
	let claim: Value =
		serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).ok()?).ok()?;
	Some(NotMeClaim {
		user_id: i32::try_from(claim.get("u")?.as_i64()?).ok()?,
		discord_user_id: claim.get("d")?.as_str()?.to_owned(),
		linked_at_micros: claim.get("l")?.as_i64()?
	})
}

fn not_me_url(runtime: &SupportRuntime, link: &linked_account::Model) -> String {
	format!(
		"{}/support/link/not-me?t={}",
		runtime.public_url(),
		not_me_token(runtime.token_key(), link).unwrap_or_default()
	)
}

async fn claimed_link(
	state: &ApiState,
	token: &str
) -> SupportResult<(linked_account::Model, user::Model)> {
	let expired = || SupportError::gone("expired", "This link has expired");
	let claim =
		verify_not_me(state.support_runtime.token_key(), token).ok_or_else(expired)?;
	let link = contacts::discord_link_of(&state.database, claim.user_id)
		.await?
		.filter(|link| {
			link.provider_user_id == claim.discord_user_id
				&& link.linked_at.timestamp_micros() == claim.linked_at_micros
		})
		.ok_or_else(expired)?;
	let user = User::find_by_id(link.user_id)
		.one(&state.database)
		.await?
		.ok_or_else(expired)?;
	Ok((link, user))
}

pub(in crate::api) async fn notice_for(
	state: &ApiState,
	contact: &support_contacts::Model,
	user: &user::Model
) -> Option<SupportPacketNotice> {
	let stored = contact.link_notice.as_ref()?;
	let kind: LinkNoticeKind =
		serde_json::from_value(stored.get("kind")?.clone()).ok()?;
	let at = stored
		.get("at")
		.and_then(|at| serde_json::from_value::<DateTime<FixedOffset>>(at.clone()).ok())
		.unwrap_or(contact.created_at);
	let not_me_url = match kind {
		LinkNoticeKind::Linked => contacts::discord_link_of(&state.database, user.id)
			.await
			.ok()
			.flatten()
			.map(|link| not_me_url(&state.support_runtime, &link)),
		LinkNoticeKind::Unlinked => None
	};
	let discord_name = stored
		.get("discord_name")
		.and_then(Value::as_str)
		.unwrap_or_default()
		.to_owned();
	let text = match kind {
		LinkNoticeKind::Linked => copy::discord_linked(&discord_name),
		LinkNoticeKind::Unlinked => copy::discord_unlinked_in_game(&discord_name)
	};
	Some(SupportPacketNotice {
		kind,
		discord_name,
		text,
		discord_avatar: stored
			.get("discord_avatar")
			.and_then(Value::as_str)
			.map(str::to_owned),
		at,
		not_me_url
	})
}

#[derive(Debug, Serialize, JsonSchema)]
struct StartResponse {
	url: String
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ConfirmRequest {
	code: String
}

fn start_doc(op: TransformOperation) -> TransformOperation {
	op.id("startSupportLink")
		.summary("Start linking Discord from the game or launcher")
		.description(
			"Returns the link page to open in the browser. The page signs in with \
			 Discord, then shows a 6-character code that the player enters in the \
			 client that started the flow. `SupportLinkPending` goes to that client \
			 when the code is ready."
		)
		.tag("support")
}

fn confirm_doc(op: TransformOperation) -> TransformOperation {
	op.id("confirmSupportLink")
		.summary("Finish a game-side Discord link with the code from the page")
		.description("`409 wrong_code` or `409 expired` when the code doesn't match.")
		.tag("support")
}

fn notice_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportLinkNotice")
		.summary("The account-level Discord link line for the Support page")
		.description(
			"`204` when there's no notice. `not_me_url` carries a fresh one-use token \
			 on each read for `kind: linked`."
		)
		.tag("support")
}

fn dismiss_doc(op: TransformOperation) -> TransformOperation {
	op.id("dismissSupportLinkNotice")
		.summary("Dismiss the Discord link line")
		.tag("support")
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/support/link/start", post_with(start, start_doc))
		.api_route("/support/link/confirm", post_with(confirm, confirm_doc))
		.api_route(
			"/support/link-notice",
			get_with(get_notice, notice_doc).delete_with(dismiss_notice, dismiss_doc)
		)
}

async fn start(
	State(state): State<ApiState>,
	player: SupportPlayer
) -> SupportResult<Json<StartResponse>> {
	state.support_runtime.cipher()?;
	if state.discord.is_none() {
		return Err(SupportError::Unavailable);
	}
	let link_state = state
		.support_runtime
		.links()
		.issue(LinkOrigin::Game {
			user_id: player.user.id,
			client: player.client
		})
		.await;
	Ok(Json(StartResponse {
		url: link_url(&state.support_runtime, &link_state)
	}))
}

async fn confirm(
	State(state): State<ApiState>,
	player: SupportPlayer,
	Json(body): Json<ConfirmRequest>
) -> SupportResult<StatusCode> {
	let expired = || {
		SupportError::conflict(
			"expired",
			"This code has expired. Press Link Discord again."
		)
	};
	let links = state.support_runtime.links();
	let link_state = links.game.get(&player.user.id).await.ok_or_else(expired)?;
	let session = links.get(&link_state).await.ok_or_else(expired)?;
	let mut session = session.lock().await;
	if session.closed() {
		return Err(expired());
	}
	let (Some(code), Some(discord)) = (session.code.clone(), session.discord.clone())
	else {
		return Err(expired());
	};
	if !code.eq_ignore_ascii_case(body.code.trim()) {
		session.attempts += 1;
		if session.attempts >= CODE_ATTEMPTS {
			session.finished = true;
			return Err(expired());
		}
		return Err(SupportError::conflict(
			"wrong_code",
			"That code doesn't match. Check the code on the page and try again."
		));
	}
	session.finished = true;
	links.game.invalidate(&player.user.id).await;
	if let Err(error) =
		link_discord(&state, &player.user, &discord, DiscordLinkSource::Game).await
	{
		if let SupportError::Conflict { .. } = &error
			&& let Some(refusal) =
				check_discord_link(&state.database, player.user.id, &discord.id).await?
		{
			session.refusal = Some(refusal.page(
				&discord.username,
				&contacts::display_name(&player.user),
				true
			));
		}
		return Err(error);
	}
	session.linked = true;
	Ok(StatusCode::NO_CONTENT)
}

async fn get_notice(
	State(state): State<ApiState>,
	player: SupportPlayer
) -> SupportResult<Response> {
	let Some(contact) = contacts::by_user_id(&state.database, player.user.id).await?
	else {
		return Ok(StatusCode::NO_CONTENT.into_response());
	};
	Ok(match notice_for(&state, &contact, &player.user).await {
		Some(notice) => Json(notice).into_response(),
		None => StatusCode::NO_CONTENT.into_response()
	})
}

async fn dismiss_notice(
	State(state): State<ApiState>,
	player: SupportPlayer
) -> SupportResult<StatusCode> {
	if let Some(contact) = contacts::by_user_id(&state.database, player.user.id).await?
		&& contact.link_notice.is_some()
	{
		let mut active: support_contacts::ActiveModel = contact.into();
		active.link_notice = Set(None);
		active.update(&state.database).await?;
		realtime::to_player(&state, player.user.minecraft_uuid, || {
			ClientBoundPacket::SupportLinkNoticeUpdated { notice: None }
		})
		.await;
	}
	Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize, JsonSchema)]
struct StateQuery {
	state: String
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DiscordCallbackQuery {
	code: Option<String>,
	state: String
}

#[derive(Debug, Deserialize, JsonSchema)]
struct MinecraftRequest {
	state: String,
	user_hash: String,
	xsts_token: String
}

#[derive(Debug, Deserialize, JsonSchema)]
struct LinkRequest {
	state: String
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum PageStep {
	DiscordSignIn,
	MicrosoftSignIn,
	Confirm,
	Code,
	Done,
	Refused
}

#[derive(Debug, Serialize, JsonSchema)]
struct MicrosoftConfig {
	client_id: String,
	redirect_uri: String
}

#[derive(Debug, Serialize, JsonSchema)]
struct SessionView {
	step: PageStep,
	from_game: bool,
	discord: Option<DiscordIdentity>,
	minecraft: Option<MinecraftIdentity>,
	heading: Option<String>,
	text: Option<String>,
	code: Option<String>,
	microsoft: Option<MicrosoftConfig>
}

impl SessionView {
	fn refused(page: LinkPageText, from_game: bool) -> Self {
		Self {
			step: PageStep::Refused,
			from_game,
			discord: None,
			minecraft: None,
			heading: Some(page.heading),
			text: Some(page.text),
			code: None,
			microsoft: None
		}
	}
}

#[derive(Debug, Deserialize, JsonSchema)]
struct NotMeQuery {
	t: String
}

#[derive(Debug, Deserialize, JsonSchema)]
struct NotMeRequest {
	t: String
}

#[derive(Debug, Serialize, JsonSchema)]
struct NotMeInfo {
	discord_name: String,
	discord_id: String,
	discord_avatar: Option<String>,
	minecraft_name: String,
	minecraft_uuid: Uuid
}

fn page_doc(op: TransformOperation) -> TransformOperation {
	op.summary("Support link page").tag("support-pages")
}

fn not_me_page_doc(op: TransformOperation) -> TransformOperation {
	op.summary("Support Not me page").tag("support-pages")
}

fn session_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportLinkSession")
		.summary("The link page's current step")
		.tag("support-pages")
}

fn press_doc(op: TransformOperation) -> TransformOperation {
	op.id("pressSupportLink")
		.summary("The Link button on the link page")
		.description(
			"From a Discord DM this saves the link. From the game it shows the \
			 6-character code instead, and the game finishes the link."
		)
		.tag("support-pages")
}

fn discord_doc(op: TransformOperation) -> TransformOperation {
	op.id("startSupportLinkDiscord")
		.summary("Sign in with Discord for the link page")
		.tag("support-pages")
}

fn discord_callback_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportLinkDiscordCallback")
		.summary("Discord OAuth2 redirect target for the link page")
		.tag("support-pages")
}

fn minecraft_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportLinkMinecraft")
		.summary("Trade the page's Xbox sign-in for the Minecraft profile")
		.tag("support-pages")
}

fn not_me_info_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportNotMe")
		.summary("The two accounts the Not me page asks about")
		.description("`410 expired` once the link is gone or the token is bad.")
		.tag("support-pages")
}

fn not_me_doc(op: TransformOperation) -> TransformOperation {
	op.id("supportNotMe")
		.summary("Unlink from the Not me page")
		.description("`410 expired` once the link is gone or the token is bad.")
		.tag("support-pages")
}

pub(super) fn public_router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route(
			"/support/link",
			get_with(link_page, page_doc).post_with(press_link, press_doc)
		)
		.api_route("/support/link/microsoft", get_with(link_page, page_doc))
		.api_route("/support/link/session", get_with(session_view, session_doc))
		.api_route(
			"/support/link/discord",
			get_with(discord_redirect, discord_doc)
		)
		.api_route(
			"/support/link/discord/callback",
			get_with(discord_callback, discord_callback_doc)
		)
		.api_route(
			"/support/link/minecraft",
			post_with(minecraft_step, minecraft_doc)
		)
		.api_route(
			"/support/link/not-me",
			get_with(not_me_page, not_me_page_doc).post_with(not_me_unlink, not_me_doc)
		)
		.api_route(
			"/support/link/not-me/info",
			get_with(not_me_info, not_me_info_doc)
		)
}

async fn link_page() -> Html<&'static str> { Html(LINK_PAGE) }

async fn not_me_page() -> Html<&'static str> { Html(NOT_ME_PAGE) }

async fn view_of(state: &ApiState, session: &LinkSession) -> SupportResult<SessionView> {
	let from_game = session.started_in_game();
	if let Some(refusal) = &session.refusal {
		return Ok(SessionView::refused(refusal.clone(), from_game));
	}
	let minecraft = match &session.origin {
		LinkOrigin::Game { user_id, .. } => User::find_by_id(*user_id)
			.one(&state.database)
			.await?
			.map(|user| MinecraftIdentity {
				uuid: user.minecraft_uuid,
				name: contacts::display_name(&user)
			}),
		LinkOrigin::Discord { .. } => session.minecraft.clone()
	};
	if session.linked {
		return Ok(SessionView {
			step: PageStep::Done,
			from_game,
			discord: session.discord.clone(),
			minecraft,
			heading: None,
			text: None,
			code: None,
			microsoft: None
		});
	}
	if session.finished {
		return Ok(SessionView::refused(
			copy::link_page_used(from_game),
			from_game
		));
	}
	if session.expired() {
		return Ok(SessionView::refused(
			copy::link_page_expired(from_game),
			from_game
		));
	}
	let step = if session.code.is_some() {
		PageStep::Code
	} else if session.discord.is_none() {
		PageStep::DiscordSignIn
	} else if minecraft.is_none() {
		PageStep::MicrosoftSignIn
	} else {
		PageStep::Confirm
	};
	Ok(SessionView {
		step,
		from_game,
		discord: session.discord.clone(),
		minecraft,
		heading: None,
		text: None,
		code: session.code.clone(),
		microsoft: (step == PageStep::MicrosoftSignIn).then(|| MicrosoftConfig {
			client_id: state.support_runtime.microsoft_client_id().to_owned(),
			redirect_uri: format!(
				"{}/support/link/microsoft",
				state.support_runtime.public_url()
			)
		})
	})
}

async fn session_view(
	State(state): State<ApiState>,
	Query(query): Query<StateQuery>
) -> SupportResult<Json<SessionView>> {
	let Some(session) = state.support_runtime.links().get(&query.state).await else {
		return Ok(Json(SessionView::refused(
			copy::link_page_expired(false),
			false
		)));
	};
	let session = session.lock().await;
	Ok(Json(view_of(&state, &session).await?))
}

fn discord_redirect_uri(runtime: &SupportRuntime) -> String {
	format!("{}/support/link/discord/callback", runtime.public_url())
}

fn back_to_page(link_state: &str) -> Redirect {
	Redirect::to(&format!("/support/link?state={link_state}"))
}

async fn discord_redirect(
	State(state): State<ApiState>,
	Query(query): Query<StateQuery>
) -> SupportResult<Redirect> {
	let discord = state.discord.as_ref().ok_or(SupportError::Unavailable)?;
	if state
		.support_runtime
		.links()
		.get(&query.state)
		.await
		.is_none()
	{
		return Ok(back_to_page(&query.state));
	}
	let url = Url::parse_with_params("https://discord.com/oauth2/authorize", [
		("client_id", discord.client_id()),
		("response_type", "code"),
		("scope", "identify"),
		(
			"redirect_uri",
			discord_redirect_uri(&state.support_runtime).as_str()
		),
		("state", query.state.as_str())
	])
	.map_err(|error| SupportError::internal(error.to_string()))?;
	Ok(Redirect::to(url.as_str()))
}

#[derive(Deserialize)]
struct DiscordToken {
	access_token: String
}

#[derive(Deserialize)]
struct DiscordUser {
	id: String,
	username: String,
	global_name: Option<String>,
	avatar: Option<String>
}

async fn discord_callback(
	State(state): State<ApiState>,
	Query(query): Query<DiscordCallbackQuery>
) -> SupportResult<Redirect> {
	let back = back_to_page(&query.state);
	let discord = state.discord.as_ref().ok_or(SupportError::Unavailable)?;
	let Some(session) = state.support_runtime.links().get(&query.state).await else {
		return Ok(back);
	};
	let Some(code) = query.code else {
		return Ok(back);
	};
	let token: DiscordToken = state
		.client
		.post("https://discord.com/api/oauth2/token")
		.timeout(PROVIDER_TIMEOUT)
		.basic_auth(discord.client_id(), Some(discord.client_secret()))
		.form(&[
			("grant_type", "authorization_code"),
			("code", code.as_str()),
			(
				"redirect_uri",
				discord_redirect_uri(&state.support_runtime).as_str()
			)
		])
		.send()
		.await?
		.error_for_status()?
		.json()
		.await?;
	let found: DiscordUser = state
		.client
		.get("https://discord.com/api/users/@me")
		.timeout(PROVIDER_TIMEOUT)
		.bearer_auth(&token.access_token)
		.send()
		.await?
		.error_for_status()?
		.json()
		.await?;
	let identity = DiscordIdentity {
		avatar: DiscordIdentity::avatar_url(&found.id, found.avatar.as_deref()),
		display_name: found.global_name.unwrap_or_else(|| found.username.clone()),
		username: found.username,
		id: found.id
	};
	let mut session = session.lock().await;
	if session.closed() || session.code.is_some() {
		return Ok(back);
	}
	if let LinkOrigin::Discord {
		discord_user_id, ..
	} = &session.origin
		&& *discord_user_id != identity.id
	{
		session.refusal = Some(copy::link_page_wrong_account(&identity.username, false));
		session.discord = None;
		return Ok(back);
	}
	session.refusal = None;
	session.discord = Some(identity);
	Ok(back)
}

#[derive(Deserialize)]
struct MinecraftToken {
	access_token: String
}

#[derive(Deserialize)]
struct MinecraftProfile {
	id: Uuid,
	name: String
}

async fn minecraft_step(
	State(state): State<ApiState>,
	Json(body): Json<MinecraftRequest>
) -> SupportResult<Json<SessionView>> {
	let Some(session) = state.support_runtime.links().get(&body.state).await else {
		return Ok(Json(SessionView::refused(
			copy::link_page_expired(false),
			false
		)));
	};
	{
		let session = session.lock().await;
		if session.closed() || session.discord.is_none() || session.started_in_game() {
			return Ok(Json(view_of(&state, &session).await?));
		}
	}
	let response = state
		.client
		.post("https://api.minecraftservices.com/authentication/login_with_xbox")
		.timeout(PROVIDER_TIMEOUT)
		.json(&json!({
			"identityToken": format!("XBL3.0 x={};{}", body.user_hash, body.xsts_token),
		}))
		.send()
		.await?;
	if response.status().is_client_error() {
		return Err(SupportError::invalid(
			"Microsoft sign-in didn't work. Try again."
		));
	}
	let token: MinecraftToken = response.error_for_status()?.json().await?;
	let response = state
		.client
		.get("https://api.minecraftservices.com/minecraft/profile")
		.timeout(PROVIDER_TIMEOUT)
		.bearer_auth(&token.access_token)
		.send()
		.await?;
	let mut session = session.lock().await;
	if response.status() == StatusCode::NOT_FOUND {
		return Ok(Json(SessionView::refused(
			copy::link_page_no_minecraft(),
			false
		)));
	}
	let profile: MinecraftProfile = response.error_for_status()?.json().await?;
	session.minecraft = Some(MinecraftIdentity {
		uuid: profile.id,
		name: profile.name
	});
	Ok(Json(view_of(&state, &session).await?))
}

fn new_code() -> String {
	let mut rng = rand::rng();
	(0..CODE_LEN)
		.map(|_| char::from(CODE_ALPHABET[rng.random_range(0..CODE_ALPHABET.len())]))
		.collect()
}

async fn press_link(
	State(state): State<ApiState>,
	Json(body): Json<LinkRequest>
) -> SupportResult<Json<SessionView>> {
	let Some(session) = state.support_runtime.links().get(&body.state).await else {
		return Ok(Json(SessionView::refused(
			copy::link_page_expired(false),
			false
		)));
	};
	let mut session = session.lock().await;
	let from_game = session.started_in_game();
	if session.closed() || session.code.is_some() || session.refusal.is_some() {
		return Ok(Json(view_of(&state, &session).await?));
	}
	let Some(discord) = session.discord.clone() else {
		return Ok(Json(view_of(&state, &session).await?));
	};
	let user = match &session.origin {
		LinkOrigin::Game { user_id, .. } =>
			User::find_by_id(*user_id).one(&state.database).await?,
		LinkOrigin::Discord { .. } => match &session.minecraft {
			Some(minecraft) => {
				let user = User::get_or_create(&state.database, minecraft.uuid).await?;
				User::set_username(&state.database, user.id, &minecraft.name).await?;
				Some(user)
			}
			None => None
		}
	};
	let Some(user) = user else {
		return Ok(Json(view_of(&state, &session).await?));
	};
	if let Some(refusal) =
		check_discord_link(&state.database, user.id, &discord.id).await?
	{
		session.finished = true;
		session.refusal = Some(refusal.page(
			&discord.username,
			&contacts::display_name(&user),
			from_game
		));
		return Ok(Json(view_of(&state, &session).await?));
	}
	match session.origin.clone() {
		LinkOrigin::Game { client, .. } => {
			session.code = Some(new_code());
			realtime::to_client(&state, user.minecraft_uuid, client, || {
				ClientBoundPacket::SupportLinkPending {
					discord_name: discord.username.clone(),
					discord_avatar: discord.avatar.clone()
				}
			})
			.await;
		}
		LinkOrigin::Discord { .. } => {
			session.finished = true;
			match link_discord(&state, &user, &discord, DiscordLinkSource::DmButton).await
			{
				Ok(()) => session.linked = true,
				Err(SupportError::Conflict { .. }) => {
					let refusal =
						check_discord_link(&state.database, user.id, &discord.id)
							.await?
							.map(|refusal| {
								refusal.page(
									&discord.username,
									&contacts::display_name(&user),
									false
								)
							})
							.unwrap_or_else(|| copy::link_page_used(false));
					session.refusal = Some(refusal);
				}
				Err(error) => {
					session.finished = false;
					return Err(error);
				}
			}
		}
	}
	Ok(Json(view_of(&state, &session).await?))
}

async fn not_me_info(
	State(state): State<ApiState>,
	Query(query): Query<NotMeQuery>
) -> SupportResult<Json<NotMeInfo>> {
	let (link, user) = claimed_link(&state, &query.t).await?;
	let avatar = contacts::by_user_id(&state.database, user.id)
		.await?
		.and_then(|contact| contact.link_notice)
		.and_then(|notice| notice.get("discord_avatar")?.as_str().map(str::to_owned));
	Ok(Json(NotMeInfo {
		discord_name: link
			.username
			.clone()
			.unwrap_or_else(|| link.provider_user_id.clone()),
		discord_id: link.provider_user_id,
		discord_avatar: avatar,
		minecraft_name: contacts::display_name(&user),
		minecraft_uuid: user.minecraft_uuid
	}))
}

async fn not_me_unlink(
	State(state): State<ApiState>,
	Json(body): Json<NotMeRequest>
) -> SupportResult<StatusCode> {
	let (link, user) = claimed_link(&state, &body.t).await?;
	if after_discord_unlink(&state, &user, Some(&link), DiscordLinkSource::NotMe)
		.await?
		.is_none()
	{
		return Err(SupportError::gone("expired", "This link has expired"));
	}
	Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
	use chrono::Utc;
	use entities::{linked_account, sea_orm_active_enums::LinkProvider};

	use super::{CODE_ALPHABET, new_code, not_me_token, verify_not_me};

	#[test]
	fn not_me_tokens_verify_and_reject_tampering() {
		let link = linked_account::Model {
			user_id: 7,
			provider: LinkProvider::Discord,
			provider_user_id: "175928847299117063".to_owned(),
			username: Some("frost".to_owned()),
			linked_at: Utc::now().fixed_offset()
		};
		let token = not_me_token(b"key", &link).expect("token");
		let claim = verify_not_me(b"key", &token).expect("valid token");
		assert_eq!(claim.user_id, 7);
		assert_eq!(claim.discord_user_id, link.provider_user_id);
		assert_eq!(claim.linked_at_micros, link.linked_at.timestamp_micros());
		assert!(verify_not_me(b"other", &token).is_none());
		assert!(verify_not_me(b"key", &token.replacen('.', "x.", 1)).is_none());
		assert_ne!(Some(token), not_me_token(b"key", &link));
	}

	#[test]
	fn codes_are_six_unambiguous_characters() {
		let code = new_code();
		assert_eq!(code.len(), 6);
		assert!(code.bytes().all(|byte| CODE_ALPHABET.contains(&byte)));
	}
}
