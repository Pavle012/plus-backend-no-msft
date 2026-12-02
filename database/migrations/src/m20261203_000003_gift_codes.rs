use sea_orm_migration::prelude::{extension::postgres::Type, *};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum GiftCode {
	Table,
	Id,
	Code,
	Name,
	Rewards,
	MaxRedemptions,
	StartsAt,
	EndsAt,
	Enabled,
	CreatedAt,
}

#[derive(DeriveIden)]
enum GiftCodeRedemption {
	Table,
	GiftCodeId,
	UserId,
	Granted,
	RedeemedAt,
}

#[derive(DeriveIden)]
enum User {
	Table,
	Id,
}

#[derive(DeriveIden)]
enum TransactionProvider {
	#[sea_orm(iden = "transaction_provider")]
	Enum,
	#[sea_orm(iden = "gift_code")]
	GiftCode,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.alter_type(
				Type::alter()
					.name(TransactionProvider::Enum)
					.add_value(TransactionProvider::GiftCode)
					.if_not_exists(),
			)
			.await?;

		manager
			.create_table(
				Table::create()
					.table(GiftCode::Table)
					.if_not_exists()
					.col(
						ColumnDef::new(GiftCode::Id)
							.integer()
							.not_null()
							.auto_increment()
							.primary_key(),
					)
					.col(ColumnDef::new(GiftCode::Code).text().not_null().unique_key())
					.col(ColumnDef::new(GiftCode::Name).text().not_null())
					.col(ColumnDef::new(GiftCode::Rewards).json_binary().not_null())
					.col(ColumnDef::new(GiftCode::MaxRedemptions).integer())
					.col(ColumnDef::new(GiftCode::StartsAt).timestamp_with_time_zone())
					.col(ColumnDef::new(GiftCode::EndsAt).timestamp_with_time_zone())
					.col(
						ColumnDef::new(GiftCode::Enabled)
							.boolean()
							.not_null()
							.default(true),
					)
					.col(
						ColumnDef::new(GiftCode::CreatedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.to_owned(),
			)
			.await?;

		manager
			.create_table(
				Table::create()
					.table(GiftCodeRedemption::Table)
					.if_not_exists()
					.col(ColumnDef::new(GiftCodeRedemption::GiftCodeId).integer().not_null())
					.col(ColumnDef::new(GiftCodeRedemption::UserId).integer().not_null())
					.col(ColumnDef::new(GiftCodeRedemption::Granted).json_binary().not_null())
					.col(
						ColumnDef::new(GiftCodeRedemption::RedeemedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.primary_key(
						Index::create()
							.col(GiftCodeRedemption::GiftCodeId)
							.col(GiftCodeRedemption::UserId),
					)
					.foreign_key(
						ForeignKey::create()
							.from(GiftCodeRedemption::Table, GiftCodeRedemption::GiftCodeId)
							.to(GiftCode::Table, GiftCode::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.foreign_key(
						ForeignKey::create()
							.from(GiftCodeRedemption::Table, GiftCodeRedemption::UserId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.to_owned(),
			)
			.await?;

		manager
			.create_index(
				Index::create()
					.name("idx_gift_code_redemption_user")
					.table(GiftCodeRedemption::Table)
					.col(GiftCodeRedemption::UserId)
					.to_owned(),
			)
			.await
	}

	// Postgres cannot drop an enum value.
	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.drop_table(Table::drop().table(GiftCodeRedemption::Table).to_owned())
			.await?;
		manager
			.drop_table(Table::drop().table(GiftCode::Table).to_owned())
			.await
	}
}
