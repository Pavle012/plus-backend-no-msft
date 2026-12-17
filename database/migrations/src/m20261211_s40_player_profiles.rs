use sea_orm_migration::{
	prelude::{extension::postgres::Type, *},
	sea_orm::{EnumIter, Iterable as _},
};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
struct ProfileVisibility;

#[derive(DeriveIden, EnumIter)]
enum ProfileVisibilityVariants {
	Everyone,
	Friends,
	Nobody,
}

#[derive(DeriveIden)]
enum User {
	Table,
	Id,
}

#[derive(DeriveIden)]
enum PlayerProfiles {
	Table,
	UserId,
	Pronouns,
	ShowDiscord,
	Visibility,
	FriendListVisibility,
	ShowInMutualFriends,
	ShowRecentActivity,
	UpdatedAt,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.create_type(
				Type::create()
					.as_enum(ProfileVisibility)
					.values(ProfileVisibilityVariants::iter())
					.to_owned(),
			)
			.await?;

		manager
			.create_table(
				Table::create()
					.table(PlayerProfiles::Table)
					.if_not_exists()
					.col(
						ColumnDef::new(PlayerProfiles::UserId)
							.integer()
							.not_null()
							.primary_key(),
					)
					.col(
						ColumnDef::new(PlayerProfiles::Pronouns)
							.array(ColumnType::Text)
							.not_null()
							.default(Expr::cust("'{}'::text[]")),
					)
					.col(
						ColumnDef::new(PlayerProfiles::ShowDiscord)
							.boolean()
							.not_null()
							.default(false),
					)
					.col(
						ColumnDef::new(PlayerProfiles::Visibility)
							.custom(ProfileVisibility)
							.not_null()
							.default(Expr::cust("'everyone'::profile_visibility")),
					)
					.col(
						ColumnDef::new(PlayerProfiles::FriendListVisibility)
							.custom(ProfileVisibility)
							.not_null()
							.default(Expr::cust("'friends'::profile_visibility")),
					)
					.col(
						ColumnDef::new(PlayerProfiles::ShowInMutualFriends)
							.boolean()
							.not_null()
							.default(true),
					)
					.col(
						ColumnDef::new(PlayerProfiles::ShowRecentActivity)
							.boolean()
							.not_null()
							.default(true),
					)
					.col(
						ColumnDef::new(PlayerProfiles::UpdatedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.foreign_key(
						ForeignKey::create()
							.from(PlayerProfiles::Table, PlayerProfiles::UserId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.drop_table(
				Table::drop()
					.table(PlayerProfiles::Table)
					.if_exists()
					.to_owned(),
			)
			.await?;
		manager
			.drop_type(Type::drop().name(ProfileVisibility).if_exists().to_owned())
			.await
	}
}
