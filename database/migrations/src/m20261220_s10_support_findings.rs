use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"CREATE TABLE support_findings (
		id bigserial PRIMARY KEY,
		key text NOT NULL CHECK (char_length(key) BETWEEN 1 AND 200),
		ticket_id uuid REFERENCES support_tickets(id) ON DELETE SET NULL,
		contact_id uuid NOT NULL REFERENCES support_contacts(id) ON DELETE CASCADE,
		content text NOT NULL,
		created_at timestamptz NOT NULL DEFAULT now()
	)",
	"CREATE INDEX support_findings_key ON support_findings (lower(key), id)",
	"CREATE INDEX support_findings_ticket ON support_findings (ticket_id) WHERE \
	 ticket_id IS NOT NULL",
	"CREATE INDEX support_findings_contact ON support_findings (contact_id)"
];

const DOWN: &[&str] = &["DROP TABLE IF EXISTS support_findings"];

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
