use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"ALTER TABLE support_issues ADD COLUMN count_comment_id bigint, ADD COLUMN \
	 count_comment_due_at timestamptz, ADD COLUMN after_fix_at timestamptz",
	"ALTER TABLE support_ticket_issues ADD COLUMN after_fix_at timestamptz",
	"CREATE INDEX support_issues_count_comment_due ON support_issues \
	 (count_comment_due_at) WHERE count_comment_due_at IS NOT NULL",
	"CREATE FUNCTION support_issue_count_due() RETURNS trigger AS $$ BEGIN IF TG_OP <> \
	 'DELETE' THEN UPDATE support_issues SET count_comment_due_at = now() WHERE id = \
	 NEW.issue_id AND gone_at IS NULL; END IF; IF TG_OP <> 'INSERT' THEN UPDATE \
	 support_issues SET count_comment_due_at = now() WHERE id = OLD.issue_id AND \
	 gone_at IS NULL; END IF; RETURN NULL; END $$ LANGUAGE plpgsql",
	"CREATE TRIGGER support_issue_count_due AFTER INSERT OR UPDATE OR DELETE ON \
	 support_ticket_issues FOR EACH ROW EXECUTE FUNCTION support_issue_count_due()"
];

const DOWN: &[&str] = &[
	"DROP TRIGGER IF EXISTS support_issue_count_due ON support_ticket_issues",
	"DROP FUNCTION IF EXISTS support_issue_count_due()",
	"DROP INDEX IF EXISTS support_issues_count_comment_due",
	"ALTER TABLE support_ticket_issues DROP COLUMN IF EXISTS after_fix_at",
	"ALTER TABLE support_issues DROP COLUMN IF EXISTS count_comment_id, DROP COLUMN IF \
	 EXISTS count_comment_due_at, DROP COLUMN IF EXISTS after_fix_at"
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
