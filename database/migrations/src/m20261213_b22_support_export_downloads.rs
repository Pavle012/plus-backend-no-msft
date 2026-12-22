use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"ALTER TABLE support_data_exports ADD COLUMN downloaded_by integer REFERENCES \
	 \"user\"(id) ON DELETE SET NULL",
	"ALTER TABLE support_data_exports ADD COLUMN failure_reason text"
];

const DOWN: &[&str] = &[
	"ALTER TABLE support_data_exports DROP COLUMN IF EXISTS failure_reason",
	"ALTER TABLE support_data_exports DROP COLUMN IF EXISTS downloaded_by"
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
