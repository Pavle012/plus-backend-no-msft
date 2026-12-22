use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"CREATE TABLE support_feed (
		ticket_id uuid PRIMARY KEY REFERENCES support_tickets(id) ON DELETE CASCADE,
		entered_at timestamptz NOT NULL DEFAULT now(),
		overdue_hours smallint,
		overdue_since timestamptz,
		overdue_at timestamptz
	)",
	"CREATE INDEX support_push_subscriptions_user ON support_push_subscriptions \
	 (user_id)"
];

const DOWN: &[&str] = &[
	"DROP INDEX IF EXISTS support_push_subscriptions_user",
	"DROP TABLE IF EXISTS support_feed"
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
