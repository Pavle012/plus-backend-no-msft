use std::{sync::LazyLock, time::Duration};

use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Query, State},
};
use chrono::{NaiveDate, Utc};
use entities::{player_mod, prelude::*};
use moka::future::Cache;
use schemars::JsonSchema;
use sea_orm::{
	DatabaseConnection, DbErr, EntityTrait, FromQueryResult, QueryOrder as _,
	QuerySelect as _, sea_query::Expr,
};
use serde::Serialize;

use super::{
	AnalyticsError, AnalyticsPeriod, PrivateAnalyticsAuth, filter_timestamp_period,
	resolve_series_bounds,
};
use crate::api::ApiState;

static MODS: LazyLock<Cache<(NaiveDate, NaiveDate), ModsResponse>> =
	LazyLock::new(|| {
		Cache::builder()
			.max_capacity(64)
			.time_to_live(Duration::from_secs(60 * 60))
			.build()
	});

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(super) struct ModsResponse {
	start: NaiveDate,
	end: NaiveDate,
	/// Players whose latest mod report falls in the period.
	reporting_players: i64,
	mods: Vec<ModUsage>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, FromQueryResult)]
pub(super) struct ModUsage {
	mod_id: String,
	players: i64,
}

pub(super) fn mods_doc(op: TransformOperation) -> TransformOperation {
	op.id("getAnalyticsMods")
		.summary("Get installed mod usage")
		.description(
			"How many players have each mod installed, most used first.\n\nClients \
			 report their top-level mods once per launch and each report replaces the \
			 last, so a player counts in the period holding their latest report. \
			 Results are cached for an hour.",
		)
		.tag("analytics")
}

#[tracing::instrument(level = "debug", skip(state))]
pub(super) async fn mods_endpoint(
	State(state): State<ApiState>,
	_auth: PrivateAnalyticsAuth,
	Query(period): Query<AnalyticsPeriod>,
) -> Result<Json<ModsResponse>, AnalyticsError> {
	let (start, end) =
		resolve_series_bounds(period.validate()?, Utc::now().date_naive())?;

	Ok(Json(
		MODS.try_get_with((start, end), load(&state.database, start, end))
			.await?,
	))
}

async fn load(
	database: &DatabaseConnection,
	start: NaiveDate,
	end: NaiveDate,
) -> Result<ModsResponse, DbErr> {
	let period = AnalyticsPeriod {
		start: Some(start),
		end: Some(end),
	};
	let reported = || {
		filter_timestamp_period(
			PlayerMod::find(),
			player_mod::Column::ReportedAt,
			period,
		)
		.select_only()
	};

	let players = || Expr::col(player_mod::Column::PlayerId);

	let reporting_players = reported()
		.column_as(players().count_distinct(), "players")
		.into_tuple::<i64>()
		.one(database)
		.await?
		.unwrap_or(0);

	let mods = reported()
		.column(player_mod::Column::ModId)
		.column_as(players().count(), "players")
		.group_by(player_mod::Column::ModId)
		.order_by_desc(players().count())
		.order_by_asc(player_mod::Column::ModId)
		.into_model::<ModUsage>()
		.all(database)
		.await?;

	Ok(ModsResponse {
		start,
		end,
		reporting_players,
		mods,
	})
}
