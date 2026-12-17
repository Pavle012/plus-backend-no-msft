use sea_orm_migration::{
	prelude::{extension::postgres::Type, *},
	sea_orm::{EnumIter, Iterable as _},
};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
struct StaffAccessScope;

#[derive(DeriveIden, EnumIter)]
enum StaffAccessScopeVariants {
	Impersonation,
	MessageHistory,
	Report,
}

#[derive(DeriveIden)]
enum User {
	Table,
	Id,
}

#[derive(DeriveIden)]
enum ApiToken {
	Table,
	Id,
}

#[derive(DeriveIden)]
enum Groups {
	Table,
	Id,
}

#[derive(DeriveIden)]
enum Reports {
	Table,
	Id,
}

#[derive(DeriveIden)]
enum StaffAccessLog {
	Table,
	Id,
	StaffId,
	ApiTokenId,
	TargetId,
	Scope,
	Reason,
	GroupId,
	MessageId,
	ReportId,
	CreatedAt,
}

const STAFF_INDEX: &str = "staff_access_log_staff_id_idx";
const TARGET_INDEX: &str = "staff_access_log_target_id_idx";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.create_type(
				Type::create()
					.as_enum(StaffAccessScope)
					.values(StaffAccessScopeVariants::iter())
					.to_owned(),
			)
			.await?;

		manager
			.create_table(
				Table::create()
					.table(StaffAccessLog::Table)
					.if_not_exists()
					.col(
						ColumnDef::new(StaffAccessLog::Id)
							.integer()
							.not_null()
							.auto_increment()
							.primary_key(),
					)
					.col(ColumnDef::new(StaffAccessLog::StaffId).integer().null())
					.col(ColumnDef::new(StaffAccessLog::ApiTokenId).integer().null())
					.col(ColumnDef::new(StaffAccessLog::TargetId).integer().null())
					.col(
						ColumnDef::new(StaffAccessLog::Scope)
							.custom(StaffAccessScope)
							.not_null(),
					)
					.col(ColumnDef::new(StaffAccessLog::Reason).text().null())
					.col(ColumnDef::new(StaffAccessLog::GroupId).integer().null())
					.col(
						ColumnDef::new(StaffAccessLog::MessageId)
							.big_integer()
							.null(),
					)
					.col(ColumnDef::new(StaffAccessLog::ReportId).integer().null())
					.col(
						ColumnDef::new(StaffAccessLog::CreatedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.foreign_key(
						ForeignKey::create()
							.from(StaffAccessLog::Table, StaffAccessLog::StaffId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.foreign_key(
						ForeignKey::create()
							.from(StaffAccessLog::Table, StaffAccessLog::ApiTokenId)
							.to(ApiToken::Table, ApiToken::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.foreign_key(
						ForeignKey::create()
							.from(StaffAccessLog::Table, StaffAccessLog::TargetId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.foreign_key(
						ForeignKey::create()
							.from(StaffAccessLog::Table, StaffAccessLog::GroupId)
							.to(Groups::Table, Groups::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.foreign_key(
						ForeignKey::create()
							.from(StaffAccessLog::Table, StaffAccessLog::ReportId)
							.to(Reports::Table, Reports::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.to_owned(),
			)
			.await?;

		for index in [
			Index::create()
				.name(STAFF_INDEX)
				.table(StaffAccessLog::Table)
				.col(StaffAccessLog::StaffId)
				.if_not_exists()
				.to_owned(),
			Index::create()
				.name(TARGET_INDEX)
				.table(StaffAccessLog::Table)
				.col(StaffAccessLog::TargetId)
				.if_not_exists()
				.to_owned(),
		] {
			manager.create_index(index).await?;
		}
		Ok(())
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.drop_table(
				Table::drop()
					.table(StaffAccessLog::Table)
					.if_exists()
					.to_owned(),
			)
			.await?;
		manager
			.drop_type(Type::drop().name(StaffAccessScope).if_exists().to_owned())
			.await
	}
}
