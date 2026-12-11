use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum ClientFeatureDays {
	Table,
	Day,
	Kind,
	Feature,
	WithFeature,
	WithoutFeature,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.create_table(
				Table::create()
					.table(ClientFeatureDays::Table)
					.if_not_exists()
					.col(ColumnDef::new(ClientFeatureDays::Day).date().not_null())
					.col(ColumnDef::new(ClientFeatureDays::Kind).text().not_null())
					.col(ColumnDef::new(ClientFeatureDays::Feature).text().not_null())
					.col(
						ColumnDef::new(ClientFeatureDays::WithFeature)
							.big_integer()
							.not_null()
							.default(0),
					)
					.col(
						ColumnDef::new(ClientFeatureDays::WithoutFeature)
							.big_integer()
							.not_null()
							.default(0),
					)
					.primary_key(
						Index::create()
							.col(ClientFeatureDays::Day)
							.col(ClientFeatureDays::Kind)
							.col(ClientFeatureDays::Feature),
					)
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.drop_table(
				Table::drop()
					.table(ClientFeatureDays::Table)
					.if_exists()
					.to_owned(),
			)
			.await
	}
}
