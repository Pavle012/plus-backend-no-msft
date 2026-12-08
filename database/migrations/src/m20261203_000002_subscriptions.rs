use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum Subscription {
	Table,
	Id,
	ProviderSubscriptionId,
	PlayerId,
	BundleId,
	ProductId,
	Status,
	BillingCycleSequence,
	CurrentPeriodStart,
	CurrentPeriodEnd,
	CancelAtPeriodEnd,
	CanceledAt,
	CancelReason,
	CreatedAt,
	UpdatedAt,
}

#[derive(DeriveIden)]
enum Transaction {
	Table,
	SubscriptionId,
}

#[derive(DeriveIden)]
enum OwnershipGrant {
	Table,
	Days,
	EndsAt,
}

#[derive(DeriveIden)]
enum ProductSettings {
	Table,
	ExpiresAfterDays,
	SubscriptionMonths,
}

#[derive(DeriveIden)]
enum User {
	Table,
	Id,
}

#[derive(DeriveIden)]
enum Bundles {
	Table,
	Id,
}

const PLAYER_IDX: &str = "subscription_player_idx";
const TRANSACTION_IDX: &str = "transaction_subscription_idx";
const TRANSACTION_FK: &str = "transaction_subscription_id_fkey";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.create_table(
				Table::create()
					.table(Subscription::Table)
					.if_not_exists()
					.col(
						ColumnDef::new(Subscription::Id)
							.integer()
							.auto_increment()
							.primary_key(),
					)
					.col(
						ColumnDef::new(Subscription::ProviderSubscriptionId)
							.text()
							.not_null()
							.unique_key(),
					)
					.col(ColumnDef::new(Subscription::PlayerId).integer().not_null())
					.col(ColumnDef::new(Subscription::BundleId).integer().null())
					.col(ColumnDef::new(Subscription::ProductId).text().not_null())
					.col(ColumnDef::new(Subscription::Status).text().not_null())
					.col(
						ColumnDef::new(Subscription::BillingCycleSequence)
							.integer()
							.not_null()
							.default(0),
					)
					.col(
						ColumnDef::new(Subscription::CurrentPeriodStart)
							.timestamp_with_time_zone()
							.null(),
					)
					.col(
						ColumnDef::new(Subscription::CurrentPeriodEnd)
							.timestamp_with_time_zone()
							.null(),
					)
					.col(
						ColumnDef::new(Subscription::CancelAtPeriodEnd)
							.boolean()
							.not_null()
							.default(false),
					)
					.col(
						ColumnDef::new(Subscription::CanceledAt)
							.timestamp_with_time_zone()
							.null(),
					)
					.col(ColumnDef::new(Subscription::CancelReason).text().null())
					.col(
						ColumnDef::new(Subscription::CreatedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.col(
						ColumnDef::new(Subscription::UpdatedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.foreign_key(
						ForeignKey::create()
							.from(Subscription::Table, Subscription::PlayerId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.foreign_key(
						ForeignKey::create()
							.from(Subscription::Table, Subscription::BundleId)
							.to(Bundles::Table, Bundles::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.to_owned(),
			)
			.await?;
		manager
			.create_index(
				Index::create()
					.if_not_exists()
					.name(PLAYER_IDX)
					.table(Subscription::Table)
					.col(Subscription::PlayerId)
					.to_owned(),
			)
			.await?;

		manager
			.alter_table(
				Table::alter()
					.table(Transaction::Table)
					.add_column(ColumnDef::new(Transaction::SubscriptionId).integer().null())
					.add_foreign_key(
						TableForeignKey::new()
							.name(TRANSACTION_FK)
							.from_tbl(Transaction::Table)
							.from_col(Transaction::SubscriptionId)
							.to_tbl(Subscription::Table)
							.to_col(Subscription::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.to_owned(),
			)
			.await?;
		manager
			.create_index(
				Index::create()
					.if_not_exists()
					.name(TRANSACTION_IDX)
					.table(Transaction::Table)
					.col(Transaction::SubscriptionId)
					.and_where(Expr::col(Transaction::SubscriptionId).is_not_null())
					.to_owned(),
			)
			.await?;

		manager
			.alter_table(
				Table::alter()
					.table(OwnershipGrant::Table)
					.add_column(
						ColumnDef::new(OwnershipGrant::EndsAt)
							.timestamp_with_time_zone()
							.null()
							.check(
								Expr::col(OwnershipGrant::EndsAt)
									.is_null()
									.or(Expr::col(OwnershipGrant::Days).is_null()),
							),
					)
					.to_owned(),
			)
			.await?;

		manager
			.alter_table(
				Table::alter()
					.table(ProductSettings::Table)
					.add_column(
						ColumnDef::new(ProductSettings::SubscriptionMonths)
							.integer()
							.null()
							.check(
								Expr::col(ProductSettings::SubscriptionMonths)
									.is_null()
									.or(Expr::col(ProductSettings::SubscriptionMonths)
										.gte(1)
										.and(Expr::col(ProductSettings::ExpiresAfterDays).is_null())),
							),
					)
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.alter_table(
				Table::alter()
					.table(ProductSettings::Table)
					.drop_column(ProductSettings::SubscriptionMonths)
					.to_owned(),
			)
			.await?;
		manager
			.alter_table(
				Table::alter()
					.table(OwnershipGrant::Table)
					.drop_column(OwnershipGrant::EndsAt)
					.to_owned(),
			)
			.await?;
		manager
			.alter_table(
				Table::alter()
					.table(Transaction::Table)
					.drop_column(Transaction::SubscriptionId)
					.to_owned(),
			)
			.await?;
		manager
			.drop_table(Table::drop().table(Subscription::Table).to_owned())
			.await
	}
}
