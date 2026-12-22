use sea_orm::entity::prelude::*;

use super::sea_orm_active_enums::{SupportChannel, SupportTestBuildOutcome};

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_test_build_outcomes")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub test_build_id: Uuid,
	#[sea_orm(primary_key, auto_increment = false)]
	pub contact_id: Uuid,
	pub ticket_id: Uuid,
	pub outcome: SupportTestBuildOutcome,
	pub channel: SupportChannel,
	pub created_at: DateTimeWithTimeZone,
	pub updated_at: DateTimeWithTimeZone,
	pub previous_outcome: Option<SupportTestBuildOutcome>,
	pub follow_up_ticket_id: Option<Uuid>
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
		belongs_to = "super::support_test_builds::Entity",
		from = "Column::TestBuildId",
		to = "super::support_test_builds::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	SupportTestBuilds,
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

impl Related<super::support_test_builds::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportTestBuilds.def() }
}

impl Related<super::support_tickets::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportTickets.def() }
}

impl ActiveModelBehavior for ActiveModel {}
