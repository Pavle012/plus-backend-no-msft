use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"CREATE TABLE support_audit_runs (
		id uuid PRIMARY KEY,
		batch_id text,
		organization text,
		key_ref text,
		model text NOT NULL,
		status text NOT NULL,
		ticket_ids uuid[] NOT NULL DEFAULT '{}',
		retry_ticket_ids uuid[] NOT NULL DEFAULT '{}',
		requests integer NOT NULL DEFAULT 0,
		findings integer NOT NULL DEFAULT 0,
		error text,
		created_at timestamptz NOT NULL DEFAULT now(),
		ended_at timestamptz
	)",
	"CREATE INDEX support_audit_runs_created ON support_audit_runs (created_at DESC)"
];

const DOWN: &[&str] = &["DROP TABLE IF EXISTS support_audit_runs"];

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
