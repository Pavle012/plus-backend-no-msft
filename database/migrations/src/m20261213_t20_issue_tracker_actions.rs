use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"CREATE TABLE issue_workarounds (
		issue_id uuid PRIMARY KEY REFERENCES github_issues(id) ON DELETE CASCADE,
		text text CHECK (char_length(text) <= 300),
		draft_text text CHECK (char_length(draft_text) <= 300),
		written_by integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		written_at timestamptz NOT NULL DEFAULT now(),
		approved_by integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		approved_at timestamptz,
		sent_at timestamptz,
		sent_by integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		updated_at timestamptz NOT NULL DEFAULT now()
	)",
	"CREATE TABLE issue_workaround_sends (
		issue_id uuid NOT NULL REFERENCES github_issues(id) ON DELETE CASCADE,
		ticket_id uuid NOT NULL REFERENCES support_tickets(id) ON DELETE CASCADE,
		approved_at timestamptz NOT NULL,
		sent_at timestamptz NOT NULL DEFAULT now(),
		PRIMARY KEY (issue_id, ticket_id, approved_at)
	)",
	"CREATE INDEX issue_workaround_sends_ticket ON issue_workaround_sends (ticket_id)",
	"CREATE TABLE issue_ticket_sends (
		id uuid PRIMARY KEY,
		issue_id uuid NOT NULL REFERENCES github_issues(id) ON DELETE CASCADE,
		sent_by integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		kind text NOT NULL CHECK (kind IN ('test_build', 'question')),
		test_build_batch_id uuid,
		text text,
		results jsonb NOT NULL DEFAULT '[]',
		created_at timestamptz NOT NULL DEFAULT now()
	)",
	"CREATE INDEX issue_ticket_sends_issue ON issue_ticket_sends (issue_id, created_at DESC)",
	"ALTER TABLE support_test_builds ADD COLUMN batch_id uuid",
	"CREATE INDEX support_test_builds_batch ON support_test_builds (batch_id) WHERE batch_id IS NOT NULL",
	"CREATE INDEX support_test_builds_s3_key ON support_test_builds (s3_key)"
];

const DOWN: &[&str] = &[
	"DROP INDEX IF EXISTS support_test_builds_s3_key",
	"DROP INDEX IF EXISTS support_test_builds_batch",
	"ALTER TABLE support_test_builds DROP COLUMN IF EXISTS batch_id",
	"DROP TABLE IF EXISTS issue_ticket_sends",
	"DROP TABLE IF EXISTS issue_workaround_sends",
	"DROP TABLE IF EXISTS issue_workarounds"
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
