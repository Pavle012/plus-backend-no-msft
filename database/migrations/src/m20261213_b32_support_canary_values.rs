use sea_orm_migration::prelude::*;

use crate::enum_guard::refuse_if_used;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		let db = manager.get_connection();
		db.execute_unprepared(
			"ALTER TYPE support_review_source ADD VALUE IF NOT EXISTS 'canary'"
		)
		.await?;
		db.execute_unprepared(
			"ALTER TYPE support_read_via ADD VALUE IF NOT EXISTS 'agent'"
		)
		.await?;
		Ok(())
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		refuse_if_used(manager, "support_review_source", &["canary"]).await?;
		refuse_if_used(manager, "support_read_via", &["agent"]).await
	}
}
