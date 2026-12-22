use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"CREATE TABLE support_crash_fingerprints (
		fingerprint text PRIMARY KEY,
		project_id uuid REFERENCES support_projects(id) ON DELETE SET NULL,
		exception text NOT NULL,
		frames text[] NOT NULL DEFAULT '{}',
		first_seen_at timestamptz NOT NULL DEFAULT now(),
		last_seen_at timestamptz NOT NULL DEFAULT now(),
		versions jsonb NOT NULL DEFAULT '{}'::jsonb,
		issue_id uuid REFERENCES support_issues(id) ON DELETE SET NULL,
		ignored_at timestamptz,
		ignored_by integer REFERENCES \"user\"(id) ON DELETE SET NULL
	)",
	"CREATE INDEX support_crash_fingerprints_project ON support_crash_fingerprints \
	 (project_id, last_seen_at DESC)",
	"CREATE INDEX support_crash_fingerprints_issue ON support_crash_fingerprints \
	 (issue_id) WHERE issue_id IS NOT NULL",
	"CREATE INDEX support_tickets_fingerprint ON support_tickets ((log_summary ->> \
	 'fingerprint')) WHERE log_summary ->> 'fingerprint' IS NOT NULL",
	"CREATE FUNCTION support_crash_fingerprint_issue() RETURNS trigger AS $$ BEGIN \
	 UPDATE support_crash_fingerprints f SET issue_id = NEW.issue_id FROM \
	 support_tickets t WHERE t.id = NEW.ticket_id AND f.fingerprint = t.log_summary ->> \
	 'fingerprint' AND f.issue_id IS NULL; RETURN NULL; END $$ LANGUAGE plpgsql",
	"CREATE TRIGGER support_crash_fingerprint_issue AFTER INSERT ON \
	 support_ticket_issues FOR EACH ROW EXECUTE FUNCTION \
	 support_crash_fingerprint_issue()"
];

const DOWN: &[&str] = &[
	"DROP TRIGGER IF EXISTS support_crash_fingerprint_issue ON support_ticket_issues",
	"DROP FUNCTION IF EXISTS support_crash_fingerprint_issue()",
	"DROP INDEX IF EXISTS support_tickets_fingerprint",
	"DROP TABLE IF EXISTS support_crash_fingerprints"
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
