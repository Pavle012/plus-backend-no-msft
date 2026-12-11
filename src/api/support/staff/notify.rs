use aide::{OperationIo, transform::TransformOperation};
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode,
	response::{IntoResponse, Response}
};
use chrono::{DateTime, FixedOffset};
use entities::{
	prelude::*,
	support_push_subscriptions,
	support_staff_status,
	support_watchers
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	sea_query::OnConflict
};
use serde::{Deserialize, Serialize};
use serde_json::{json, to_value};
use uuid::Uuid;

use crate::api::{
	ApiState,
	permissions::perm,
	support::{
		SupportError,
		SupportResult,
		away::{self, AwayChange},
		events,
		feed::{self, FeedItem},
		ownership,
		push::{self, NotifyPrefs},
		read_log::{self, Reach},
		staff::{
			TicketPath,
			access::{Need, ReadGate, StaffGate, SupportStaff}
		},
		tickets
	}
};

const MAX_PROJECTS: usize = 100;
const MAX_SUBSCRIPTIONS: u64 = 10;
const MAX_KEY_CHARS: usize = 200;

pub(super) type MeGate = StaffGate<
	{ perm::VIEW_SUPPORT | perm::MANAGE_SUPPORT | perm::SUPPORT_DEV | perm::MANAGE_ISSUES }
>;

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Feed {
	items: Vec<FeedItem>
}

pub(super) fn feed_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportFeed")
		.summary("The panel feed")
		.description(
			"Ticket items for tickets that need a person, and open alert items, newest \
			 first. A ticket item leaves on close; an agent-owned ticket shows only \
			 while it's escalated, flagged, paused, has a draft ready in `draft` mode \
			 or an open link approval, unless `support.feed_all_tickets` is on. \
			 `overdue` is set once a ticket waits past 4 h (handoffs and drafts) or 24 \
			 h with no owner, and its `label` gives the real wait. `flag` is the newest \
			 open flag: who flagged it, the kind, and `retracted` when the flagged \
			 message was deleted for the player. `asked` names the staff member the \
			 agent escalated a question to, until the escalation clears. The event \
			 stream sends `feed_upsert` and `feed_remove`. Requires `VIEW_SUPPORT`, \
			 `MANAGE_SUPPORT`, `SUPPORT_DEV` or `MANAGE_ISSUES`; without \
			 `VIEW_SUPPORT` or `MANAGE_SUPPORT` it holds only the issue alerts sent \
			 to the caller."
		)
		.tag("support")
}

pub(super) async fn get_feed(
	State(state): State<ApiState>,
	StaffGate(staff): MeGate
) -> SupportResult<Json<Feed>> {
	state.support_runtime.cipher()?;
	let items = feed::load(&state, &staff).await?;
	read_log::panel_read(
		&state.database,
		&staff,
		"GET /admin/support/feed",
		Reach::Many,
		items.iter().filter_map(FeedItem::ticket_id)
	)
	.await;
	Ok(Json(Feed { items }))
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct PushSetup {
	configured: bool,
	public_key: Option<String>,
	subscriptions: u64
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct MyStatus {
	user_id: i32,
	max_claims: u32,
	claims: u64,
	away_until: Option<DateTime<FixedOffset>>,
	away_note: Option<String>,
	notify: NotifyPrefs,
	push: PushSetup
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct PutMyStatus {
	notify: Option<NotifyPrefs>,
	#[serde(
		default,
		deserialize_with = "serde_with::rust::double_option::deserialize"
	)]
	away_until: Option<Option<DateTime<FixedOffset>>>,
	#[serde(
		default,
		deserialize_with = "serde_with::rust::double_option::deserialize"
	)]
	away_note: Option<Option<String>>
}

pub(super) fn get_status_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportMyStatus")
		.summary("Your away state and Web Push settings")
		.description(
			"`user_id` is your staff user ID. `claims` counts your claimed tickets \
			 waiting on you, against the `max_claims` cap (`support.max_claims`). \
			 `notify` turns Web Push on or off per kind; `new_ticket` only covers the \
			 picked projects, or every project when the list is empty. `push` says \
			 whether Web Push is set up on this server, gives the VAPID public key for \
			 `PushManager.subscribe`, and counts your subscriptions. Requires \
			 `VIEW_SUPPORT`, `MANAGE_SUPPORT`, `SUPPORT_DEV` or `MANAGE_ISSUES`."
		)
		.tag("support")
}

pub(super) fn put_status_doc(op: TransformOperation) -> TransformOperation {
	op.id("putSupportMyStatus")
		.summary("Change your away state or Web Push settings")
		.description(
			"Replaces `notify` when it's given. `new_ticket.projects` takes at most 100 \
			 projects. `away_until` (a future time) sets you away: your claimed tickets \
			 go back up for grabs at once (`away_release`), and assigned ones stay with \
			 you and show under Stale. Away ends on its own at that time; `away_until: \
			 null` is Back now and clears the note. `away_note` takes at most 500 \
			 characters, or null to clear it. Requires `VIEW_SUPPORT`, `MANAGE_SUPPORT`, \
			 `SUPPORT_DEV` or `MANAGE_ISSUES`."
		)
		.tag("support")
}

