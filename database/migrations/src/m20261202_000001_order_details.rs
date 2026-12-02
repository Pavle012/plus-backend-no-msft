use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum Transaction {
	Table,
	BillingEmail,
	BillingName,
	BillingCountry,
	SubtotalMinor,
	TaxMinor,
	TaxInclusive,
	AppliedCoupons,
	OrderedAt,
	CompletedAt,
}

#[derive(DeriveIden)]
enum TransactionLine {
	Table,
	ProductName,
	SaleId,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.alter_table(
				Table::alter()
					.table(Transaction::Table)
					.add_column_if_not_exists(
						ColumnDef::new(Transaction::BillingEmail).text().null(),
					)
					.add_column_if_not_exists(
						ColumnDef::new(Transaction::BillingName).text().null(),
					)
					.add_column_if_not_exists(
						ColumnDef::new(Transaction::BillingCountry).text().null(),
					)
					.add_column_if_not_exists(
						ColumnDef::new(Transaction::SubtotalMinor).big_integer().null(),
					)
					.add_column_if_not_exists(
						ColumnDef::new(Transaction::TaxMinor).big_integer().null(),
					)
					.add_column_if_not_exists(
						ColumnDef::new(Transaction::TaxInclusive).boolean().null(),
					)
					.add_column_if_not_exists(
						ColumnDef::new(Transaction::AppliedCoupons).json_binary().null(),
					)
					.add_column_if_not_exists(
						ColumnDef::new(Transaction::OrderedAt)
							.timestamp_with_time_zone()
							.null(),
					)
					.add_column_if_not_exists(
						ColumnDef::new(Transaction::CompletedAt)
							.timestamp_with_time_zone()
							.null(),
					)
					.to_owned(),
			)
			.await?;

		manager
			.alter_table(
				Table::alter()
					.table(TransactionLine::Table)
					.add_column_if_not_exists(
						ColumnDef::new(TransactionLine::ProductName).text().null(),
					)
					.add_column_if_not_exists(
						ColumnDef::new(TransactionLine::SaleId).text().null(),
					)
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.alter_table(
				Table::alter()
					.table(TransactionLine::Table)
					.drop_column(TransactionLine::ProductName)
					.drop_column(TransactionLine::SaleId)
					.to_owned(),
			)
			.await?;

		manager
			.alter_table(
				Table::alter()
					.table(Transaction::Table)
					.drop_column(Transaction::BillingEmail)
					.drop_column(Transaction::BillingName)
					.drop_column(Transaction::BillingCountry)
					.drop_column(Transaction::SubtotalMinor)
					.drop_column(Transaction::TaxMinor)
					.drop_column(Transaction::TaxInclusive)
					.drop_column(Transaction::AppliedCoupons)
					.drop_column(Transaction::OrderedAt)
					.drop_column(Transaction::CompletedAt)
					.to_owned(),
			)
			.await
	}
}
