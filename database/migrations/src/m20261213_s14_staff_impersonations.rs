use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"CREATE TYPE impersonation_mode AS ENUM ('read_only', 'full')",
	"CREATE TYPE impersonation_via AS ENUM ('panel', 'mcp')",
	"CREATE TABLE staff_impersonations (id uuid PRIMARY KEY, staff_user_id integer \
	 REFERENCES \"user\"(id) ON DELETE SET NULL, target_user_id integer REFERENCES \
	 \"user\"(id) ON DELETE SET NULL, mode impersonation_mode NOT NULL DEFAULT \
	 'read_only', reason text NOT NULL, full_reason text, via impersonation_via NOT NULL, \
	 started_at timestamptz NOT NULL DEFAULT now(), expires_at timestamptz NOT NULL, \
	 ended_at timestamptz, ended_by integer REFERENCES \"user\"(id) ON DELETE SET NULL)",
	"CREATE INDEX staff_impersonations_started ON staff_impersonations (started_at DESC, \
	 id)",
	"CREATE INDEX staff_impersonations_open ON staff_impersonations (expires_at) WHERE \
	 ended_at IS NULL",
	"ALTER TABLE staff_access_log ADD COLUMN impersonation_id uuid REFERENCES \
	 staff_impersonations(id) ON DELETE SET NULL, ADD COLUMN mode impersonation_mode, ADD \
	 COLUMN full_reason text, ADD COLUMN ended_at timestamptz",
	"CREATE INDEX staff_access_log_impersonation_id_idx ON staff_access_log \
	 (impersonation_id) WHERE impersonation_id IS NOT NULL",
	"ALTER TABLE admin_audit_events ADD COLUMN IF NOT EXISTS impersonation_id uuid \
	 REFERENCES staff_impersonations(id) ON DELETE SET NULL",
	"ALTER TABLE group_messages ADD COLUMN impersonation_id uuid REFERENCES \
	 staff_impersonations(id) ON DELETE SET NULL"
];

const DOWN: &[&str] = &[
	"ALTER TABLE group_messages DROP COLUMN IF EXISTS impersonation_id",
	"ALTER TABLE admin_audit_events DROP COLUMN IF EXISTS impersonation_id",
	"DROP INDEX IF EXISTS staff_access_log_impersonation_id_idx",
	"ALTER TABLE staff_access_log DROP COLUMN IF EXISTS impersonation_id, DROP COLUMN IF \
	 EXISTS mode, DROP COLUMN IF EXISTS full_reason, DROP COLUMN IF EXISTS ended_at",
	"DROP TABLE IF EXISTS staff_impersonations",
	"DROP TYPE IF EXISTS impersonation_via",
	"DROP TYPE IF EXISTS impersonation_mode"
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
