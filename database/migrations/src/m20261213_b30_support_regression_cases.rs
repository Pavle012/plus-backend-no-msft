use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"CREATE TABLE support_regression_cases (
		id uuid PRIMARY KEY,
		review_id uuid REFERENCES support_reviews(id) ON DELETE SET NULL,
		ticket_id uuid REFERENCES support_tickets(id) ON DELETE SET NULL,
		contact_id uuid NOT NULL REFERENCES support_contacts(id) ON DELETE CASCADE,
		first_messages jsonb NOT NULL,
		attachments jsonb NOT NULL DEFAULT '[]'::jsonb,
		client_info jsonb,
		log_summary jsonb,
		expected jsonb NOT NULL,
		created_by integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		created_at timestamptz NOT NULL DEFAULT now(),
		expires_at timestamptz NOT NULL
	)",
	"CREATE UNIQUE INDEX support_regression_cases_review ON support_regression_cases \
	 (review_id) WHERE review_id IS NOT NULL",
	"CREATE INDEX support_regression_cases_contact ON support_regression_cases \
	 (contact_id)",
	"CREATE INDEX support_regression_cases_ticket ON support_regression_cases \
	 (ticket_id) WHERE ticket_id IS NOT NULL",
	"CREATE INDEX support_regression_cases_expires ON support_regression_cases \
	 (expires_at)"
];

const DOWN: &[&str] = &["DROP TABLE IF EXISTS support_regression_cases"];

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
