use sea_orm::{ConnectionTrait as _, DatabaseConnection, DbBackend, DbErr, Statement};

pub(in crate::api) const ALL_VERSIONS: &str = "all";

pub(in crate::api) const UNCAPPED: &str =
	"vsync IS NOT TRUE AND (max_fps IS NULL OR median_fps < max_fps * 0.9)";

pub(super) async fn rollup(database: &DatabaseConnection) -> Result<(), DbErr> {
	database
		.execute(Statement::from_sql_and_values(
			DbBackend::Postgres,
			format!(
				"WITH reports AS ( \
				     SELECT (reported_at AT TIME ZONE 'UTC')::date AS day, player_id, minecraft_version, \
				            CASE WHEN {UNCAPPED} THEN median_fps END AS median_fps, low1_fps, low01_fps \
				     FROM perf_report \
				     WHERE reported_at >= coalesce( \
				             (SELECT max(day) - 1 FROM perf_daily)::timestamp AT TIME ZONE 'UTC', \
				             '-infinity') \
				 ), per_player AS ( \
				     SELECT day, minecraft_version, \
				            percentile_cont(0.5) WITHIN GROUP (ORDER BY median_fps) AS median_fps, \
				            percentile_cont(0.5) WITHIN GROUP (ORDER BY low1_fps) AS low1_fps, \
				            percentile_cont(0.5) WITHIN GROUP (ORDER BY low01_fps) AS low01_fps \
				     FROM reports GROUP BY day, player_id, minecraft_version \
				     UNION ALL \
				     SELECT day, $1::text, \
				            percentile_cont(0.5) WITHIN GROUP (ORDER BY median_fps), \
				            percentile_cont(0.5) WITHIN GROUP (ORDER BY low1_fps), \
				            percentile_cont(0.5) WITHIN GROUP (ORDER BY low01_fps) \
				     FROM reports GROUP BY day, player_id \
				 ) \
				 INSERT INTO perf_daily (day, minecraft_version, players, median_fps, low1_fps, low01_fps) \
				 SELECT day, minecraft_version, count(*), \
				        percentile_cont(0.5) WITHIN GROUP (ORDER BY median_fps), \
				        percentile_cont(0.5) WITHIN GROUP (ORDER BY low1_fps), \
				        percentile_cont(0.5) WITHIN GROUP (ORDER BY low01_fps) \
				 FROM per_player GROUP BY day, minecraft_version HAVING count(median_fps) > 0 \
				 ON CONFLICT (day, minecraft_version) DO UPDATE SET \
				     players = excluded.players, median_fps = excluded.median_fps, \
				     low1_fps = excluded.low1_fps, low01_fps = excluded.low01_fps"
			),
			[ALL_VERSIONS.into()],
		))
		.await?;
	Ok(())
}

pub(super) async fn player_rollup(database: &DatabaseConnection) -> Result<(), DbErr> {
	database
		.execute_unprepared(&format!(
			"INSERT INTO perf_player_day (day, player_id, minecraft_version, loader, pack_hash, \
			     gpu, cpu, render_distance, shaders, server, \
			     reports, first_seen, last_seen, median_fps, low1_fps, low01_fps) \
			 SELECT (reported_at AT TIME ZONE 'UTC')::date, player_id, minecraft_version, loader, \
			        pack_hash, coalesce(gpu, ''), coalesce(cpu, ''), coalesce(render_distance, -1), \
			        coalesce(shaders, false), coalesce(server, ''), \
			        count(*), min(reported_at), max(reported_at), \
			        percentile_cont(0.5) WITHIN GROUP (ORDER BY median_fps) FILTER (WHERE {UNCAPPED}), \
			        percentile_cont(0.5) WITHIN GROUP (ORDER BY low1_fps), \
			        percentile_cont(0.5) WITHIN GROUP (ORDER BY low01_fps) \
			 FROM perf_report \
			 WHERE reported_at >= coalesce( \
			         (SELECT max(day) - 1 FROM perf_player_day)::timestamp AT TIME ZONE 'UTC', \
			         '-infinity') \
			 GROUP BY 1, 2, 3, 4, 5, 6, 7, 8, 9, 10 \
			 ON CONFLICT (day, player_id, minecraft_version, loader, pack_hash, \
			              gpu, cpu, render_distance, shaders, server) DO UPDATE SET \
			     reports = excluded.reports, first_seen = excluded.first_seen, \
			     last_seen = excluded.last_seen, \
			     median_fps = excluded.median_fps, low1_fps = excluded.low1_fps, \
			     low01_fps = excluded.low01_fps \
			 WHERE perf_player_day.reports <> excluded.reports"
		))
		.await?;
	Ok(())
}
