use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum GroupMessages {
	Table,
	SentByTokenId
}

#[derive(DeriveIden)]
enum ApiToken {
	Table,
	Id
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.alter_table(
				Table::alter()
					.table(GroupMessages::Table)
					.add_column(ColumnDef::new(GroupMessages::SentByTokenId).integer().null())
					.add_foreign_key(
						TableForeignKey::new()
							.from_tbl(GroupMessages::Table)
							.from_col(GroupMessages::SentByTokenId)
							.to_tbl(ApiToken::Table)
							.to_col(ApiToken::Id)
							.on_delete(ForeignKeyAction::SetNull)
					)
					.to_owned()
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.alter_table(
				Table::alter()
					.table(GroupMessages::Table)
					.drop_column(GroupMessages::SentByTokenId)
					.to_owned()
			)
			.await
	}
}
