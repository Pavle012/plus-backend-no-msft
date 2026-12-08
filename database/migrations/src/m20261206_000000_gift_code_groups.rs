use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum GiftCodeGroup {
	Table,
	Id,
	Name,
	Prefix,
	Rewards,
	MaxRedemptions,
	StartsAt,
	EndsAt,
	Enabled,
	CodeLength,
	RecipientKind,
	Recipient,
	Notes,
	OnePerPlayer,
	PendingCodes,
	CreatedBy,
	CreatedAt,
}

#[derive(DeriveIden)]
enum GiftCode {
	Table,
	Id,
	Name,
	Rewards,
	GroupId,
	Redemptions,
	FirstExportedAt,
	CreatedAt,
}

#[derive(DeriveIden)]
enum GiftCodeRedemption {
	Table,
	UserId,
	GroupId,
	RedeemedAt,
	Country,
	ClientVersion,
	InGame,
	IpHash,
	RevokedAt,
	RevokedBy,
	RevokePending,
}

#[derive(DeriveIden)]
enum GiftCodeAttempt {
	Table,
	Id,
	UserId,
	Input,
	GiftCodeId,
	GroupId,
	Outcome,
	IpHash,
	AttemptedAt,
}

#[derive(DeriveIden)]
enum GiftCodeExport {
	Table,
	Id,
	UserId,
	GroupId,
	Filters,
	Rows,
	ExportedAt,
	CompletedAt,
}

#[derive(DeriveIden)]
enum GiftCodeGroupClaim {
	Table,
	GroupId,
	UserId,
	ClaimedAt,
}

