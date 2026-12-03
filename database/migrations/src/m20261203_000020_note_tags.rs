use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum AnalyticsNoteTag {
	Table,
	Id,
	Name,
	/// `#rrggbb`.
	Color,
}

#[derive(DeriveIden)]
enum AnalyticsNote {
	Table,
	TagId,
	Color,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.create_table(
				Table::create()
					.table(AnalyticsNoteTag::Table)
					.if_not_exists()
					.col(
						ColumnDef::new(AnalyticsNoteTag::Id)
							.integer()
							.not_null()
							.auto_increment()
							.primary_key(),
					)
					.col(ColumnDef::new(AnalyticsNoteTag::Name).text().not_null().unique_key())
					.col(ColumnDef::new(AnalyticsNoteTag::Color).text().not_null())
					.to_owned(),
			)
			.await?;

		manager
			.alter_table(
				Table::alter()
					.table(AnalyticsNote::Table)
					.add_column(ColumnDef::new(AnalyticsNote::TagId).integer())
					.add_column(ColumnDef::new(AnalyticsNote::Color).text())
					.add_foreign_key(
						TableForeignKey::new()
							.name("fk_analytics_note_tag")
							.from_tbl(AnalyticsNote::Table)
							.from_col(AnalyticsNote::TagId)
							.to_tbl(AnalyticsNoteTag::Table)
							.to_col(AnalyticsNoteTag::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.alter_table(
				Table::alter()
					.table(AnalyticsNote::Table)
					.drop_foreign_key(Alias::new("fk_analytics_note_tag"))
					.drop_column(AnalyticsNote::TagId)
					.drop_column(AnalyticsNote::Color)
					.to_owned(),
			)
			.await?;
		manager
			.drop_table(Table::drop().table(AnalyticsNoteTag::Table).to_owned())
			.await
	}
}
