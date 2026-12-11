use sea_orm_migration::prelude::*;

const UP: &[&str] = &[
	"ALTER TABLE staff_access_log ADD COLUMN via audit_via",
	"UPDATE staff_access_log l SET via = COALESCE((SELECT i.via::text::audit_via FROM \
	 staff_impersonations i WHERE i.id = l.impersonation_id), CASE WHEN l.api_token_id IS \
	 NOT NULL THEN 'api' ELSE 'panel' END::audit_via)"
];

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		for statement in UP {
			manager.get_connection().execute_unprepared(statement).await?;
		}
		Ok(())
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.get_connection()
			.execute_unprepared("ALTER TABLE staff_access_log DROP COLUMN IF EXISTS via")
			.await?;
		Ok(())
	}
}
