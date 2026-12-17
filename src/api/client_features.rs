use std::collections::HashSet;

use aide::{
	axum::{ApiRouter, routing::get_with},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Query, State},
};
use schemars::JsonSchema;
use sea_orm::{ConnectionTrait, FromQueryResult, Statement, Value};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::api::{
	ApiState,
	permissions::{Require, perm},
	state::ClientFeature,
	v0::{account::ClientKind, social::SocialApiError},
};

const DEFAULT_DAYS: u32 = 7;
const MAX_DAYS: u32 = 90;

fn kind_name(kind: ClientKind) -> &'static str {
	match kind {
		ClientKind::Game => "game",
		ClientKind::Other => "other",
	}
}

pub(crate) fn record(
	state: &ApiState,
	kind: ClientKind,
	features: &HashSet<ClientFeature>,
) {
	let mut rows = Vec::new();
	let mut values: Vec<Value> = Vec::new();
	for (index, feature) in ClientFeature::ALL.iter().enumerate() {
		let has = features.contains(feature);
		let base = index * 4;
		rows.push(format!(
			"(CURRENT_DATE, ${}, ${}, ${}, ${})",
			base + 1,
			base + 2,
			base + 3,
			base + 4
		));
		values.extend([
			kind_name(kind).into(),
			feature.name().into(),
			i64::from(has).into(),
			i64::from(!has).into(),
		]);
	}
	let sql = format!(
		"INSERT INTO client_feature_days (day, kind, feature, with_feature, \
		 without_feature) VALUES {} ON CONFLICT (day, kind, feature) DO UPDATE SET \
		 with_feature = client_feature_days.with_feature + EXCLUDED.with_feature, \
		 without_feature = client_feature_days.without_feature + \
		 EXCLUDED.without_feature",
		rows.join(", ")
	);
	let database = state.database.clone();
	tokio::spawn(async move {
		let statement =
			Statement::from_sql_and_values(database.get_database_backend(), sql, values);
		if let Err(error) = database.execute(statement).await {
			warn!("Unable to count client features: {error}");
		}
	});
}

#[derive(Debug, Deserialize, JsonSchema)]
struct FeatureQuery {
	days: Option<u32>,
}

#[derive(Debug, FromQueryResult)]
struct FeatureRow {
	kind: String,
	feature: String,
	with_feature: i64,
	without_feature: i64,
}

#[derive(Debug, Serialize, JsonSchema)]
struct FeatureSplit {
	kind: String,
	feature: String,
	with_feature: i64,
	without_feature: i64,
	share_without: f64,
}

#[derive(Debug, Serialize, JsonSchema)]
struct FeatureReport {
	days: u32,
	features: Vec<FeatureSplit>,
}

fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listClientFeatures")
		.summary("Show which websocket connections declare each client feature")
		.description(
			"Counts connections per client kind (`game` or `other`) over the last \
			 `days` days, 7 by default and at most 90, with and without each feature \
			 from the `features` connect parameter. `share_without` is the fraction \
			 without it, used to decide when legacy fields and route aliases can go. \
			 Requires `VIEW_ANALYTICS`.",
		)
		.tag("analytics")
}

pub(crate) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route(
		"/admin/client-features",
		get_with(self::list, self::list_doc),
	)
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn list(
	State(state): State<ApiState>,
	_auth: Require<{ perm::VIEW_ANALYTICS }>,
	Query(query): Query<FeatureQuery>,
) -> Result<Json<FeatureReport>, SocialApiError> {
	let days = query.days.unwrap_or(DEFAULT_DAYS).clamp(1, MAX_DAYS);
	let rows = FeatureRow::find_by_statement(Statement::from_sql_and_values(
		state.database.get_database_backend(),
		"SELECT kind, feature, CAST(SUM(with_feature) AS bigint) AS with_feature, \
		 CAST(SUM(without_feature) AS bigint) AS without_feature FROM \
		 client_feature_days WHERE day > CURRENT_DATE - CAST($1 AS integer) GROUP BY \
		 kind, feature ORDER BY kind, feature",
		[i32::try_from(days).unwrap_or(i32::MAX).into()],
	))
	.all(&state.database)
	.await?;
	let features = rows
		.into_iter()
		.map(|row| {
			let total = row.with_feature + row.without_feature;
			FeatureSplit {
				share_without: if total == 0 {
					0.0
				} else {
					row.without_feature as f64 / total as f64
				},
				kind: row.kind,
				feature: row.feature,
				with_feature: row.with_feature,
				without_feature: row.without_feature,
			}
		})
		.collect();
	Ok(Json(FeatureReport { days, features }))
}
