use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"ALTER TABLE support_test_builds ADD COLUMN target_set_at timestamptz",
	"UPDATE support_test_builds SET target_set_at = created_at WHERE target_version IS \
	 NOT NULL",
	"ALTER TABLE support_test_build_installs ADD COLUMN instance_name text"
];

const DOWN: &[&str] = &[
	"ALTER TABLE support_test_build_installs DROP COLUMN IF EXISTS instance_name",
	"ALTER TABLE support_test_builds DROP COLUMN IF EXISTS target_set_at"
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
