use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"ALTER TABLE support_test_build_outcomes ADD COLUMN previous_outcome \
	 support_test_build_outcome"
];

const DOWN: &[&str] = &[
	"ALTER TABLE support_test_build_outcomes DROP COLUMN IF EXISTS previous_outcome"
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
