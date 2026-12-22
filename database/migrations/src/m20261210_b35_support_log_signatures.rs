use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"CREATE INDEX support_tickets_log_signatures ON support_tickets USING GIN \
	 ((log_summary -> 'signatures') jsonb_path_ops)",
	"CREATE INDEX support_ticket_issues_issue ON support_ticket_issues (issue_id)"
];

const DOWN: &[&str] = &[
	"DROP INDEX IF EXISTS support_ticket_issues_issue",
	"DROP INDEX IF EXISTS support_tickets_log_signatures"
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
