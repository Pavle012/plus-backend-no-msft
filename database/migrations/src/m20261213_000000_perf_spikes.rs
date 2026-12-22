use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum PerfReport {
	Table,
	Spikes,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.alter_table(
				Table::alter()
					.table(PerfReport::Table)
					.add_column(ColumnDef::new(PerfReport::Spikes).json_binary().null())
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.alter_table(
				Table::alter()
					.table(PerfReport::Table)
					.drop_column(PerfReport::Spikes)
					.to_owned(),
			)
			.await
	}
}
