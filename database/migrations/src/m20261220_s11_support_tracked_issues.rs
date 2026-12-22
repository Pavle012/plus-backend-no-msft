use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"CREATE TABLE support_tracked_issues (
		id bigserial PRIMARY KEY,
		ticket_id uuid NOT NULL REFERENCES support_tickets(id) ON DELETE CASCADE,
		key text NOT NULL CHECK (char_length(key) BETWEEN 1 AND 80 AND key = lower(key)),
		title text,
		state text NOT NULL DEFAULT 'open' CHECK (state IN ('open', 'waiting_player', \
	 'waiting_release', 'done')),
		resolution support_resolution,
		resolution_detail text,
		issue_id uuid REFERENCES support_issues(id) ON DELETE SET NULL,
		snooze_release jsonb,
		created_at timestamptz NOT NULL DEFAULT now(),
		updated_at timestamptz NOT NULL DEFAULT now(),
		done_at timestamptz,
		UNIQUE (ticket_id, key),
		CHECK ((state = 'done') = (resolution IS NOT NULL)),
		CHECK ((state = 'done') = (done_at IS NOT NULL)),
		CHECK (snooze_release IS NULL OR state = 'waiting_release'),
		CHECK (resolution_detail IS NULL OR state = 'done')
	)",
	"CREATE INDEX support_tracked_issues_release ON support_tracked_issues \
	 ((snooze_release->>'project_id')) WHERE snooze_release IS NOT NULL"
];

const DOWN: &[&str] = &["DROP TABLE IF EXISTS support_tracked_issues"];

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
