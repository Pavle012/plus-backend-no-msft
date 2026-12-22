use sea_orm::entity::prelude::*;

use super::sea_orm_active_enums::{
	SupportAuthorKind,
	SupportChannel,
	SupportDraftState,
	SupportMessageDelivery
};

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_messages")]
pub struct Model {
	#[sea_orm(primary_key)]
	pub id: i64,
	pub ticket_id: Uuid,
	pub author_kind: SupportAuthorKind,
	pub agent_run_id: Option<Uuid>,
	pub author_user_id: Option<i32>,
	pub channel: SupportChannel,
	#[sea_orm(column_type = "Text")]
	pub content: String,
	pub internal: bool,
	pub to_agent: bool,
	pub macro_id: Option<Uuid>,
	#[sea_orm(column_type = "Text", nullable, unique)]
	pub discord_message_id: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub idempotency_key: Option<String>,
	pub delivery: SupportMessageDelivery,
	#[sea_orm(column_type = "JsonBinary", nullable)]
	pub draft_actions: Option<Json>,
	pub draft_state: Option<SupportDraftState>,
	pub awaiting_choice: bool,
	pub choice_id: Option<Uuid>,
	pub created_at: DateTimeWithTimeZone,
	pub queued_at: Option<DateTimeWithTimeZone>,
	pub edited_at: Option<DateTimeWithTimeZone>,
	pub deleted_at: Option<DateTimeWithTimeZone>,
	pub article_id: Option<Uuid>,
	pub offers_fix: bool
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(has_many = "super::support_attachments::Entity")]
	SupportAttachments,
	#[sea_orm(has_many = "super::support_deliveries::Entity")]
	SupportDeliveries,
	#[sea_orm(
		belongs_to = "super::support_dm_choices::Entity",
		from = "Column::ChoiceId",
		to = "super::support_dm_choices::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	SupportDmChoices,
	#[sea_orm(has_many = "super::support_link_approvals::Entity")]
	SupportLinkApprovals,
	#[sea_orm(has_many = "super::support_reviews::Entity")]
	SupportReviews,
	#[sea_orm(
		belongs_to = "super::support_tickets::Entity",
		from = "Column::TicketId",
		to = "super::support_tickets::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	SupportTickets,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::AuthorUserId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	User
}

impl Related<super::support_attachments::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportAttachments.def() }
}

impl Related<super::support_deliveries::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportDeliveries.def() }
}

impl Related<super::support_dm_choices::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportDmChoices.def() }
}

impl Related<super::support_link_approvals::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportLinkApprovals.def() }
}

impl Related<super::support_reviews::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportReviews.def() }
}

impl Related<super::support_tickets::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportTickets.def() }
}

impl Related<super::user::Entity> for Entity {
	fn to() -> RelationDef { Relation::User.def() }
}

impl ActiveModelBehavior for ActiveModel {}
