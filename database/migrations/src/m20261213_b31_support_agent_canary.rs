use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"ALTER TABLE support_agent_turns ADD COLUMN IF NOT EXISTS canary_id uuid",
	"CREATE INDEX IF NOT EXISTS support_agent_turns_canary ON support_agent_turns \
	 (canary_id, ticket_id) WHERE canary_id IS NOT NULL"
];

const DOWN: &[&str] = &[
	"DROP INDEX IF EXISTS support_agent_turns_canary",
	"ALTER TABLE support_agent_turns DROP COLUMN IF EXISTS canary_id"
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
