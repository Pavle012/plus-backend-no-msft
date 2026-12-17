use sea_orm_migration::{
	prelude::{extension::postgres::Type, *},
	sea_orm::{EnumIter, Iterable as _},
};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
struct EncounterContext;

#[derive(DeriveIden, EnumIter)]
enum EncounterContextVariants {
	Nearby,
	Party,
	HostedWorld,
}

#[derive(DeriveIden)]
enum User {
	Table,
	Id,
}

#[derive(DeriveIden)]
enum PlayerEncounters {
	Table,
	UserId,
	OtherId,
	FirstAt,
	LastAt,
	Count,
	Context,
}

const RECENT_INDEX: &str = "player_encounters_user_id_last_at_idx";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.create_type(
				Type::create()
					.as_enum(EncounterContext)
					.values(EncounterContextVariants::iter())
					.to_owned(),
			)
			.await?;

		manager
			.create_table(
				Table::create()
					.table(PlayerEncounters::Table)
					.if_not_exists()
					.col(
						ColumnDef::new(PlayerEncounters::UserId)
							.integer()
							.not_null(),
					)
					.col(
						ColumnDef::new(PlayerEncounters::OtherId)
							.integer()
							.not_null(),
					)
					.col(
						ColumnDef::new(PlayerEncounters::FirstAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.col(
						ColumnDef::new(PlayerEncounters::LastAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.col(
						ColumnDef::new(PlayerEncounters::Count)
							.integer()
							.not_null()
							.default(1),
					)
					.col(
						ColumnDef::new(PlayerEncounters::Context)
							.custom(EncounterContext)
							.not_null(),
					)
					.primary_key(
						Index::create()
							.col(PlayerEncounters::UserId)
							.col(PlayerEncounters::OtherId),
					)
					.foreign_key(
						ForeignKey::create()
							.from(PlayerEncounters::Table, PlayerEncounters::UserId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.foreign_key(
						ForeignKey::create()
							.from(PlayerEncounters::Table, PlayerEncounters::OtherId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.to_owned(),
			)
			.await?;

		manager
			.create_index(
				Index::create()
					.name(RECENT_INDEX)
					.table(PlayerEncounters::Table)
					.col(PlayerEncounters::UserId)
					.col(PlayerEncounters::LastAt)
					.if_not_exists()
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.drop_table(
				Table::drop()
					.table(PlayerEncounters::Table)
					.if_exists()
					.to_owned(),
			)
			.await?;
		manager
			.drop_type(Type::drop().name(EncounterContext).if_exists().to_owned())
			.await
	}
}