#[derive(DeriveIden)]
enum User {
	Table,
	Id,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.create_table(
				Table::create()
					.table(GiftCodeGroup::Table)
					.if_not_exists()
					.col(
						ColumnDef::new(GiftCodeGroup::Id)
							.integer()
							.not_null()
							.auto_increment()
							.primary_key(),
					)
					.col(ColumnDef::new(GiftCodeGroup::Name).text().not_null())
					.col(ColumnDef::new(GiftCodeGroup::Prefix).text())
					.col(
						ColumnDef::new(GiftCodeGroup::Rewards)
							.json_binary()
							.not_null(),
					)
					.col(ColumnDef::new(GiftCodeGroup::MaxRedemptions).integer())
					.col(ColumnDef::new(GiftCodeGroup::StartsAt).timestamp_with_time_zone())
					.col(ColumnDef::new(GiftCodeGroup::EndsAt).timestamp_with_time_zone())
					.col(
						ColumnDef::new(GiftCodeGroup::Enabled)
							.boolean()
							.not_null()
							.default(true),
					)
					.col(
						ColumnDef::new(GiftCodeGroup::CodeLength)
							.integer()
							.not_null(),
					)
					.col(
						ColumnDef::new(GiftCodeGroup::RecipientKind)
							.text()
							.not_null()
							.default("other"),
					)
					.col(ColumnDef::new(GiftCodeGroup::Recipient).text())
					.col(ColumnDef::new(GiftCodeGroup::Notes).text())
					.col(
						ColumnDef::new(GiftCodeGroup::OnePerPlayer)
							.boolean()
							.not_null()
							.default(true),
					)
					.col(
						ColumnDef::new(GiftCodeGroup::PendingCodes)
							.integer()
							.not_null()
							.default(0),
					)
					.col(ColumnDef::new(GiftCodeGroup::CreatedBy).integer())
					.col(
						ColumnDef::new(GiftCodeGroup::CreatedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.foreign_key(
						ForeignKey::create()
							.from(GiftCodeGroup::Table, GiftCodeGroup::CreatedBy)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.to_owned(),
			)
			.await?;

		manager
			.alter_table(
				Table::alter()
					.table(GiftCode::Table)
					.modify_column(ColumnDef::new(GiftCode::Name).text().null())
					.modify_column(ColumnDef::new(GiftCode::Rewards).json_binary().null())
					.add_column(ColumnDef::new(GiftCode::GroupId).integer())
					.add_column(
						ColumnDef::new(GiftCode::Redemptions)
							.integer()
							.not_null()
							.default(0),
					)
					.add_column(
						ColumnDef::new(GiftCode::FirstExportedAt).timestamp_with_time_zone(),
					)
					.add_foreign_key(
						TableForeignKey::new()
							.name("fk_gift_code_group")
							.from_tbl(GiftCode::Table)
							.from_col(GiftCode::GroupId)
							.to_tbl(GiftCodeGroup::Table)
							.to_col(GiftCodeGroup::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.to_owned(),
			)
			.await?;

		manager
			.get_connection()
			.execute_unprepared(
				"UPDATE gift_code SET redemptions = counted.total \
				 FROM (SELECT gift_code_id, COUNT(*)::integer AS total \
				 FROM gift_code_redemption GROUP BY gift_code_id) AS counted \
				 WHERE gift_code.id = counted.gift_code_id",
			)
			.await?;
		manager
			.get_connection()
			.execute_unprepared(
				"CREATE FUNCTION gift_code_count_redemptions() RETURNS trigger AS $$ \
				 BEGIN \
				     IF TG_OP = 'INSERT' THEN \
				         UPDATE gift_code SET redemptions = redemptions + 1 \
				         WHERE id = NEW.gift_code_id; \
				     ELSE \
				         UPDATE gift_code SET redemptions = GREATEST(redemptions - 1, 0) \
				         WHERE id = OLD.gift_code_id; \
				     END IF; \
				     RETURN NULL; \
				 END $$ LANGUAGE plpgsql",
			)
			.await?;
		manager
			.get_connection()
			.execute_unprepared(
				"CREATE TRIGGER gift_code_count_redemptions \
				 AFTER INSERT OR DELETE ON gift_code_redemption \
				 FOR EACH ROW EXECUTE FUNCTION gift_code_count_redemptions()",
			)
			.await?;

		manager
			.alter_table(
				Table::alter()
					.table(GiftCodeRedemption::Table)
					.add_column(ColumnDef::new(GiftCodeRedemption::GroupId).integer())
					.add_column(ColumnDef::new(GiftCodeRedemption::Country).text())
					.add_column(ColumnDef::new(GiftCodeRedemption::ClientVersion).text())
					.add_column(ColumnDef::new(GiftCodeRedemption::InGame).boolean())
					.add_column(ColumnDef::new(GiftCodeRedemption::IpHash).text())
					.add_column(
						ColumnDef::new(GiftCodeRedemption::RevokedAt).timestamp_with_time_zone(),
					)
					.add_column(ColumnDef::new(GiftCodeRedemption::RevokedBy).integer())
					.add_column(
						ColumnDef::new(GiftCodeRedemption::RevokePending)
							.boolean()
							.not_null()
							.default(false),
					)
					.add_foreign_key(
						TableForeignKey::new()
							.name("fk_gift_code_redemption_revoked_by")
							.from_tbl(GiftCodeRedemption::Table)
							.from_col(GiftCodeRedemption::RevokedBy)
							.to_tbl(User::Table)
							.to_col(User::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.add_foreign_key(
						TableForeignKey::new()
							.name("fk_gift_code_redemption_group")
							.from_tbl(GiftCodeRedemption::Table)
							.from_col(GiftCodeRedemption::GroupId)
							.to_tbl(GiftCodeGroup::Table)
							.to_col(GiftCodeGroup::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.to_owned(),
			)
			.await?;

		manager
			.create_table(
				Table::create()
					.table(GiftCodeAttempt::Table)
					.if_not_exists()
					.col(
						ColumnDef::new(GiftCodeAttempt::Id)
							.big_integer()
							.not_null()
							.auto_increment()
							.primary_key(),
					)
					.col(ColumnDef::new(GiftCodeAttempt::UserId).integer().not_null())
					.col(ColumnDef::new(GiftCodeAttempt::Input).text().not_null())
					.col(ColumnDef::new(GiftCodeAttempt::GiftCodeId).integer())
					.col(ColumnDef::new(GiftCodeAttempt::GroupId).integer())
					.col(ColumnDef::new(GiftCodeAttempt::Outcome).text().not_null())
					.col(ColumnDef::new(GiftCodeAttempt::IpHash).text())
					.col(
						ColumnDef::new(GiftCodeAttempt::AttemptedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.foreign_key(
						ForeignKey::create()
							.from(GiftCodeAttempt::Table, GiftCodeAttempt::UserId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.foreign_key(
						ForeignKey::create()
							.from(GiftCodeAttempt::Table, GiftCodeAttempt::GiftCodeId)
							.to(GiftCode::Table, GiftCode::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.foreign_key(
						ForeignKey::create()
							.from(GiftCodeAttempt::Table, GiftCodeAttempt::GroupId)
							.to(GiftCodeGroup::Table, GiftCodeGroup::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.to_owned(),
			)
			.await?;

		manager
			.create_table(
				Table::create()
					.table(GiftCodeExport::Table)
					.if_not_exists()
					.col(
						ColumnDef::new(GiftCodeExport::Id)
							.integer()
							.not_null()
							.auto_increment()
							.primary_key(),
					)
					.col(ColumnDef::new(GiftCodeExport::UserId).integer())
					.col(ColumnDef::new(GiftCodeExport::GroupId).integer())
					.col(
						ColumnDef::new(GiftCodeExport::Filters)
							.json_binary()
							.not_null(),
					)
					.col(
						ColumnDef::new(GiftCodeExport::Rows)
							.big_integer()
							.not_null(),
					)
					.col(
						ColumnDef::new(GiftCodeExport::ExportedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.col(ColumnDef::new(GiftCodeExport::CompletedAt).timestamp_with_time_zone())
					.foreign_key(
						ForeignKey::create()
							.from(GiftCodeExport::Table, GiftCodeExport::UserId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.foreign_key(
						ForeignKey::create()
							.from(GiftCodeExport::Table, GiftCodeExport::GroupId)
							.to(GiftCodeGroup::Table, GiftCodeGroup::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.to_owned(),
			)
			.await?;

		manager
			.create_table(
				Table::create()
					.table(GiftCodeGroupClaim::Table)
					.if_not_exists()
					.col(
						ColumnDef::new(GiftCodeGroupClaim::GroupId)
							.integer()
							.not_null(),
					)
					.col(
						ColumnDef::new(GiftCodeGroupClaim::UserId)
							.integer()
							.not_null(),
					)
					.col(
						ColumnDef::new(GiftCodeGroupClaim::ClaimedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.primary_key(
						Index::create()
							.col(GiftCodeGroupClaim::GroupId)
							.col(GiftCodeGroupClaim::UserId),
					)
					.foreign_key(
						ForeignKey::create()
							.from(GiftCodeGroupClaim::Table, GiftCodeGroupClaim::GroupId)
							.to(GiftCodeGroup::Table, GiftCodeGroup::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.foreign_key(
						ForeignKey::create()
							.from(GiftCodeGroupClaim::Table, GiftCodeGroupClaim::UserId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.to_owned(),
			)
			.await?;

		manager
			.get_connection()
			.execute_unprepared(
				"CREATE INDEX idx_gift_code_attempt_unknown_ip ON gift_code_attempt \
				 (ip_hash, attempted_at) WHERE outcome = 'unknown_code'",
			)
			.await?;
		manager
			.get_connection()
			.execute_unprepared(
				"CREATE INDEX idx_gift_code_redemption_revoke_pending ON gift_code_redemption \
				 (revoked_at) WHERE revoke_pending",
			)
			.await?;

		for index in [
			Index::create()
				.name("idx_gift_code_group")
				.table(GiftCode::Table)
				.col(GiftCode::GroupId)
				.to_owned(),
			Index::create()
				.name("idx_gift_code_created_at")
				.table(GiftCode::Table)
				.col(GiftCode::CreatedAt)
				.to_owned(),
			Index::create()
				.name("idx_gift_code_redemption_group_user")
				.table(GiftCodeRedemption::Table)
				.col(GiftCodeRedemption::GroupId)
				.col(GiftCodeRedemption::UserId)
				.to_owned(),
			Index::create()
				.name("idx_gift_code_redemption_redeemed_at")
				.table(GiftCodeRedemption::Table)
				.col(GiftCodeRedemption::RedeemedAt)
				.to_owned(),
			Index::create()
				.name("idx_gift_code_redemption_ip_hash")
				.table(GiftCodeRedemption::Table)
				.col(GiftCodeRedemption::IpHash)
				.to_owned(),
			Index::create()
				.name("idx_gift_code_attempt_attempted_at")
				.table(GiftCodeAttempt::Table)
				.col(GiftCodeAttempt::AttemptedAt)
				.to_owned(),
			Index::create()
				.name("idx_gift_code_attempt_group")
				.table(GiftCodeAttempt::Table)
				.col(GiftCodeAttempt::GroupId)
				.col(GiftCodeAttempt::AttemptedAt)
				.to_owned(),
			Index::create()
				.name("idx_gift_code_attempt_user")
				.table(GiftCodeAttempt::Table)
				.col(GiftCodeAttempt::UserId)
				.col(GiftCodeAttempt::AttemptedAt)
				.to_owned(),
			Index::create()
				.name("idx_gift_code_attempt_code")
				.table(GiftCodeAttempt::Table)
				.col(GiftCodeAttempt::GiftCodeId)
				.to_owned(),
			Index::create()
				.name("idx_gift_code_export_group")
				.table(GiftCodeExport::Table)
				.col(GiftCodeExport::GroupId)
				.to_owned(),
		] {
			manager.create_index(index).await?;
		}

		Ok(())
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.get_connection()
			.execute_unprepared(
				"DROP TRIGGER IF EXISTS gift_code_count_redemptions ON gift_code_redemption",
			)
			.await?;
		manager
			.get_connection()
			.execute_unprepared("DROP FUNCTION IF EXISTS gift_code_count_redemptions()")
			.await?;
		manager
			.drop_table(Table::drop().table(GiftCodeGroupClaim::Table).to_owned())
			.await?;
		manager
			.drop_table(Table::drop().table(GiftCodeExport::Table).to_owned())
			.await?;
		manager
			.drop_table(Table::drop().table(GiftCodeAttempt::Table).to_owned())
			.await?;
		for name in [
			"idx_gift_code_redemption_group_user",
			"idx_gift_code_redemption_redeemed_at",
			"idx_gift_code_redemption_ip_hash",
		] {
			manager
				.drop_index(
					Index::drop()
						.name(name)
						.table(GiftCodeRedemption::Table)
						.to_owned(),
				)
				.await?;
		}
		manager
			.alter_table(
				Table::alter()
					.table(GiftCodeRedemption::Table)
					.drop_foreign_key(Alias::new("fk_gift_code_redemption_group"))
					.drop_column(GiftCodeRedemption::GroupId)
					.drop_column(GiftCodeRedemption::Country)
					.drop_column(GiftCodeRedemption::ClientVersion)
					.drop_column(GiftCodeRedemption::InGame)
					.drop_foreign_key(Alias::new("fk_gift_code_redemption_revoked_by"))
					.drop_column(GiftCodeRedemption::IpHash)
					.drop_column(GiftCodeRedemption::RevokedAt)
					.drop_column(GiftCodeRedemption::RevokedBy)
					.drop_column(GiftCodeRedemption::RevokePending)
					.to_owned(),
			)
			.await?;
		manager
			.drop_index(
				Index::drop()
					.name("idx_gift_code_created_at")
					.table(GiftCode::Table)
					.to_owned(),
			)
			.await?;
		manager
			.get_connection()
			.execute_unprepared(
				"UPDATE gift_code SET name = g.name, rewards = g.rewards, \
				 max_redemptions = g.max_redemptions, starts_at = g.starts_at, \
				 ends_at = g.ends_at, enabled = gift_code.enabled AND g.enabled \
				 FROM gift_code_group AS g WHERE gift_code.group_id = g.id",
			)
			.await?;
		manager
			.alter_table(
				Table::alter()
					.table(GiftCode::Table)
					.drop_foreign_key(Alias::new("fk_gift_code_group"))
					.drop_column(GiftCode::GroupId)
					.drop_column(GiftCode::Redemptions)
					.drop_column(GiftCode::FirstExportedAt)
					.modify_column(ColumnDef::new(GiftCode::Name).text().not_null())
					.modify_column(ColumnDef::new(GiftCode::Rewards).json_binary().not_null())
					.to_owned(),
			)
			.await?;
		manager
			.drop_table(Table::drop().table(GiftCodeGroup::Table).to_owned())
			.await
	}
}
