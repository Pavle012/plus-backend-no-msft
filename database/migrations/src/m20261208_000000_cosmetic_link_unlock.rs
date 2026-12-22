use sea_orm_migration::prelude::{extension::postgres::Type, *};

use crate::{enum_guard::refuse_if_used, m20261017_000000_create_linked_accounts::LinkProvider};

#[derive(DeriveMigrationName)]
pub struct Migration;

/// A cosmetic set here is given, free, to every player who links an account
/// with that provider.
#[derive(DeriveIden)]
enum Cosmetic {
	Table,
	UnlockLink,
}

#[derive(DeriveIden)]
enum TransactionProvider {
	#[sea_orm(iden = "transaction_provider")]
	Enum,
	#[sea_orm(iden = "account_link")]
	AccountLink,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.alter_type(
				Type::alter()
					.name(TransactionProvider::Enum)
					.add_value(TransactionProvider::AccountLink)
					.if_not_exists(),
			)
			.await?;

		manager
			.alter_table(
				Table::alter()
					.table(Cosmetic::Table)
					.add_column_if_not_exists(ColumnDef::new(Cosmetic::UnlockLink).custom(LinkProvider).null())
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		refuse_if_used(manager, "transaction_provider", &["account_link"]).await?;
		manager
			.alter_table(
				Table::alter()
					.table(Cosmetic::Table)
					.drop_column(Cosmetic::UnlockLink)
					.to_owned(),
			)
			.await
	}
}
