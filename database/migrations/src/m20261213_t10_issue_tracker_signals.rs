use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"ALTER TABLE github_issues ADD COLUMN reactions_up integer NOT NULL DEFAULT 0",
	"CREATE TABLE issue_fingerprints (
		issue_id uuid NOT NULL REFERENCES github_issues(id) ON DELETE CASCADE,
		fingerprint text NOT NULL,
		source text NOT NULL CHECK (source IN ('tickets', 'github_body', 'maintainer')),
		removed_at timestamptz,
		removed_by integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		added_by integer REFERENCES \"user\"(id) ON DELETE SET NULL,
		created_at timestamptz NOT NULL DEFAULT now(),
		PRIMARY KEY (issue_id, fingerprint)
	)",
	"CREATE INDEX issue_fingerprints_fingerprint ON issue_fingerprints (fingerprint)",
	"CREATE TABLE issue_alerts (
		issue_id uuid NOT NULL REFERENCES github_issues(id) ON DELETE CASCADE,
		kind text NOT NULL CHECK (kind IN ('entered_p0', 'band_jump', 'stale_p0')),
		sent_at timestamptz NOT NULL DEFAULT now(),
		PRIMARY KEY (issue_id, kind)
	)"
];

const DOWN: &[&str] = &[
	"DROP TABLE IF EXISTS issue_alerts",
	"DROP TABLE IF EXISTS issue_fingerprints",
	"ALTER TABLE github_issues DROP COLUMN IF EXISTS reactions_up"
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
