use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum Subscription {
	Table,
	ProviderSubscriptionId,
}

#[derive(DeriveIden)]
enum User {
	Table,
	InviteAdjustment,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		// Null for subscriptions staff granted, which PayNow never bills.
		manager
			.alter_table(
				Table::alter()
					.table(Subscription::Table)
					.modify_column(ColumnDef::new(Subscription::ProviderSubscriptionId).text().null())
					.to_owned(),
			)
			.await?;
		// Added to the counted referrals, so staff can set a player's invite count.
		manager
			.alter_table(
				Table::alter()
					.table(User::Table)
					.add_column(
						ColumnDef::new(User::InviteAdjustment)
							.integer()
							.not_null()
							.default(0),
					)
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.alter_table(
				Table::alter()
					.table(User::Table)
					.drop_column(User::InviteAdjustment)
					.to_owned(),
			)
			.await?;
		manager
			.exec_stmt(
				Query::delete()
					.from_table(Subscription::Table)
					.and_where(Expr::col(Subscription::ProviderSubscriptionId).is_null())
					.to_owned(),
			)
			.await?;
		manager
			.alter_table(
				Table::alter()
					.table(Subscription::Table)
					.modify_column(ColumnDef::new(Subscription::ProviderSubscriptionId).text().not_null())
					.to_owned(),
			)
			.await
	}
}
