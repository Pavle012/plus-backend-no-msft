use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"ALTER TABLE support_release_watches ADD COLUMN issue_id uuid REFERENCES \
	 support_issues(id) ON DELETE SET NULL",
	"WITH found AS (SELECT e.data->>'watch_id' AS watch_id, min(e.data->>'issue_id') \
	 AS issue_id FROM support_events e WHERE e.kind = 'release_watch' AND \
	 e.data->>'watch_id' IS NOT NULL AND e.data->>'issue_id' IS NOT NULL GROUP BY \
	 e.data->>'watch_id' HAVING count(DISTINCT e.data->>'issue_id') = 1) UPDATE \
	 support_release_watches w SET issue_id = i.id FROM found f JOIN support_issues i \
	 ON i.id::text = f.issue_id WHERE w.id::text = f.watch_id AND w.source = 'issue'",
	"CREATE INDEX support_release_watches_issue ON support_release_watches (issue_id) \
	 WHERE issue_id IS NOT NULL"
];

const DOWN: &[&str] = &[
	"DROP INDEX IF EXISTS support_release_watches_issue",
	"ALTER TABLE support_release_watches DROP COLUMN IF EXISTS issue_id"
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
