use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"CREATE TABLE support_release_checks (project_id uuid PRIMARY KEY REFERENCES \
	 support_projects (id) ON DELETE CASCADE, source text NOT NULL, latest text, error \
	 text, state text NOT NULL, failures integer NOT NULL DEFAULT 0, checked_at \
	 timestamptz NOT NULL)"
];

const DOWN: &[&str] = &["DROP TABLE IF EXISTS support_release_checks"];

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
