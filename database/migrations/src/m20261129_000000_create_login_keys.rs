use sea_orm_migration::prelude::*;

use crate::m20250917_163702_create_users_table::User;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// A login key issued through the Discord bot, one per Discord account.
#[derive(DeriveIden)]
pub enum LoginKey {
        Table,
        Id,
        DiscordId,
        DiscordName,
        /// The Minecraft name as registered
        Username,
        /// Lowercased, unique, so two accounts cannot register the same name
        UsernameLower,
        /// SHA-256 hex of the key, the key itself is never stored
        KeyHash,
        /// Set by the first login with the key, null until then
        UserId,
        CreatedAt,
        LastLoginAt,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
        async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
                manager
                        .create_table(
                                Table::create()
                                        .table(LoginKey::Table)
                                        .if_not_exists()
                                        .col(
                                                ColumnDef::new(LoginKey::Id)
                                                        .integer()
                                                        .not_null()
                                                        .auto_increment()
                                                        .primary_key(),
                                        )
                                        .col(ColumnDef::new(LoginKey::DiscordId).text().not_null().unique_key())
                                        .col(ColumnDef::new(LoginKey::DiscordName).text())
                                        .col(ColumnDef::new(LoginKey::Username).text().not_null())
                                        .col(
                                                ColumnDef::new(LoginKey::UsernameLower)
                                                        .text()
                                                        .not_null()
                                                        .unique_key(),
                                        )
                                        .col(ColumnDef::new(LoginKey::KeyHash).text().not_null().unique_key())
                                        .col(ColumnDef::new(LoginKey::UserId).integer().unique_key())
                                        .col(
                                                ColumnDef::new(LoginKey::CreatedAt)
                                                        .timestamp_with_time_zone()
                                                        .not_null()
                                                        .default(Expr::current_timestamp()),
                                        )
                                        .col(ColumnDef::new(LoginKey::LastLoginAt).timestamp_with_time_zone())
                                        .foreign_key(
                                                ForeignKey::create()
                                                        .from(LoginKey::Table, LoginKey::UserId)
                                                        .to(User::Table, User::Id)
                                                        .on_delete(ForeignKeyAction::SetNull),
                                        )
                                        .to_owned(),
                        )
                        .await
        }

        async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
                manager
                        .drop_table(Table::drop().table(LoginKey::Table).to_owned())
                        .await
        }
}
