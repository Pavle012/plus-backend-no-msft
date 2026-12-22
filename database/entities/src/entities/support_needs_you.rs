use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_needs_you")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	#[sea_orm(column_type = "Text")]
	pub kind: String,
	pub issue_id: Option<Uuid>,
	pub ticket_id: Option<Uuid>,
	pub project_id: Option<Uuid>,
	pub incident_id: Option<Uuid>,
	pub asked_at: DateTimeWithTimeZone,
	pub reasked_at: Option<DateTimeWithTimeZone>,
	pub done_at: Option<DateTimeWithTimeZone>,
	#[sea_orm(column_type = "JsonBinary", nullable)]
	pub data: Option<Json>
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
		belongs_to = "super::support_incidents::Entity",
		from = "Column::IncidentId",
		to = "super::support_incidents::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	SupportIncidents,
	#[sea_orm(
		belongs_to = "super::support_projects::Entity",
		from = "Column::ProjectId",
		to = "super::support_projects::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	SupportProjects,
	#[sea_orm(
		belongs_to = "super::support_tickets::Entity",
		from = "Column::TicketId",
		to = "super::support_tickets::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	SupportTickets
}

impl Related<super::support_issues::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportIssues.def() }
}

impl Related<super::support_incidents::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportIncidents.def() }
}

impl Related<super::support_projects::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportProjects.def() }
}

impl Related<super::support_tickets::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportTickets.def() }
}

impl ActiveModelBehavior for ActiveModel {}
