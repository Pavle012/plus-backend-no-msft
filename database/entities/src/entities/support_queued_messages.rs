use sea_orm::entity::prelude::*;

use super::sea_orm_active_enums::SupportChannel;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_queued_messages")]
pub struct Model {
	#[sea_orm(primary_key)]
	pub id: i64,
	pub contact_id: Uuid,
	pub ticket_id: Option<Uuid>,
	pub channel: SupportChannel,
	#[sea_orm(column_type = "Text", nullable, unique)]
	pub discord_message_id: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub idempotency_key: Option<String>,
	#[sea_orm(column_type = "Text")]
	pub content: String,
	#[sea_orm(column_type = "JsonBinary")]
	pub attachments: Json,
	pub created_at: DateTimeWithTimeZone,
	pub edited_at: Option<DateTimeWithTimeZone>,
	pub deleted_at: Option<DateTimeWithTimeZone>,
	#[sea_orm(column_type = "JsonBinary", nullable)]
	pub opening: Option<Json>,
	pub opens_ticket: bool
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::support_contacts::Entity",
		from = "Column::ContactId",
		to = "super::support_contacts::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	SupportContacts,
	#[sea_orm(
		belongs_to = "super::support_tickets::Entity",
		from = "Column::TicketId",
		to = "super::support_tickets::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	SupportTickets
}

impl Related<super::support_contacts::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportContacts.def() }
}

impl Related<super::support_tickets::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportTickets.def() }
}

impl ActiveModelBehavior for ActiveModel {}
