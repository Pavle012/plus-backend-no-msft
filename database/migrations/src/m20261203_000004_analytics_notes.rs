use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum AnalyticsNote {
	Table,
	Id,
	StartsAt,
	/// Null for a single moment rather than a span.
	EndsAt,
	Title,
	Body,
	CreatedBy,
	CreatedAt,
}

#[derive(DeriveIden)]
enum User {
	Table,
	Id,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.create_table(
				Table::create()
					.table(AnalyticsNote::Table)
					.if_not_exists()
					.col(
						ColumnDef::new(AnalyticsNote::Id)
							.integer()
							.not_null()
							.auto_increment()
							.primary_key(),
					)
					.col(
						ColumnDef::new(AnalyticsNote::StartsAt)
							.timestamp_with_time_zone()
							.not_null(),
					)
					.col(ColumnDef::new(AnalyticsNote::EndsAt).timestamp_with_time_zone())
					.col(ColumnDef::new(AnalyticsNote::Title).text().not_null())
					.col(ColumnDef::new(AnalyticsNote::Body).text())
					.col(ColumnDef::new(AnalyticsNote::CreatedBy).integer())
					.col(
						ColumnDef::new(AnalyticsNote::CreatedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.foreign_key(
						ForeignKey::create()
							.from(AnalyticsNote::Table, AnalyticsNote::CreatedBy)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.drop_table(Table::drop().table(AnalyticsNote::Table).to_owned())
			.await
	}
}
