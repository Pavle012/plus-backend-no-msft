use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_feed")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub ticket_id: Uuid,
	pub entered_at: DateTimeWithTimeZone,
	pub overdue_hours: Option<i16>,
	pub overdue_since: Option<DateTimeWithTimeZone>,
	pub overdue_at: Option<DateTimeWithTimeZone>
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::support_tickets::Entity",
		from = "Column::TicketId",
		to = "super::support_tickets::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	SupportTickets
}

impl Related<super::support_tickets::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportTickets.def() }
}

impl ActiveModelBehavior for ActiveModel {}
