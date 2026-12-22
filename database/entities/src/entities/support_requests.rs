use sea_orm::entity::prelude::*;

use super::sea_orm_active_enums::{SupportRequestKind, SupportRequestStatus};

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_requests")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	pub ticket_id: Uuid,
	pub kind: SupportRequestKind,
	pub requested_by: Option<i32>,
	pub agent_run_id: Option<Uuid>,
	pub status: SupportRequestStatus,
	pub attachment_id: Option<Uuid>,
	#[sea_orm(column_type = "Text", nullable)]
	pub spark_url: Option<String>,
	pub created_at: DateTimeWithTimeZone,
	pub fulfilled_at: Option<DateTimeWithTimeZone>,
	pub message_id: Option<i64>
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::support_attachments::Entity",
		from = "Column::AttachmentId",
		to = "super::support_attachments::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	SupportAttachments,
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
		from = "Column::RequestedBy",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	User
}

impl Related<super::support_attachments::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportAttachments.def() }
}

impl Related<super::support_tickets::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportTickets.def() }
}

impl Related<super::user::Entity> for Entity {
	fn to() -> RelationDef { Relation::User.def() }
}

impl ActiveModelBehavior for ActiveModel {}
