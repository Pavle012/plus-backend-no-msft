use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"ALTER TABLE support_requests ADD COLUMN message_id bigint REFERENCES \
	 support_messages(id) ON DELETE SET NULL",
	"CREATE INDEX support_requests_message ON support_requests (message_id) WHERE \
	 message_id IS NOT NULL"
];

const DOWN: &[&str] = &[
	"DROP INDEX IF EXISTS support_requests_message",
	"ALTER TABLE support_requests DROP COLUMN IF EXISTS message_id"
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
