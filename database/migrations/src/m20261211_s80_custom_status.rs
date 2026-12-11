use sea_orm_migration::prelude::*;

use crate::enum_guard::refuse_if_used;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum User {
	Table,
	Id,
}

#[derive(DeriveIden)]
enum PlayerCustomStatus {
	Table,
	UserId,
	Text,
	ExpiresAt,
	UpdatedAt,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.get_connection()
			.execute_unprepared("ALTER TYPE player_status ADD VALUE IF NOT EXISTS 'away'")
			.await?;

		manager
			.create_table(
				Table::create()
					.table(PlayerCustomStatus::Table)
					.if_not_exists()
					.col(
						ColumnDef::new(PlayerCustomStatus::UserId)
							.integer()
							.not_null()
							.primary_key(),
					)
					.col(ColumnDef::new(PlayerCustomStatus::Text).text().not_null())
					.col(
						ColumnDef::new(PlayerCustomStatus::ExpiresAt)
							.timestamp_with_time_zone(),
					)
					.col(
						ColumnDef::new(PlayerCustomStatus::UpdatedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.foreign_key(
						ForeignKey::create()
							.from(PlayerCustomStatus::Table, PlayerCustomStatus::UserId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.to_owned(),
			)
			.await?;

		manager
			.create_index(
				Index::create()
					.name("player_custom_status_expires_at")
					.table(PlayerCustomStatus::Table)
					.col(PlayerCustomStatus::ExpiresAt)
					.if_not_exists()
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		refuse_if_used(manager, "player_status", &["away"]).await?;
		manager
			.drop_table(
				Table::drop()
					.table(PlayerCustomStatus::Table)
					.if_exists()
					.to_owned(),
			)
			.await
	}
}
