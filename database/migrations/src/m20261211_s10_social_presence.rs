use sea_orm_migration::{
	prelude::{extension::postgres::Type, *},
	sea_orm::{EnumIter, Iterable as _},
};

use crate::enum_guard::refuse_if_used;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
struct FriendRequestsFrom;

#[derive(DeriveIden, EnumIter)]
enum FriendRequestsFromVariants {
	Everyone,
	FriendsOfFriends,
	Nobody,
}

#[derive(DeriveIden)]
enum User {
	Table,
	Id,
}

#[derive(DeriveIden)]
enum FriendSettings {
	Table,
	UserId,
	FriendId,
	NotifyOnline,
	BestFriend,
	UpdatedAt,
}

#[derive(DeriveIden)]
enum SocialSettings {
	Table,
	UserId,
	NotifyFriendsOnline,
	NotifyBestFriendsOnly,
	RecordEncounters,
	FriendRequestsFrom,
	UpdatedAt,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		let db = manager.get_connection();
		db.execute_unprepared("ALTER TYPE player_status ADD VALUE IF NOT EXISTS 'busy'")
			.await?;

		manager
			.create_type(
				Type::create()
					.as_enum(FriendRequestsFrom)
					.values(FriendRequestsFromVariants::iter())
					.to_owned(),
			)
			.await?;

		manager
			.create_table(
				Table::create()
					.table(FriendSettings::Table)
					.if_not_exists()
					.col(ColumnDef::new(FriendSettings::UserId).integer().not_null())
					.col(
						ColumnDef::new(FriendSettings::FriendId)
							.integer()
							.not_null(),
					)
					.col(
						ColumnDef::new(FriendSettings::NotifyOnline)
							.boolean()
							.not_null()
							.default(true),
					)
					.col(
						ColumnDef::new(FriendSettings::BestFriend)
							.boolean()
							.not_null()
							.default(false),
					)
					.col(
						ColumnDef::new(FriendSettings::UpdatedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.primary_key(
						Index::create()
							.col(FriendSettings::UserId)
							.col(FriendSettings::FriendId),
					)
					.foreign_key(
						ForeignKey::create()
							.from(FriendSettings::Table, FriendSettings::UserId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.foreign_key(
						ForeignKey::create()
							.from(FriendSettings::Table, FriendSettings::FriendId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.to_owned(),
			)
			.await?;

		db.execute_unprepared(
			"CREATE FUNCTION friend_settings_forget() RETURNS trigger AS $$ \
			 BEGIN \
			     DELETE FROM friend_settings \
			     WHERE (user_id = OLD.user_a_id AND friend_id = OLD.user_b_id) \
			        OR (user_id = OLD.user_b_id AND friend_id = OLD.user_a_id); \
			     RETURN OLD; \
			 END; \
			 $$ LANGUAGE plpgsql",
		)
		.await?;
		db.execute_unprepared(
			"CREATE TRIGGER friend_settings_forget \
			 AFTER DELETE ON relationships \
			 FOR EACH ROW EXECUTE FUNCTION friend_settings_forget()",
		)
		.await?;

		manager
			.create_table(
				Table::create()
					.table(SocialSettings::Table)
					.if_not_exists()
					.col(
						ColumnDef::new(SocialSettings::UserId)
							.integer()
							.not_null()
							.primary_key(),
					)
					.col(
						ColumnDef::new(SocialSettings::NotifyFriendsOnline)
							.boolean()
							.not_null()
							.default(true),
					)
					.col(
						ColumnDef::new(SocialSettings::NotifyBestFriendsOnly)
							.boolean()
							.not_null()
							.default(false),
					)
					.col(
						ColumnDef::new(SocialSettings::RecordEncounters)
							.boolean()
							.not_null()
							.default(true),
					)
					.col(
						ColumnDef::new(SocialSettings::FriendRequestsFrom)
							.custom(FriendRequestsFrom)
							.not_null()
							.default(Expr::cust("'everyone'::friend_requests_from")),
					)
					.col(
						ColumnDef::new(SocialSettings::UpdatedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.foreign_key(
						ForeignKey::create()
							.from(SocialSettings::Table, SocialSettings::UserId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		refuse_if_used(manager, "player_status", &["busy"]).await?;
		let db = manager.get_connection();
		manager
			.drop_table(
				Table::drop()
					.table(SocialSettings::Table)
					.if_exists()
					.to_owned(),
			)
			.await?;
		db.execute_unprepared(
			"DROP TRIGGER IF EXISTS friend_settings_forget ON relationships",
		)
		.await?;
		db.execute_unprepared("DROP FUNCTION IF EXISTS friend_settings_forget()")
			.await?;
		manager
			.drop_table(
				Table::drop()
					.table(FriendSettings::Table)
					.if_exists()
					.to_owned(),
			)
			.await?;
		manager
			.drop_type(Type::drop().name(FriendRequestsFrom).if_exists().to_owned())
			.await
	}
}
