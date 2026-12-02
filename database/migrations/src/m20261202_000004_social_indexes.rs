use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum Relationships {
	Table,
	UserBId,
}

#[derive(DeriveIden)]
enum Blocks {
	Table,
	BlockedId,
}

#[derive(DeriveIden)]
enum GroupMembers {
	Table,
	UserId,
}

#[derive(DeriveIden)]
enum RelationshipRequests {
	Table,
	SenderId,
	RecipientId,
}

const INDEX_NAMES: [&str; 5] = [
	"relationships_user_b_id_idx",
	"blocks_blocked_id_idx",
	"group_members_user_id_idx",
	"relationship_requests_sender_id_idx",
	"relationship_requests_recipient_id_idx",
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		let mut indexes = [
			Index::create()
				.name(INDEX_NAMES[0])
				.table(Relationships::Table)
				.col(Relationships::UserBId)
				.to_owned(),
			Index::create()
				.name(INDEX_NAMES[1])
				.table(Blocks::Table)
				.col(Blocks::BlockedId)
				.to_owned(),
			Index::create()
				.name(INDEX_NAMES[2])
				.table(GroupMembers::Table)
				.col(GroupMembers::UserId)
				.to_owned(),
			Index::create()
				.name(INDEX_NAMES[3])
				.table(RelationshipRequests::Table)
				.col(RelationshipRequests::SenderId)
				.to_owned(),
			Index::create()
				.name(INDEX_NAMES[4])
				.table(RelationshipRequests::Table)
				.col(RelationshipRequests::RecipientId)
				.to_owned(),
		];

		for index in &mut indexes {
			manager
				.create_index(index.if_not_exists().to_owned())
				.await?;
		}

		Ok(())
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		for name in INDEX_NAMES {
			manager
				.drop_index(Index::drop().if_exists().name(name).to_owned())
				.await?;
		}

		Ok(())
	}
}
