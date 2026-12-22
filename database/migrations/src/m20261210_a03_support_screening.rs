use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"CREATE TABLE support_screenings (
		id bigserial PRIMARY KEY,
		source text NOT NULL,
		item_id text NOT NULL,
		contact_id uuid NOT NULL REFERENCES support_contacts(id) ON DELETE CASCADE,
		ticket_id uuid REFERENCES support_tickets(id) ON DELETE SET NULL,
		text_hash text NOT NULL,
		state text NOT NULL,
		layer smallint,
		reason text,
		event_id bigint,
		flagged_at timestamptz,
		cleared_at timestamptz,
		cleared_by integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		attempts integer NOT NULL DEFAULT 0,
		screened_at timestamptz,
		created_at timestamptz NOT NULL DEFAULT now(),
		updated_at timestamptz NOT NULL DEFAULT now(),
		UNIQUE (source, item_id)
	)",
	"CREATE INDEX support_screenings_flags ON support_screenings (contact_id, \
	 flagged_at) WHERE state = 'flagged'",
	"CREATE INDEX support_screenings_pending ON support_screenings (ticket_id) WHERE \
	 state = 'pending'",
	"CREATE INDEX support_screenings_event ON support_screenings (event_id) WHERE \
	 event_id IS NOT NULL",
	"ALTER TABLE support_agent_turns ADD COLUMN screening_error boolean NOT NULL \
	 DEFAULT false"
];

const DOWN: &[&str] = &[
	"ALTER TABLE support_agent_turns DROP COLUMN IF EXISTS screening_error",
	"DROP TABLE IF EXISTS support_screenings"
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
