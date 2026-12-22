use std::collections::{HashMap, HashSet};

use aide::{
	axum::{ApiRouter, routing::get_with},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{Query, State},
};
use schemars::JsonSchema;
use sea_orm::{
	ConnectionTrait, DatabaseConnection, DbBackend, DbErr, FromQueryResult, Statement,
	Value,
};
use serde::{Deserialize, Serialize};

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

/// Connections `(with, without)` each feature.
pub(crate) type FeatureCounts = HashMap<(ClientKind, ClientFeature), (i64, i64)>;

pub(crate) fn tally(
	counts: &mut FeatureCounts,
	kind: ClientKind,
	features: &HashSet<ClientFeature>,
) {
	for feature in ClientFeature::ALL {
		let (with, without) = counts.entry((kind, feature)).or_default();
		if features.contains(&feature) {
			*with += 1;
		} else {
			*without += 1;
		}
	}
}

pub(crate) async fn flush(
	database: &DatabaseConnection,
	counts: &FeatureCounts,
) -> Result<(), DbErr> {
	database
		.execute(flush_statement(database.get_database_backend(), counts))
		.await?;
	Ok(())
}

fn flush_statement(backend: DbBackend, counts: &FeatureCounts) -> Statement {
	let mut rows = Vec::new();
	let mut values: Vec<Value> = Vec::new();
	for (index, ((kind, feature), (with, without))) in counts.iter().enumerate() {
		let base = index * 4;
		rows.push(format!(
			"(CURRENT_DATE, ${}, ${}, ${}, ${})",
			base + 1,
			base + 2,
			base + 3,
			base + 4
		));
		values.extend([
			kind_name(*kind).into(),
			feature.name().into(),
			(*with).into(),
			(*without).into(),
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
	Statement::from_sql_and_values(backend, sql, values)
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

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn many_connections_become_one_write_with_summed_counts() {
		let mut counts = FeatureCounts::new();
		let voice = HashSet::from([ClientFeature::VoiceProvider]);
		for _ in 0..3 {
			tally(&mut counts, ClientKind::Game, &voice);
		}
		tally(&mut counts, ClientKind::Game, &HashSet::new());
		tally(&mut counts, ClientKind::Other, &HashSet::new());

		assert_eq!(counts[&(ClientKind::Game, ClientFeature::VoiceProvider)], (3, 1));
		assert_eq!(counts[&(ClientKind::Game, ClientFeature::FriendPresence)], (0, 4));
		assert_eq!(counts[&(ClientKind::Other, ClientFeature::VoiceProvider)], (0, 1));

		let statement = flush_statement(DbBackend::Postgres, &counts);
		assert_eq!(statement.sql.matches("(CURRENT_DATE,").count(), 4);
		assert!(statement.sql.contains("$16)"));
		assert_eq!(statement.values.map(|values| values.0.len()), Some(16));
	}
}
