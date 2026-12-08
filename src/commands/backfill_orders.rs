use entities::{
	prelude::*, sea_orm_active_enums::TransactionProvider, transaction, transaction_line,
};
use sea_orm::{
	ActiveModelTrait as _, ColumnTrait as _, Database, DatabaseConnection, DbErr,
	EntityTrait, QueryFilter as _, Set, TransactionTrait as _, sea_query::Expr,
};
use tracing::{info, warn};

use crate::{
	commands::BackfillOrdersArgs,
	database::OrderCharge,
	paynow::{PayNowClient, PayNowError},
};

#[derive(Debug, thiserror::Error)]
enum BackfillError {
	#[error(transparent)]
	PayNow(#[from] PayNowError),
	#[error(transparent)]
	Database(#[from] DbErr),
}

pub(crate) async fn run(args: BackfillOrdersArgs) {
	let database = Database::connect(&args.database_url)
		.await
		.expect("Unable to connect to database");
	let client = PayNowClient::new(
		&args.paynow_api_base,
		&args.paynow_store_id,
		&args.paynow_api_key,
	);

	// Every PayNow order, $0 ones from before free checkouts skipped PayNow
	// included.
	let mut query = Transaction::find()
		.filter(transaction::Column::Provider.eq(TransactionProvider::Paynow))
		.filter(transaction::Column::ProviderTransactionId.is_not_null());
	if !args.all {
		query = query.filter(transaction::Column::CompletedAt.is_null());
	}
	let transactions = query.all(&database).await.expect("Unable to read orders");

	info!(count = transactions.len(), "Backfilling PayNow orders");

	let (mut updated, mut failed) = (0, 0);
	for (index, transaction) in transactions.into_iter().enumerate() {
		let order_id = transaction.provider_transaction_id.clone().unwrap_or_default();
		match backfill(&database, &client, &order_id, transaction).await {
			Ok(()) => updated += 1,
			Err(error) => {
				failed += 1;
				warn!(order = order_id, "Unable to backfill order: {error}");
			}
		}
		if (index + 1) % 100 == 0 {
			info!(done = index + 1, "Backfilling PayNow orders");
		}
	}

	// Free checkouts granted without PayNow: nothing to read back, and nothing
	// was charged.
	let free = Transaction::update_many()
		.col_expr(
			transaction::Column::OrderedAt,
			Expr::col(transaction::Column::CreatedAt).into(),
		)
		.col_expr(
			transaction::Column::CompletedAt,
			Expr::col(transaction::Column::CreatedAt).into(),
		)
		.col_expr(transaction::Column::SubtotalMinor, Expr::value(0_i64))
		.col_expr(transaction::Column::TaxMinor, Expr::value(0_i64))
		.filter(transaction::Column::Provider.eq(TransactionProvider::Polyfrost))
		.filter(transaction::Column::CompletedAt.is_null())
		.exec(&database)
		.await
		.expect("Unable to backfill free orders")
		.rows_affected;

	info!(updated, failed, free, "Backfill finished");
}

async fn backfill(
	database: &DatabaseConnection,
	client: &PayNowClient,
	order_id: &str,
	transaction: transaction::Model,
) -> Result<(), BackfillError> {
	let order = client.order(order_id).await?;

	let txn = database.begin().await?;

	let mut update: transaction::ActiveModel = transaction.into();
	OrderCharge::from(&order).apply(&mut update);
	update.update(&txn).await?;

	for line in &order.lines {
		TransactionLine::update_many()
			.set(transaction_line::ActiveModel {
				price_minor: Set(line.price),
				discount_minor: Set(line.discount_amount),
				subtotal_minor: Set(line.subtotal_amount),
				tax_minor: Set(line.tax_amount),
				total_minor: Set(line.total_amount),
				product_name: Set(line.product_name.clone()),
				sale_id: Set(line.sale_id.clone()),
				..Default::default()
			})
			.filter(transaction_line::Column::ProviderLineId.eq(&line.id))
			.exec(&txn)
			.await?;
	}

	txn.commit().await?;
	Ok(())
}
