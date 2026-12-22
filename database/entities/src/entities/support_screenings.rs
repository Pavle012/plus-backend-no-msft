use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_screenings")]
pub struct Model {
	#[sea_orm(primary_key)]
	pub id: i64,
	#[sea_orm(column_type = "Text")]
	pub source: String,
	#[sea_orm(column_type = "Text")]
	pub item_id: String,
	pub contact_id: Uuid,
	pub ticket_id: Option<Uuid>,
	#[sea_orm(column_type = "Text")]
	pub text_hash: String,
	#[sea_orm(column_type = "Text")]
	pub state: String,
	pub layer: Option<i16>,
	#[sea_orm(column_type = "Text", nullable)]
	pub reason: Option<String>,
	pub event_id: Option<i64>,
	pub flagged_at: Option<DateTimeWithTimeZone>,
	pub cleared_at: Option<DateTimeWithTimeZone>,
	pub cleared_by: Option<i32>,
	pub attempts: i32,
	pub screened_at: Option<DateTimeWithTimeZone>,
	pub created_at: DateTimeWithTimeZone,
	pub updated_at: DateTimeWithTimeZone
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
		on_delete = "SetNull"
	)]
	SupportTickets,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::ClearedBy",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	User
}

impl Related<super::support_contacts::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportContacts.def() }
}

impl Related<super::support_tickets::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportTickets.def() }
}

impl ActiveModelBehavior for ActiveModel {}
