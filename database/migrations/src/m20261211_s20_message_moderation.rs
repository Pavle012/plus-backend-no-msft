use sea_orm_migration::{
	prelude::{extension::postgres::Type, *},
	sea_orm::{EnumIter, Iterable as _},
};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
struct MessageDeletedBy;

#[derive(DeriveIden, EnumIter)]
enum MessageDeletedByVariants {
	Sender,
	Owner,
	PartyLeader,
	Staff,
}

#[derive(DeriveIden)]
enum GroupMessages {
	Table,
	Id,
	DeletedAt,
	DeletedBy,
}

#[derive(DeriveIden)]
enum GroupMessageEdits {
	Table,
	Id,
	MessageId,
	Content,
	ReplacedAt,
}

const DELETED_INDEX: &str = "group_messages_deleted_at_idx";
const EDITS_INDEX: &str = "group_message_edits_message_id_idx";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.create_type(
				Type::create()
					.as_enum(MessageDeletedBy)
					.values(MessageDeletedByVariants::iter())
					.to_owned(),
			)
			.await?;

		manager
			.alter_table(
				Table::alter()
					.table(GroupMessages::Table)
					.add_column_if_not_exists(
						ColumnDef::new(GroupMessages::DeletedBy)
							.custom(MessageDeletedBy)
							.null(),
					)
					.to_owned(),
			)
			.await?;

		manager
			.create_index(
				Index::create()
					.name(DELETED_INDEX)
					.table(GroupMessages::Table)
					.col(GroupMessages::DeletedAt)
					.and_where(Expr::col(GroupMessages::DeletedAt).is_not_null())
					.if_not_exists()
					.to_owned(),
			)
			.await?;

		manager
			.create_table(
				Table::create()
					.table(GroupMessageEdits::Table)
					.if_not_exists()
					.col(
						ColumnDef::new(GroupMessageEdits::Id)
							.big_integer()
							.not_null()
							.auto_increment()
							.primary_key(),
					)
					.col(
						ColumnDef::new(GroupMessageEdits::MessageId)
							.big_integer()
							.not_null(),
					)
					.col(ColumnDef::new(GroupMessageEdits::Content).text().not_null())
					.col(
						ColumnDef::new(GroupMessageEdits::ReplacedAt)
							.timestamp_with_time_zone()
							.not_null()
							.default(Expr::current_timestamp()),
					)
					.foreign_key(
						ForeignKey::create()
							.from(GroupMessageEdits::Table, GroupMessageEdits::MessageId)
							.to(GroupMessages::Table, GroupMessages::Id)
							.on_delete(ForeignKeyAction::Cascade),
					)
					.to_owned(),
			)
			.await?;

		manager
			.create_index(
				Index::create()
					.name(EDITS_INDEX)
					.table(GroupMessageEdits::Table)
					.col(GroupMessageEdits::MessageId)
					.if_not_exists()
					.to_owned(),
			)
			.await
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.drop_table(
				Table::drop()
					.table(GroupMessageEdits::Table)
					.if_exists()
					.to_owned(),
			)
			.await?;
		manager
			.drop_index(Index::drop().if_exists().name(DELETED_INDEX).to_owned())
			.await?;
		manager
			.alter_table(
				Table::alter()
					.table(GroupMessages::Table)
					.drop_column(GroupMessages::DeletedBy)
					.to_owned(),
			)
			.await?;
		manager
			.drop_type(Type::drop().name(MessageDeletedBy).if_exists().to_owned())
			.await
	}
}
