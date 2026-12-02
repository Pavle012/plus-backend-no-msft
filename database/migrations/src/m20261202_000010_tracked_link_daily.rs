use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum TrackedLinks {
	Table,
	Slug,
}

#[derive(DeriveIden)]
enum TrackedLinkDaily {
	Table,
	Slug,
	Day,
	Clicks,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.create_table(
				Table::create()
					.table(TrackedLinkDaily::Table)
					.if_not_exists()
					.col(ColumnDef::new(TrackedLinkDaily::Slug).text().not_null())
					.col(ColumnDef::new(TrackedLinkDaily::Day).date().not_null())
					.col(
						ColumnDef::new(TrackedLinkDaily::Clicks)
							.big_integer()
							.not_null()
							.default(0),
					)
					.primary_key(
						Index::create()
							.col(TrackedLinkDaily::Slug)
							.col(TrackedLinkDaily::Day),
					)
					.foreign_key(
						ForeignKey::create()
							.from(TrackedLinkDaily::Table, TrackedLinkDaily::Slug)
							.to(TrackedLinks::Table, TrackedLinks::Slug)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.drop_table(Table::drop().table(TrackedLinkDaily::Table).to_owned())
			.await
	}
}
