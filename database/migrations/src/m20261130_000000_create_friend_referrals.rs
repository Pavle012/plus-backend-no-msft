use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum User {
	Table,
	Id,
	CreatedAt,
	InviteCode,
	FirstLoginAt,
}

#[derive(DeriveIden)]
enum MonthlyActiveLogin {
	Table,
	PlayerId,
	FirstLoginAt,
}

#[derive(DeriveIden)]
enum FriendReferral {
	Table,
	ReferredId,
	ReferrerId,
	CreatedAt,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.alter_table(
				Table::alter()
					.table(User::Table)
					.add_column(ColumnDef::new(User::InviteCode).text().null().unique_key())
					.add_column(
						ColumnDef::new(User::FirstLoginAt)
							.timestamp_with_time_zone()
							.null(),
					)
					.to_owned(),
			)
			.await?;

		let first_login = Query::select()
			.expr(Expr::col(MonthlyActiveLogin::FirstLoginAt).min())
			.from(MonthlyActiveLogin::Table)
			.and_where(
				Expr::col((MonthlyActiveLogin::Table, MonthlyActiveLogin::PlayerId))
					.equals((User::Table, User::Id)),
			)
			.to_owned();
		let tracking_started = Query::select()
			.expr(Expr::col(MonthlyActiveLogin::FirstLoginAt).min())
			.from(MonthlyActiveLogin::Table)
			.to_owned();

		// Logins before tracking started were not recorded, so players older
		// than it count from when they were created.
		manager
			.exec_stmt(
				Query::update()
					.table(User::Table)
					.value(
						User::FirstLoginAt,
						Expr::case(
							Expr::col((User::Table, User::CreatedAt)).lt(
								SimpleExpr::SubQuery(
									None,
									Box::new(tracking_started.into_sub_query_statement()),
								),
							),
							Expr::col((User::Table, User::CreatedAt)),
						)
						.finally(SimpleExpr::SubQuery(
							None,
							Box::new(first_login.into_sub_query_statement()),
						)),
					)
					.to_owned(),
			)
			.await?;

		manager
			.create_table(
				Table::create()
					.table(FriendReferral::Table)
					.if_not_exists()
					.col(
						ColumnDef::new(FriendReferral::ReferredId)
							.integer()
							.not_null()
							.primary_key(),
					)
					.col(ColumnDef::new(FriendReferral::ReferrerId).integer().not_null())
					.col(
						ColumnDef::new(FriendReferral::CreatedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.foreign_key(
						ForeignKey::create()
							.from(FriendReferral::Table, FriendReferral::ReferredId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.foreign_key(
						ForeignKey::create()
							.from(FriendReferral::Table, FriendReferral::ReferrerId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.to_owned(),
			)
			.await?;

		manager
			.create_index(
				Index::create()
					.name("idx_friend_referral_referrer")
					.table(FriendReferral::Table)
					.col(FriendReferral::ReferrerId)
					.col(FriendReferral::CreatedAt)
					.if_not_exists()
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.drop_table(Table::drop().table(FriendReferral::Table).to_owned())
			.await?;
		manager
			.alter_table(
				Table::alter()
					.table(User::Table)
					.drop_column(User::InviteCode)
					.drop_column(User::FirstLoginAt)
					.to_owned(),
			)
			.await
	}
}
