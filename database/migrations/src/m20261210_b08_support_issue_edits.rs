use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"CREATE TABLE support_issue_edits (id uuid PRIMARY KEY, issue_id uuid NOT NULL \
	 UNIQUE REFERENCES support_issues(id) ON DELETE CASCADE, repo text NOT NULL, number \
	 integer NOT NULL, body text NOT NULL, attempts integer NOT NULL DEFAULT 0, \
	 next_attempt_at timestamptz NOT NULL DEFAULT now(), last_error text, created_at \
	 timestamptz NOT NULL DEFAULT now())",
	"CREATE INDEX support_issue_edits_due ON support_issue_edits (next_attempt_at)"
];

const DOWN: &[&str] = &["DROP TABLE IF EXISTS support_issue_edits"];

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
