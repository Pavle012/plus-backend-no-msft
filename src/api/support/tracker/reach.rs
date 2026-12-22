use entities::{prelude::*, support_projects};
use sea_orm::{
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	Statement,
	Value as SqlValue
};
use uuid::Uuid;

use super::settings::{ReachKind, ReachSource};
use crate::api::ApiState;

const MOD_REACH_SQL: &str = concat!(
	"INSERT INTO issue_project_reach (project_id, players_30d, source, computed_at) ",
	"SELECT p.id, count(DISTINCT m.player_id)::int, 'player_mod', now() ",
	"FROM support_projects p CROSS JOIN LATERAL unnest(p.mod_ids) AS w(mod_id) ",
	"LEFT JOIN player_mod m ON m.mod_id = w.mod_id ",
	"AND m.reported_at > now() - interval '30 days' GROUP BY p.id ",
	"ON CONFLICT (project_id) DO UPDATE SET players_30d = EXCLUDED.players_30d, ",
	"source = EXCLUDED.source, computed_at = now()"
);
const SET_REACH_SQL: &str = concat!(
	"INSERT INTO issue_project_reach (project_id, players_30d, source, computed_at) ",
	"VALUES ($1, $2, $3, now()) ON CONFLICT (project_id) DO UPDATE SET ",
	"players_30d = EXCLUDED.players_30d, source = EXCLUDED.source, computed_at = now()"
);
const DROP_REACH_SQL: &str =
	"DELETE FROM issue_project_reach WHERE project_id <> ALL($1)";
const POLYPLUS_SQL: &str = concat!(
	"SELECT count(DISTINCT player_id)::int AS players FROM daily_playtime ",
	"WHERE day > current_date - 30 AND total_seconds > 0"
);
const ONECLIENT_SQL: &str = concat!(
	"SELECT count(DISTINCT player_id)::int AS players FROM daily_login ",
	"WHERE day > current_date - 30"
);

fn statement(sql: &str, values: Vec<SqlValue>) -> Statement {
	Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
}

async fn active(db: &impl ConnectionTrait, sql: &str) -> Result<i32, DbErr> {
	Ok(db
		.query_one(statement(sql, Vec::new()))
		.await?
		.and_then(|row| row.try_get::<i32>("", "players").ok())
		.unwrap_or(0))
}

async fn cached(
	db: &impl ConnectionTrait,
	slot: &mut Option<i32>,
	sql: &str
) -> Result<i32, DbErr> {
	if let Some(players) = *slot {
		return Ok(players);
	}
	let players = active(db, sql).await?;
	*slot = Some(players);
	Ok(players)
}

pub(super) async fn refresh(state: &ApiState) -> Result<(), DbErr> {
	let db = &state.database;
	let settings = state.settings.get().issue_tracker.clone();
	db.execute(statement(MOD_REACH_SQL, Vec::new())).await?;
	let projects: Vec<support_projects::Model> = SupportProjects::find().all(db).await?;
	let mut kept: Vec<Uuid> = Vec::new();
	let mut oneclient = None;
	let mut polyplus = None;
	for project in projects {
		if !project.mod_ids.is_empty() {
			kept.push(project.id);
			continue;
		}
		let Some(source) = settings.reach.get(&project.slug) else {
			continue;
		};
		let (players, source) = match *source {
			ReachSource::Manual(players) =>
				(i32::try_from(players).unwrap_or(i32::MAX), "manual"),
			ReachSource::Named(ReachKind::OneclientActive) =>
				(cached(db, &mut oneclient, ONECLIENT_SQL).await?, "oneclient_active"),
			ReachSource::Named(ReachKind::PolyplusActive) =>
				(cached(db, &mut polyplus, POLYPLUS_SQL).await?, "polyplus_active"),
		};
		db.execute(statement(SET_REACH_SQL, vec![
			project.id.into(),
			players.into(),
			source.into(),
		]))
		.await?;
		kept.push(project.id);
	}
	db.execute(statement(DROP_REACH_SQL, vec![kept.into()]))
		.await?;
	Ok(())
}
