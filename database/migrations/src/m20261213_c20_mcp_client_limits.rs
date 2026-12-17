use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"ALTER TABLE oauth_requests ADD limits jsonb",
	"ALTER TABLE oauth_grants ADD limits jsonb"
];

const DOWN: &[&str] = &[
	"ALTER TABLE oauth_grants DROP COLUMN IF EXISTS limits",
	"ALTER TABLE oauth_requests DROP COLUMN IF EXISTS limits"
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
