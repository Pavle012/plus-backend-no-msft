use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum OwnershipGrant {
	Table,
	GrantedAt,
}

#[derive(DeriveIden)]
enum Transaction {
	Table,
	RefundedAt,
	ChargedBackAt,
}

#[derive(DeriveIden)]
enum User {
	Table,
	FirstLoginAt,
}

#[derive(DeriveIden)]
enum SessionInvites {
	Table,
	RespondedAt,
}

#[derive(DeriveIden)]
enum CosmeticOwnershipEvent {
	Table,
	PlayerId,
	OccurredAt,
}

#[derive(DeriveIden)]
enum EventClaim {
	Table,
	UserId,
}

const INDEX_NAMES: [&str; 7] = [
	"ownership_grant_granted_at_idx",
	"transaction_refunded_at_idx",
	"transaction_charged_back_at_idx",
	"user_first_login_at_idx",
	"session_invites_responded_at_idx",
	"cosmetic_ownership_event_player_occurred_idx",
	"event_claim_user_id_idx",
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		let mut indexes = [
			Index::create()
				.name(INDEX_NAMES[0])
				.table(OwnershipGrant::Table)
				.col(OwnershipGrant::GrantedAt)
				.to_owned(),
			Index::create()
				.name(INDEX_NAMES[1])
				.table(Transaction::Table)
				.col(Transaction::RefundedAt)
				.and_where(Expr::col(Transaction::RefundedAt).is_not_null())
				.to_owned(),
			Index::create()
				.name(INDEX_NAMES[2])
				.table(Transaction::Table)
				.col(Transaction::ChargedBackAt)
				.and_where(Expr::col(Transaction::ChargedBackAt).is_not_null())
				.to_owned(),
			Index::create()
				.name(INDEX_NAMES[3])
				.table(User::Table)
				.col(User::FirstLoginAt)
				.and_where(Expr::col(User::FirstLoginAt).is_not_null())
				.to_owned(),
			Index::create()
				.name(INDEX_NAMES[4])
				.table(SessionInvites::Table)
				.col(SessionInvites::RespondedAt)
				.and_where(Expr::col(SessionInvites::RespondedAt).is_not_null())
				.to_owned(),
			Index::create()
				.name(INDEX_NAMES[5])
				.table(CosmeticOwnershipEvent::Table)
				.col(CosmeticOwnershipEvent::PlayerId)
				.col(CosmeticOwnershipEvent::OccurredAt)
				.to_owned(),
			Index::create()
				.name(INDEX_NAMES[6])
				.table(EventClaim::Table)
				.col(EventClaim::UserId)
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
