use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"CREATE FUNCTION admin_audit_target_ids(target jsonb) RETURNS text[] LANGUAGE sql \
	 IMMUTABLE PARALLEL SAFE AS $$ SELECT coalesce(array_agg(lower(item #>> '{}')), \
	 '{}') FROM jsonb_path_query(target, 'lax $.*[*]') AS item $$",
	"CREATE INDEX admin_audit_events_target ON admin_audit_events USING gin \
	 (admin_audit_target_ids(target))",
	"CREATE INDEX admin_audit_events_tool ON admin_audit_events (tool, id) WHERE tool IS \
	 NOT NULL"
];

const DOWN: &[&str] = &[
	"DROP INDEX IF EXISTS admin_audit_events_tool",
	"DROP INDEX IF EXISTS admin_audit_events_target",
	"DROP FUNCTION IF EXISTS admin_audit_target_ids(jsonb)"
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		let db = manager.get_connection();
		for statement in UP {
			db.execute_unprepared(statement).await?;
		}
		Ok(())
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		let db = manager.get_connection();
		for statement in DOWN {
			db.execute_unprepared(statement).await?;
		}
		Ok(())
	}
}
