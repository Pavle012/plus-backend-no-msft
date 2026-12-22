use sea_orm::entity::prelude::*;

use super::sea_orm_active_enums::SupportReviewSource;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_reviews")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	pub ticket_id: Uuid,
	pub message_id: Option<i64>,
	pub source: SupportReviewSource,
	#[sea_orm(column_type = "Text", nullable)]
	pub flag_kind: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub note: Option<String>,
	pub created_by: Option<i32>,
	#[sea_orm(column_type = "Text", nullable)]
	pub verdict: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub fix_note: Option<String>,
	pub reviewed_by: Option<i32>,
	pub created_at: DateTimeWithTimeZone,
	pub reviewed_at: Option<DateTimeWithTimeZone>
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
		on_delete = "Cascade"
	)]
	SupportTickets,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::CreatedBy",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	User2,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::ReviewedBy",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	User1
}

impl Related<super::support_messages::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportMessages.def() }
}

impl Related<super::support_tickets::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportTickets.def() }
}

impl ActiveModelBehavior for ActiveModel {}
