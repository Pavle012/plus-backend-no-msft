use std::{
	collections::{BTreeMap, HashMap},
	sync::LazyLock,
	time::Duration,
};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
};
use chrono::{Days, NaiveDate, TimeDelta, Utc};
use entities::{
	daily_playtime, event, event_claim, ownership_grant,
	prelude::*,
	sea_orm_active_enums::TransactionProvider,
	transaction, user,
};
use moka::future::Cache;
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait as _, DatabaseConnection, DbErr, EntityTrait, JoinType,
	PaginatorTrait as _, QueryFilter as _, QueryOrder as _, QuerySelect as _,
	QueryTrait as _, RelationTrait as _,
	prelude::DateTimeWithTimeZone,
	sea_query::{Alias, Expr, Func, SelectStatement, extension::postgres::PgExpr},
};
use serde::Serialize;

use super::{AnalyticsError, PrivateAnalyticsAuth, item_names, utc_day};
use crate::{
	api::{ApiState, v1::events::slot_windows},
	database::{active_players, owned_cosmetic_key},
};

/// Days after an event that retention looks at.
const RETENTION_DAYS: u64 = 7;
const CACHED_FOR: Duration = Duration::from_secs(5 * 60);

static SUMMARIES: LazyLock<Cache<(), Vec<EventSummary>>> = LazyLock::new(|| {
	Cache::builder()
		.max_capacity(1)
		.time_to_live(CACHED_FOR)
		.build()
});
static DETAILS: LazyLock<Cache<i32, EventDetail>> = LazyLock::new(|| {
	Cache::builder()
		.max_capacity(64)
		.time_to_live(CACHED_FOR)
		.build()
});

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct EventSummary {
	id: i32,
	name: String,
	slug: Option<String>,
	starts_at: DateTimeWithTimeZone,
	ends_at: DateTimeWithTimeZone,
	/// First UTC day the event runs on.
	first_day: NaiveDate,
	/// Last UTC day the event runs on; an end at midnight belongs to the day before.
	last_day: NaiveDate,
	/// Distinct players with at least one claim.
	participants: i64,
	/// Every slot claimed, by anyone.
	claims: i64,
	/// Distinct players with playtime on a day from `first_day` to `last_day`.
	active_players: i64,
	/// Participants among `active_players`.
	active_participants: i64,
	/// `active_participants / active_players`. Null without active players.
	participation_rate: Option<f64>,
	/// Players whose first login falls between `starts_at` and `ends_at`.
	new_players: i64,
	/// Participants among `new_players`.
	new_players_claimed: i64,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct SlotClaims {
	slot: String,
	/// Null for a slot claimed before it was removed from the event.
	opens_at: Option<DateTimeWithTimeZone>,
	closes_at: Option<DateTimeWithTimeZone>,
	claims: i64,
	first_claim_at: Option<DateTimeWithTimeZone>,
	last_claim_at: Option<DateTimeWithTimeZone>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct DayClaims {
	day: NaiveDate,
	claims: i64,
	/// Distinct players who claimed that day.
	players: i64,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct GrantedCosmetic {
	/// Set for a grouped cosmetic; its variants count as one.
	cosmetic_group_id: Option<i32>,
	/// Set for a standalone cosmetic.
	cosmetic_id: Option<i32>,
	name: Option<String>,
	/// Distinct players the event granted it to.
	players: i64,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct EventRetention {
	/// The days after the event that count as coming back.
	from: NaiveDate,
	to: NaiveDate,
	/// `active_participants` of the event.
	participants: i64,
	/// Of those, how many played again between `from` and `to`.
	participants_retained: i64,
	participant_rate: Option<f64>,
	/// Active players during the event who claimed nothing.
	non_participants: i64,
	non_participants_retained: i64,
	non_participant_rate: Option<f64>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct EventDetail {
	#[serde(flatten)]
	summary: EventSummary,
	/// In opening order, slots nobody claimed included.
	slots: Vec<SlotClaims>,
	/// Every UTC day from `first_day` through `last_day` or today, whichever is first.
	claims_per_day: Vec<DayClaims>,
	/// Distinct (player, cosmetic) pairs the event granted, a group's variants
	/// counted once.
	cosmetics_granted: i64,
	/// By `players`, highest first.
	cosmetics: Vec<GrantedCosmetic>,
	/// Null until all of the days after the event have passed.
	retention: Option<EventRetention>,
}

const ACTIVE_DEFINITION: &str = "A player is active on a UTC day they have \
	playtime on. `active_players` counts those active on any day the event \
	touches, from `first_day` to `last_day`; a running event counts up to \
	today. `participants` are distinct players with a claim, and \
	`participation_rate` is the share of active players who claimed, so a \
	claimer without recorded playtime is not counted in it. `new_players` \
	are players whose first login falls between `starts_at` and `ends_at`.";

pub(super) fn events_doc(op: TransformOperation) -> TransformOperation {
	op.id("getAnalyticsEvents")
		.summary("Get event participation")
		.description(&format!(
			"Every event, latest first, with its participation.\n\n\
			 {ACTIVE_DEFINITION}\n\nResults are cached for five minutes. \
			 Requires `VIEW_ANALYTICS`."
		))
		.tag("analytics")
}

pub(super) fn event_doc(op: TransformOperation) -> TransformOperation {
	op.id("getAnalyticsEvent")
		.summary("Get one event's analytics")
		.description(&format!(
			"One event's participation, its claims by slot and by UTC day, the \
			 cosmetics it granted, and whether its players came back.\n\n\
			 {ACTIVE_DEFINITION}\n\nCosmetics come from the event's own grants, \
			 so a reward a player already owned still counts. Retention compares \
			 active players who claimed with those who did not: the share of each \
			 that played again in the {RETENTION_DAYS} UTC days after `last_day`. \
			 It is null until those days have all passed.\n\nResults are cached \
			 for five minutes. Requires `VIEW_ANALYTICS`."
		))
		.tag("analytics")
}

#[tracing::instrument(level = "debug", skip(state))]
pub(super) async fn events_endpoint(
	State(state): State<ApiState>,
	_auth: PrivateAnalyticsAuth,
) -> Result<Json<Vec<EventSummary>>, AnalyticsError> {
	Ok(Json(
		SUMMARIES
			.try_get_with((), load_summaries(&state.database))
			.await?,
	))
}

async fn load_summaries(db: &DatabaseConnection) -> Result<Vec<EventSummary>, DbErr> {
	let events = Event::find()
		.order_by_desc(event::Column::StartsAt)
		.all(db)
		.await?;

	let mut summaries = Vec::with_capacity(events.len());
	for event in events {
		summaries.push(summarize(db, event).await?);
	}

	Ok(summaries)
}

#[tracing::instrument(level = "debug", skip(state))]
pub(super) async fn event_endpoint(
	State(state): State<ApiState>,
	_auth: PrivateAnalyticsAuth,
	Path(id): Path<i32>,
) -> Result<Json<EventDetail>, AnalyticsError> {
	let db = &state.database;
	let event = Event::find_by_id(id)
		.one(db)
		.await?
		.ok_or(AnalyticsError::NotFound)?;

	Ok(Json(DETAILS.try_get_with(id, load_detail(db, event)).await?))
}

async fn load_detail(
	db: &DatabaseConnection,
	event: event::Model,
) -> Result<EventDetail, DbErr> {
	let id = event.id;
	// Settings are validated on save, so this only drops windows, not claims.
	let windows = slot_windows(&event).unwrap_or_default();
	let summary = summarize(db, event).await?;

	let mut claimed: HashMap<String, (i64, DateTimeWithTimeZone, DateTimeWithTimeZone)> =
		EventClaim::find()
			.filter(event_claim::Column::EventId.eq(id))
			.select_only()
			.column(event_claim::Column::Slot)
			.column_as(Expr::col(event_claim::Column::UserId).count(), "claims")
			.column_as(event_claim::Column::ClaimedAt.min(), "first")
			.column_as(event_claim::Column::ClaimedAt.max(), "last")
			.group_by(event_claim::Column::Slot)
			.into_tuple::<(String, i64, DateTimeWithTimeZone, DateTimeWithTimeZone)>()
			.all(db)
			.await?
			.into_iter()
			.map(|(slot, claims, first, last)| (slot, (claims, first, last)))
			.collect();
	let mut slots: Vec<SlotClaims> = windows
		.into_iter()
		.map(|(slot, opens_at, closes_at)| {
			let claims = claimed.remove(&slot);
			SlotClaims {
				slot,
				opens_at: Some(opens_at),
				closes_at: Some(closes_at),
				claims: claims.map_or(0, |claims| claims.0),
				first_claim_at: claims.map(|claims| claims.1),
				last_claim_at: claims.map(|claims| claims.2),
			}
		})
		.collect();
	let mut removed: Vec<SlotClaims> = claimed
		.into_iter()
		.map(|(slot, (claims, first, last))| SlotClaims {
			slot,
			opens_at: None,
			closes_at: None,
			claims,
			first_claim_at: Some(first),
			last_claim_at: Some(last),
		})
		.collect();
	removed.sort_by(|a, b| a.slot.cmp(&b.slot));
	slots.append(&mut removed);

	let today = Utc::now().date_naive();
	let mut per_day: BTreeMap<NaiveDate, DayClaims> = summary
		.first_day
		.iter_days()
		.take_while(|day| *day <= summary.last_day.min(today))
		.map(|day| (day, DayClaims { day, claims: 0, players: 0 }))
		.collect();
	let day = utc_day(Expr::col(event_claim::Column::ClaimedAt).into());
	for (day, claims, players) in EventClaim::find()
		.filter(event_claim::Column::EventId.eq(id))
		.select_only()
		.column_as(day, "day")
		.column_as(Expr::col(event_claim::Column::UserId).count(), "claims")
		.column_as(
			Expr::expr(Func::count_distinct(Expr::col(event_claim::Column::UserId))),
			"players",
		)
		.group_by(Expr::col(Alias::new("day")))
		.into_tuple::<(NaiveDate, i64, i64)>()
		.all(db)
		.await?
	{
		per_day.insert(day, DayClaims { day, claims, players });
	}

	let cosmetics = granted_cosmetics(db, id).await?;
	let retention = retention(db, id, &summary, today).await?;

	Ok(EventDetail {
		cosmetics_granted: cosmetics.iter().map(|cosmetic| cosmetic.players).sum(),
		cosmetics,
		claims_per_day: per_day.into_values().collect(),
		slots,
		retention,
		summary,
	})
}

fn claimers(event_id: i32) -> SelectStatement {
	EventClaim::find()
		.filter(event_claim::Column::EventId.eq(event_id))
		.select_only()
		.column(event_claim::Column::UserId)
		.into_query()
}

fn as_count(count: u64) -> i64 {
	count.try_into().unwrap_or(i64::MAX)
}

#[expect(clippy::cast_precision_loss, reason = "a ratio of player counts")]
fn ratio(part: i64, whole: i64) -> Option<f64> {
	(whole > 0).then(|| part as f64 / whole as f64)
}

async fn summarize(
	db: &DatabaseConnection,
	event: event::Model,
) -> Result<EventSummary, DbErr> {
	let first_day = event.starts_at.naive_utc().date();
	let last_day = (event.ends_at - TimeDelta::microseconds(1)).naive_utc().date();

	let (claims, participants) = EventClaim::find()
		.filter(event_claim::Column::EventId.eq(event.id))
		.select_only()
		.column_as(Expr::col(event_claim::Column::UserId).count(), "claims")
		.column_as(
			Expr::expr(Func::count_distinct(Expr::col(event_claim::Column::UserId))),
			"participants",
		)
		.into_tuple::<(i64, i64)>()
		.one(db)
		.await?
		.unwrap_or_default();

	let active = active_players(Some(first_day), Some(last_day));
	let active_count = as_count(active.clone().count(db).await?);
	let active_participants = as_count(
		active
			.filter(daily_playtime::Column::PlayerId.in_subquery(claimers(event.id)))
			.count(db)
			.await?,
	);

	let new_players = User::find()
		.filter(user::Column::FirstLoginAt.gte(event.starts_at))
		.filter(user::Column::FirstLoginAt.lt(event.ends_at));
	let new_count = as_count(new_players.clone().count(db).await?);
	let new_claimed = as_count(
		new_players
			.filter(user::Column::Id.in_subquery(claimers(event.id)))
			.count(db)
			.await?,
	);

	Ok(EventSummary {
		id: event.id,
		name: event.name,
		slug: event.slug,
		starts_at: event.starts_at,
		ends_at: event.ends_at,
		first_day,
		last_day,
		participants,
		claims,
		active_players: active_count,
		active_participants,
		participation_rate: ratio(active_participants, active_count),
		new_players: new_count,
		new_players_claimed: new_claimed,
	})
}

async fn granted_cosmetics(
	db: &DatabaseConnection,
	event_id: i32,
) -> Result<Vec<GrantedCosmetic>, DbErr> {
	let items = OwnershipGrant::find()
		.filter(ownership_grant::Column::Provider.eq(TransactionProvider::Event))
		.join(JoinType::InnerJoin, ownership_grant::Relation::Transaction.def())
		.join(JoinType::InnerJoin, ownership_grant::Relation::Cosmetic.def())
		.filter(
			Expr::col((transaction::Entity, transaction::Column::RawMetadata))
				.cast_json_field("event_id")
				.eq(event_id.to_string()),
		)
		.select_only()
		.column_as(owned_cosmetic_key(), "item")
		.column_as(
			Expr::expr(Func::count_distinct(Expr::col((
				ownership_grant::Entity,
				ownership_grant::Column::PlayerId,
			)))),
			"players",
		)
		.group_by(Expr::col(Alias::new("item")))
		.into_tuple::<(i32, i64)>()
		.all(db)
		.await?;

	let (group_names, cosmetic_names) = item_names(
		db,
		items.iter().map(|item| item.0),
		items.iter().map(|item| -item.0),
	)
	.await?;

	// `owned_cosmetic_key` is a group id, or a negated cosmetic id.
	let mut cosmetics: Vec<GrantedCosmetic> = items
		.into_iter()
		.map(|(item, players)| {
			if item > 0 {
				GrantedCosmetic {
					cosmetic_group_id: Some(item),
					cosmetic_id: None,
					name: group_names.get(&item).cloned(),
					players,
				}
			} else {
				GrantedCosmetic {
					cosmetic_group_id: None,
					cosmetic_id: Some(-item),
					name: cosmetic_names.get(&-item).cloned().flatten(),
					players,
				}
			}
		})
		.collect();
	cosmetics.sort_by(|a, b| {
		b.players
			.cmp(&a.players)
			.then(a.cosmetic_group_id.cmp(&b.cosmetic_group_id))
			.then(a.cosmetic_id.cmp(&b.cosmetic_id))
	});

	Ok(cosmetics)
}

async fn retention(
	db: &DatabaseConnection,
	event_id: i32,
	summary: &EventSummary,
	today: NaiveDate,
) -> Result<Option<EventRetention>, DbErr> {
	let (Some(from), Some(to)) = (
		summary.last_day.checked_add_days(Days::new(1)),
		summary.last_day.checked_add_days(Days::new(RETENTION_DAYS)),
	) else {
		return Ok(None);
	};
	if to >= today {
		return Ok(None);
	}

	let came_back = || {
		daily_playtime::Column::PlayerId
			.in_subquery(active_players(Some(from), Some(to)).into_query())
	};
	let active = active_players(Some(summary.first_day), Some(summary.last_day));
	let participants_retained = as_count(
		active
			.clone()
			.filter(daily_playtime::Column::PlayerId.in_subquery(claimers(event_id)))
			.filter(came_back())
			.count(db)
			.await?,
	);
	let non_participants_retained = as_count(
		active
			.filter(daily_playtime::Column::PlayerId.not_in_subquery(claimers(event_id)))
			.filter(came_back())
			.count(db)
			.await?,
	);
	let non_participants = summary.active_players - summary.active_participants;

	Ok(Some(EventRetention {
		from,
		to,
		participants: summary.active_participants,
		participants_retained,
		participant_rate: ratio(participants_retained, summary.active_participants),
		non_participants,
		non_participants_retained,
		non_participant_rate: ratio(non_participants_retained, non_participants),
	}))
}