async fn my_status(state: &ApiState, staff: &SupportStaff) -> Result<MyStatus, DbErr> {
	let db = &state.database;
	let status = SupportStaffStatus::find_by_id(staff.user.id)
		.one(db)
		.await?;
	let subscriptions = SupportPushSubscriptions::find()
		.filter(support_push_subscriptions::Column::UserId.eq(staff.user.id))
		.count(db)
		.await?;
	let push = state.support_runtime.push();
	Ok(MyStatus {
		user_id: staff.user.id,
		max_claims: state.settings.get().support.max_claims,
		claims: ownership::waiting_claims(db, staff.user.id).await?,
		away_until: status.as_ref().and_then(|status| status.away_until),
		away_note: status.as_ref().and_then(|status| status.away_note.clone()),
		notify: status
			.as_ref()
			.map(|status| NotifyPrefs::from_stored(&status.notify))
			.unwrap_or_default(),
		push: PushSetup {
			configured: push.configured(),
			public_key: push.public_key().map(str::to_owned),
			subscriptions
		}
	})
}

pub(super) async fn get_status(
	State(state): State<ApiState>,
	StaffGate(staff): MeGate
) -> SupportResult<Json<MyStatus>> {
	Ok(Json(my_status(&state, &staff).await?))
}

pub(super) async fn put_status(
	State(state): State<ApiState>,
	StaffGate(staff): MeGate,
	Json(body): Json<PutMyStatus>
) -> SupportResult<Json<MyStatus>> {
	let change = match body.away_until {
		None => AwayChange::Keep,
		Some(Some(until)) => AwayChange::Until(until),
		Some(None) => AwayChange::Back
	};
	if !matches!(change, AwayChange::Keep) || body.away_note.is_some() {
		away::set_away(&state, staff.user.id, change, body.away_note).await?;
	}
	if let Some(mut notify) = body.notify {
		let mut projects: Vec<Uuid> = Vec::new();
		for project in notify.new_ticket.projects {
			if !projects.contains(&project) {
				projects.push(project);
			}
		}
		if projects.len() > MAX_PROJECTS {
			return Err(SupportError::invalid(
				"new_ticket.projects can hold at most 100 projects"
			));
		}
		notify.new_ticket.projects = projects;
		let stored = to_value(&notify)
			.map_err(|error| SupportError::internal(error.to_string()))?;
		SupportStaffStatus::insert(support_staff_status::ActiveModel {
			user_id: Set(staff.user.id),
			away_until: Set(None),
			away_note: Set(None),
			notify: Set(stored),
			..Default::default()
		})
		.on_conflict(
			OnConflict::column(support_staff_status::Column::UserId)
				.update_column(support_staff_status::Column::Notify)
				.to_owned()
		)
		.exec_without_returning(&state.database)
		.await?;
	}
	Ok(Json(my_status(&state, &staff).await?))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct PushKeys {
	p256dh: String,
	auth: String
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct PushSubscription {
	endpoint: String,
	keys: PushKeys
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct PushEndpoint {
	endpoint: String
}

#[derive(Debug, thiserror::Error, OperationIo)]
pub(super) enum PushRouteError {
	#[error(transparent)]
	Support(#[from] SupportError),
	#[error("Web Push isn't set up on this server.")]
	NotConfigured
}

impl From<DbErr> for PushRouteError {
	fn from(error: DbErr) -> Self { Self::Support(error.into()) }
}

impl IntoResponse for PushRouteError {
	fn into_response(self) -> Response {
		match self {
			Self::Support(error) => error.into_response(),
			Self::NotConfigured => (
				StatusCode::SERVICE_UNAVAILABLE,
				Json(json!({
					"error": "push_not_configured",
					"message": self.to_string()
				}))
			)
				.into_response()
		}
	}
}

pub(super) fn subscribe_doc(op: TransformOperation) -> TransformOperation {
	op.id("subscribeSupportPush")
		.summary("Turn on Web Push in this browser")
		.description(
			"Takes the browser's `PushSubscription.toJSON()`. An endpoint that's \
			 already saved moves to you. Each person keeps at most 10 subscriptions; \
			 the oldest go first. `503 push_not_configured` when the server has no \
			 VAPID keys. Pushes carry `kind`, `title`, `body`, `ticket_id`, `number`, \
			 `alert_id`, `alert_kind` and `folded`; open the ticket, or the feed for an \
			 alert. Requires `VIEW_SUPPORT`, `MANAGE_SUPPORT`, `SUPPORT_DEV` or \
			 `MANAGE_ISSUES`; `MANAGE_ISSUES` alone gets only `issue_alert` pushes."
		)
		.tag("support")
}

pub(super) fn unsubscribe_doc(op: TransformOperation) -> TransformOperation {
	op.id("unsubscribeSupportPush")
		.summary("Turn off Web Push in this browser")
		.description(
			"Removes your subscription with this endpoint. Requires `VIEW_SUPPORT`, \
			 `MANAGE_SUPPORT`, `SUPPORT_DEV` or `MANAGE_ISSUES`."
		)
		.tag("support")
}

async fn trim_subscriptions(
	db: &impl ConnectionTrait,
	user_id: i32
) -> Result<(), DbErr> {
	let extra: Vec<Uuid> = SupportPushSubscriptions::find()
		.select_only()
		.column(support_push_subscriptions::Column::Id)
		.filter(support_push_subscriptions::Column::UserId.eq(user_id))
		.order_by_desc(support_push_subscriptions::Column::CreatedAt)
		.offset(MAX_SUBSCRIPTIONS)
		.into_tuple()
		.all(db)
		.await?;
	if !extra.is_empty() {
		SupportPushSubscriptions::delete_many()
			.filter(support_push_subscriptions::Column::Id.is_in(extra))
			.exec(db)
			.await?;
	}
	Ok(())
}

pub(super) async fn subscribe(
	State(state): State<ApiState>,
	StaffGate(staff): MeGate,
	Json(body): Json<PushSubscription>
) -> Result<StatusCode, PushRouteError> {
	if !state.support_runtime.push().configured() {
		return Err(PushRouteError::NotConfigured);
	}
	let endpoint = body.endpoint.trim();
	if push::endpoint_url(endpoint).is_none() {
		return Err(
			SupportError::invalid("endpoint must be a push service https URL").into()
		);
	}
	let (p256dh, auth) = (body.keys.p256dh.trim(), body.keys.auth.trim());
	if p256dh.len() > MAX_KEY_CHARS
		|| auth.len() > MAX_KEY_CHARS
		|| !push::valid_keys(p256dh, auth)
	{
		return Err(SupportError::invalid("keys.p256dh or keys.auth isn't valid").into());
	}
	push::subscribe(&state.database, staff.user.id, endpoint, p256dh, auth).await?;
	trim_subscriptions(&state.database, staff.user.id).await?;
	Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn unsubscribe(
	State(state): State<ApiState>,
	StaffGate(staff): MeGate,
	Json(body): Json<PushEndpoint>
) -> SupportResult<StatusCode> {
	SupportPushSubscriptions::delete_many()
		.filter(support_push_subscriptions::Column::UserId.eq(staff.user.id))
		.filter(support_push_subscriptions::Column::Endpoint.eq(body.endpoint.trim()))
		.exec(&state.database)
		.await?;
	Ok(StatusCode::NO_CONTENT)
}

pub(super) fn watch_doc(op: TransformOperation) -> TransformOperation {
	op.id("watchSupportTicket")
		.summary("Watch a ticket")
		.description(
			"You get `owner_reply` pushes for the player's replies on this ticket \
			 without owning it. Requires read access to the ticket."
		)
		.tag("support")
}

pub(super) fn unwatch_doc(op: TransformOperation) -> TransformOperation {
	op.id("unwatchSupportTicket")
		.summary("Stop watching a ticket")
		.description("Requires read access to the ticket.")
		.tag("support")
}

async fn set_watch(
	state: &ApiState,
	staff: &SupportStaff,
	ticket_id: Uuid,
	watching: bool
) -> SupportResult<StatusCode> {
	let db = &state.database;
	let ticket = tickets::by_id(db, ticket_id)
		.await?
		.ok_or(SupportError::NotFound)?;
	staff.require(db, &ticket, Need::Read).await?;
	let changed = if watching {
		SupportWatchers::insert(support_watchers::ActiveModel {
			ticket_id: Set(ticket.id),
			user_id: Set(staff.user.id)
		})
		.on_conflict(
			OnConflict::columns([
				support_watchers::Column::TicketId,
				support_watchers::Column::UserId
			])
			.do_nothing()
			.to_owned()
		)
		.exec_without_returning(db)
		.await? > 0
	} else {
		SupportWatchers::delete_many()
			.filter(support_watchers::Column::TicketId.eq(ticket.id))
			.filter(support_watchers::Column::UserId.eq(staff.user.id))
			.exec(db)
			.await?
			.rows_affected
			> 0
	};
	if changed {
		events::write(
			db,
			ticket.id,
			Some(staff.user.id),
			"watch",
			json!({ "watching": watching })
		)
		.await?;
	}
	Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn watch(
	State(state): State<ApiState>,
	StaffGate(staff): ReadGate,
	Path(path): Path<TicketPath>
) -> SupportResult<StatusCode> {
	set_watch(&state, &staff, path.id, true).await
}

pub(super) async fn unwatch(
	State(state): State<ApiState>,
	StaffGate(staff): ReadGate,
	Path(path): Path<TicketPath>
) -> SupportResult<StatusCode> {
	set_watch(&state, &staff, path.id, false).await
}
