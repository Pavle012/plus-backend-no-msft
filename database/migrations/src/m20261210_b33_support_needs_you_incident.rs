use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"ALTER TABLE support_needs_you DROP CONSTRAINT IF EXISTS support_needs_you_kind_check",
	"ALTER TABLE support_needs_you ADD CONSTRAINT support_needs_you_kind_check CHECK (kind IN ('fixed_version', 'duplicate_of', 'github_purge', 'scan_data_removal', 'incident_fix'))",
	"ALTER TABLE support_needs_you ADD COLUMN incident_id uuid REFERENCES support_incidents(id) ON DELETE CASCADE",
	"CREATE INDEX support_needs_you_incident ON support_needs_you (incident_id) WHERE incident_id IS NOT NULL"
];

const DOWN: &[&str] = &[
	"DELETE FROM support_needs_you WHERE kind = 'incident_fix'",
	"DROP INDEX IF EXISTS support_needs_you_incident",
	"ALTER TABLE support_needs_you DROP COLUMN IF EXISTS incident_id",
	"ALTER TABLE support_needs_you DROP CONSTRAINT IF EXISTS support_needs_you_kind_check",
	"ALTER TABLE support_needs_you ADD CONSTRAINT support_needs_you_kind_check CHECK (kind IN ('fixed_version', 'duplicate_of', 'github_purge', 'scan_data_removal'))"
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
