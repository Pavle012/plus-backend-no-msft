use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"ALTER TABLE support_test_build_outcomes ADD COLUMN IF NOT EXISTS \
	 follow_up_ticket_id uuid REFERENCES support_tickets(id) ON DELETE SET NULL"
];

const DOWN: &[&str] = &[
	"ALTER TABLE support_test_build_outcomes DROP COLUMN IF EXISTS follow_up_ticket_id"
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
