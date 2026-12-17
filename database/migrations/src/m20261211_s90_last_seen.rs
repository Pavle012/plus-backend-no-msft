use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum User {
	Table,
	Id,
}

#[derive(DeriveIden)]
enum PlayerLastSeen {
	Table,
	UserId,
	LastSeenAt,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.create_table(
				Table::create()
					.table(PlayerLastSeen::Table)
					.if_not_exists()
					.col(
						ColumnDef::new(PlayerLastSeen::UserId)
							.integer()
							.not_null()
							.primary_key(),
					)
					.col(
						ColumnDef::new(PlayerLastSeen::LastSeenAt)
							.timestamp_with_time_zone()
							.not_null(),
					)
					.foreign_key(
						ForeignKey::create()
							.from(PlayerLastSeen::Table, PlayerLastSeen::UserId)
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
					.table(PlayerLastSeen::Table)
					.if_exists()
					.to_owned(),
			)
			.await
	}
}
