use sea_orm::entity::prelude::*;

use super::sea_orm_active_enums::SupportChoiceOutcome;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_dm_choices")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	pub ticket_id: Uuid,
	pub contact_id: Uuid,
	#[sea_orm(column_type = "Text", nullable)]
	pub prompt_discord_message_id: Option<String>,
	pub created_at: DateTimeWithTimeZone,
	pub outcome: Option<SupportChoiceOutcome>,
	pub result_ticket_id: Option<Uuid>,
	#[sea_orm(column_type = "Text", nullable)]
	pub refusal: Option<String>,
	pub decided_at: Option<DateTimeWithTimeZone>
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
	#[sea_orm(has_many = "super::support_messages::Entity")]
	SupportMessages,
	#[sea_orm(
		belongs_to = "super::support_tickets::Entity",
		from = "Column::ResultTicketId",
		to = "super::support_tickets::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	SupportTickets2,
	#[sea_orm(
		belongs_to = "super::support_tickets::Entity",
		from = "Column::TicketId",
		to = "super::support_tickets::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	SupportTickets1
}

impl Related<super::support_contacts::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportContacts.def() }
}

impl Related<super::support_messages::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportMessages.def() }
}

impl ActiveModelBehavior for ActiveModel {}
