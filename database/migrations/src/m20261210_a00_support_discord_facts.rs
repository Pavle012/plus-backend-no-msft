use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"ALTER TABLE support_contacts ADD COLUMN discord_username text, ADD COLUMN \
	 guild_joined_at timestamptz",
	"ALTER TABLE support_messages ADD COLUMN discord_slot smallint CHECK (discord_slot \
	 BETWEEN 1 AND 3)",
	"ALTER TABLE support_queued_messages ADD COLUMN discord_slot smallint CHECK \
	 (discord_slot BETWEEN 1 AND 3)"
];

const DOWN: &[&str] = &[
	"ALTER TABLE support_queued_messages DROP COLUMN IF EXISTS discord_slot",
	"ALTER TABLE support_messages DROP COLUMN IF EXISTS discord_slot",
	"ALTER TABLE support_contacts DROP COLUMN IF EXISTS guild_joined_at, DROP COLUMN IF \
	 EXISTS discord_username"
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
