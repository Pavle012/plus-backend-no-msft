use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_ticket_issues")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub ticket_id: Uuid,
	#[sea_orm(primary_key, auto_increment = false)]
	pub issue_id: Uuid,
	pub linked_by: Option<i32>,
	pub agent_run_id: Option<Uuid>,
	pub created_at: DateTimeWithTimeZone,
	pub after_fix_at: Option<DateTimeWithTimeZone>
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::support_issues::Entity",
		from = "Column::IssueId",
		to = "super::support_issues::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	SupportIssues,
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
		from = "Column::LinkedBy",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	User
}

impl Related<super::support_issues::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportIssues.def() }
}

impl Related<super::support_tickets::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportTickets.def() }
}

impl Related<super::user::Entity> for Entity {
	fn to() -> RelationDef { Relation::User.def() }
}

impl ActiveModelBehavior for ActiveModel {}
