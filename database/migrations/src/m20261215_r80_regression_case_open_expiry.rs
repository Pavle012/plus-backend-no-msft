use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"ALTER TABLE support_regression_cases ALTER COLUMN expires_at DROP NOT NULL",
	"UPDATE support_regression_cases c SET expires_at = NULL FROM support_tickets t WHERE \
	 c.ticket_id = t.id AND t.closed_at IS NULL"
];

const DOWN: &[&str] = &[
	"UPDATE support_regression_cases SET expires_at = created_at + interval '365 days' \
	 WHERE expires_at IS NULL",
	"ALTER TABLE support_regression_cases ALTER COLUMN expires_at SET NOT NULL"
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
