use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"ALTER TABLE support_test_builds ADD COLUMN sent_at timestamptz",
	"UPDATE support_test_builds SET sent_at = created_at",
	"CREATE INDEX support_test_builds_unsent ON support_test_builds (created_at) WHERE \
	 sent_at IS NULL"
];

const DOWN: &[&str] = &[
	"DROP INDEX IF EXISTS support_test_builds_unsent",
	"ALTER TABLE support_test_builds DROP COLUMN IF EXISTS sent_at"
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
