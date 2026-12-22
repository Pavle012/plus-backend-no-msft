use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"CREATE TYPE support_test_build_outcome AS ENUM ('fixed', 'still_broken', \
	 'new_problem')",
	"CREATE TABLE support_test_build_outcomes (
		test_build_id uuid NOT NULL REFERENCES support_test_builds(id) ON DELETE CASCADE,
		ticket_id uuid NOT NULL REFERENCES support_tickets(id) ON DELETE CASCADE,
		contact_id uuid NOT NULL REFERENCES support_contacts(id) ON DELETE CASCADE,
		outcome support_test_build_outcome NOT NULL,
		channel support_channel NOT NULL,
		created_at timestamptz NOT NULL DEFAULT now(),
		updated_at timestamptz NOT NULL DEFAULT now(),
		PRIMARY KEY (test_build_id, contact_id)
	)",
	"CREATE INDEX support_test_build_outcomes_ticket ON support_test_build_outcomes \
	 (ticket_id)",
	"CREATE INDEX support_test_build_outcomes_contact ON support_test_build_outcomes \
	 (contact_id)",
	"CREATE TABLE support_test_build_asks (
		test_build_id uuid PRIMARY KEY REFERENCES support_test_builds(id) ON DELETE CASCADE,
		first_downloaded_at timestamptz NOT NULL,
		asked_at timestamptz
	)",
	"CREATE INDEX support_test_build_asks_due ON support_test_build_asks \
	 (first_downloaded_at) WHERE asked_at IS NULL"
];

const DOWN: &[&str] = &[
	"DROP TABLE IF EXISTS support_test_build_asks",
	"DROP TABLE IF EXISTS support_test_build_outcomes",
	"DROP TYPE IF EXISTS support_test_build_outcome"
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
