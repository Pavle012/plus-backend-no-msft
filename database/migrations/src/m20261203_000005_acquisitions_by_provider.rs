use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum AnalyticsDaily {
	Table,
	CosmeticsAcquiredByProvider,
}

#[derive(DeriveIden)]
enum AnalyticsJobState {
	Table,
	JobName,
}

const ANALYTICS_DAILY_JOB: &str = "analytics_daily";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.alter_table(
				Table::alter()
					.table(AnalyticsDaily::Table)
					.add_column(
						ColumnDef::new(AnalyticsDaily::CosmeticsAcquiredByProvider)
							.json_binary()
							.not_null()
							.default(Expr::cust("'{}'::jsonb")),
					)
					.to_owned(),
			)
			.await?;

		// Recompute every day to fill the new column.
		manager
			.exec_stmt(
				Query::delete()
					.from_table(AnalyticsJobState::Table)
					.and_where(Expr::col(AnalyticsJobState::JobName).eq(ANALYTICS_DAILY_JOB))
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.alter_table(
				Table::alter()
					.table(AnalyticsDaily::Table)
					.drop_column(AnalyticsDaily::CosmeticsAcquiredByProvider)
					.to_owned(),
			)
			.await
	}
}
