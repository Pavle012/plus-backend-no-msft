use sea_orm::entity::prelude::*;

use super::sea_orm_active_enums::{SupportDeliveryKind, SupportDeliveryStatus};

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_deliveries")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	#[sea_orm(column_type = "Text", nullable)]
	pub discord_user_id: Option<String>,
	pub kind: SupportDeliveryKind,
	#[sea_orm(column_type = "JsonBinary")]
	pub payload: Json,
	pub message_id: Option<i64>,
	pub ticket_id: Option<Uuid>,
	pub status: SupportDeliveryStatus,
	pub attempts: i32,
	#[sea_orm(column_type = "Text", nullable)]
	pub last_error: Option<String>,
	pub next_attempt_at: DateTimeWithTimeZone,
	pub created_at: DateTimeWithTimeZone,
	pub acked_at: Option<DateTimeWithTimeZone>
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::support_messages::Entity",
		from = "Column::MessageId",
		to = "super::support_messages::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	SupportMessages,
	#[sea_orm(
		belongs_to = "super::support_tickets::Entity",
		from = "Column::TicketId",
		to = "super::support_tickets::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	SupportTickets
}

impl Related<super::support_messages::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportMessages.def() }
}

impl Related<super::support_tickets::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportTickets.def() }
}

impl ActiveModelBehavior for ActiveModel {}
