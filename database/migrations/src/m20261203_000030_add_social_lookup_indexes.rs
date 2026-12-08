use sea_orm_migration::prelude::*;

use crate::m20260731_000000_create_social_tables::{
	GameSessions, GroupMessages, RelationshipRequests, SessionInvites,
};

#[derive(DeriveMigrationName)]
pub struct Migration;

const RELATIONSHIP_REQUESTS_RECIPIENT: &str = "relationship_requests_recipient_id_status_idx";
const RELATIONSHIP_REQUESTS_SENDER: &str = "relationship_requests_sender_id_status_idx";
const SESSION_INVITES_RECIPIENT: &str = "session_invites_recipient_id_status_idx";
const GAME_SESSIONS_HOST: &str = "game_sessions_host_id_idx";
const GROUP_MESSAGES_LIVE: &str = "group_messages_group_id_id_live_idx";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		let indexes = [
			Index::create()
				.name(RELATIONSHIP_REQUESTS_RECIPIENT)
				.table(RelationshipRequests::Table)
				.col(RelationshipRequests::RecipientId)
				.col(RelationshipRequests::Status)
				.if_not_exists()
				.to_owned(),
			Index::create()
				.name(RELATIONSHIP_REQUESTS_SENDER)
				.table(RelationshipRequests::Table)
				.col(RelationshipRequests::SenderId)
				.col(RelationshipRequests::Status)
				.if_not_exists()
				.to_owned(),
			Index::create()
				.name(SESSION_INVITES_RECIPIENT)
				.table(SessionInvites::Table)
				.col(SessionInvites::RecipientId)
				.col(SessionInvites::Status)
				.if_not_exists()
				.to_owned(),
			Index::create()
				.name(GAME_SESSIONS_HOST)
				.table(GameSessions::Table)
				.col(GameSessions::HostId)
				.if_not_exists()
				.to_owned(),
			Index::create()
				.name(GROUP_MESSAGES_LIVE)
				.table(GroupMessages::Table)
				.col(GroupMessages::GroupId)
				.col(GroupMessages::Id)
				.and_where(Expr::col(GroupMessages::DeletedAt).is_null())
				.if_not_exists()
				.to_owned(),
		];

		for index in indexes {
			manager.create_index(index).await?;
		}

		Ok(())
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		for name in [
			GROUP_MESSAGES_LIVE,
			GAME_SESSIONS_HOST,
			SESSION_INVITES_RECIPIENT,
			RELATIONSHIP_REQUESTS_SENDER,
			RELATIONSHIP_REQUESTS_RECIPIENT,
		] {
			manager
				.drop_index(Index::drop().if_exists().name(name).to_owned())
				.await?;
		}

		Ok(())
	}
}
