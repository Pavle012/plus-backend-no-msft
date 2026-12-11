use sea_orm_migration::{
	prelude::{extension::postgres::Type, *},
	sea_orm::{EnumIter, Iterable as _},
};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
struct ReportReason;

#[derive(DeriveIden, EnumIter)]
enum ReportReasonVariants {
	Harassment,
	HateSpeech,
	Spam,
	InappropriateProfile,
	Other,
}

#[derive(DeriveIden)]
enum User {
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
	ReporterId,
	TargetId,
	GroupId,
	LfgCardId,
	Reason,
	Note,
	CreatedAt,
}

#[derive(DeriveIden)]
enum ReportMessages {
	Table,
	Id,
	ReportId,
	MessageId,
	SenderId,
	SentAt,
	EditedAt,
	DeletedAt,
	Content,
	Edits,
}

const REPORTS_TARGET_INDEX: &str = "reports_target_id_idx";
const REPORTS_REPORTER_INDEX: &str = "reports_reporter_id_created_at_idx";
const REPORT_MESSAGES_UNIQUE: &str = "report_messages_report_id_message_id_key";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.create_type(
				Type::create()
					.as_enum(ReportReason)
					.values(ReportReasonVariants::iter())
					.to_owned(),
			)
			.await?;

		manager
			.create_table(
				Table::create()
					.table(Reports::Table)
					.if_not_exists()
					.col(
						ColumnDef::new(Reports::Id)
							.integer()
							.not_null()
							.auto_increment()
							.primary_key(),
					)
					.col(ColumnDef::new(Reports::ReporterId).integer().null())
					.col(ColumnDef::new(Reports::TargetId).integer().null())
					.col(ColumnDef::new(Reports::GroupId).integer().null())
					.col(ColumnDef::new(Reports::LfgCardId).uuid().null())
					.col(
						ColumnDef::new(Reports::Reason)
							.custom(ReportReason)
							.not_null(),
					)
					.col(ColumnDef::new(Reports::Note).text().not_null().default(""))
					.col(
						ColumnDef::new(Reports::CreatedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.foreign_key(
						ForeignKey::create()
							.from(Reports::Table, Reports::ReporterId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.foreign_key(
						ForeignKey::create()
							.from(Reports::Table, Reports::TargetId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.foreign_key(
						ForeignKey::create()
							.from(Reports::Table, Reports::GroupId)
							.to(Groups::Table, Groups::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.to_owned(),
			)
			.await?;

		for index in [
			Index::create()
				.name(REPORTS_TARGET_INDEX)
				.table(Reports::Table)
				.col(Reports::TargetId)
				.if_not_exists()
				.to_owned(),
			Index::create()
				.name(REPORTS_REPORTER_INDEX)
				.table(Reports::Table)
				.col(Reports::ReporterId)
				.col(Reports::CreatedAt)
				.if_not_exists()
				.to_owned(),
		] {
			manager.create_index(index).await?;
		}

		manager
			.create_table(
				Table::create()
					.table(ReportMessages::Table)
					.if_not_exists()
					.col(
						ColumnDef::new(ReportMessages::Id)
							.big_integer()
							.not_null()
							.auto_increment()
							.primary_key(),
					)
					.col(
						ColumnDef::new(ReportMessages::ReportId)
							.integer()
							.not_null(),
					)
					.col(
						ColumnDef::new(ReportMessages::MessageId)
							.big_integer()
							.not_null(),
					)
					.col(ColumnDef::new(ReportMessages::SenderId).integer().null())
					.col(
						ColumnDef::new(ReportMessages::SentAt)
							.timestamp_with_time_zone()
							.not_null(),
					)
					.col(
						ColumnDef::new(ReportMessages::EditedAt)
							.timestamp_with_time_zone()
							.null(),
					)
					.col(
						ColumnDef::new(ReportMessages::DeletedAt)
							.timestamp_with_time_zone()
							.null(),
					)
					.col(ColumnDef::new(ReportMessages::Content).text().not_null())
					.col(
						ColumnDef::new(ReportMessages::Edits)
							.json_binary()
							.not_null()
							.default(Expr::cust("'[]'::jsonb")),
					)
					.index(
						Index::create()
							.name(REPORT_MESSAGES_UNIQUE)
							.col(ReportMessages::ReportId)
							.col(ReportMessages::MessageId)
							.unique(),
					)
					.foreign_key(
						ForeignKey::create()
							.from(ReportMessages::Table, ReportMessages::ReportId)
							.to(Reports::Table, Reports::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.foreign_key(
						ForeignKey::create()
							.from(ReportMessages::Table, ReportMessages::SenderId)
							.to(User::Table, User::Id)
							.on_delete(ForeignKeyAction::SetNull),
					)
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.drop_table(
				Table::drop()
					.table(ReportMessages::Table)
					.if_exists()
					.to_owned(),
			)
			.await?;
		manager
			.drop_table(Table::drop().table(Reports::Table).if_exists().to_owned())
			.await?;
		manager
			.drop_type(Type::drop().name(ReportReason).if_exists().to_owned())
			.await
	}
}
