use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &str = "CREATE TABLE IF NOT EXISTS perf_afk_daily ( \
	day date NOT NULL, \
	key text NOT NULL, \
	total bigint NOT NULL, \
	PRIMARY KEY (day, key))";
const DOWN: &str = "DROP TABLE IF EXISTS perf_afk_daily";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager.get_connection().execute_unprepared(UP).await?;
		Ok(())
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager.get_connection().execute_unprepared(DOWN).await?;
		Ok(())
	}
}
