use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"CREATE FUNCTION admin_audit_target_refs(target jsonb) RETURNS text[] LANGUAGE sql \
	 IMMUTABLE PARALLEL SAFE AS $$ SELECT coalesce(array_agg(lower(entry.key || ':' || \
	 (item #>> '{}'))), '{}') FROM jsonb_each(CASE jsonb_typeof(target) WHEN 'object' \
	 THEN target ELSE '{}'::jsonb END) AS entry, jsonb_array_elements(CASE \
	 jsonb_typeof(entry.value) WHEN 'array' THEN entry.value ELSE \
	 jsonb_build_array(entry.value) END) AS item $$",
	"CREATE INDEX admin_audit_events_target_refs ON admin_audit_events USING gin \
	 (admin_audit_target_refs(target))"
];

const DOWN: &[&str] = &[
	"DROP INDEX IF EXISTS admin_audit_events_target_refs",
	"DROP FUNCTION IF EXISTS admin_audit_target_refs(jsonb)"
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
