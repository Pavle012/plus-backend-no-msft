use sea_orm::entity::prelude::*;

use super::sea_orm_active_enums::SupportWatchSource;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_release_watches")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	pub ticket_id: Uuid,
	pub project_id: Uuid,
	#[sea_orm(column_type = "Text", nullable)]
	pub mod_id: Option<String>,
	#[sea_orm(column_type = "Text")]
	pub version: String,
	#[sea_orm(column_type = "Text", nullable)]
	pub message: Option<String>,
	pub source: SupportWatchSource,
	pub test_build_id: Option<Uuid>,
	pub issue_id: Option<Uuid>,
	pub created_at: DateTimeWithTimeZone,
	pub fired_at: Option<DateTimeWithTimeZone>
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::support_projects::Entity",
		from = "Column::ProjectId",
		to = "super::support_projects::Column::Id",
		on_update = "NoAction",
		on_delete = "NoAction"
	)]
	SupportProjects,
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

impl Related<super::support_projects::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportProjects.def() }
}

impl Related<super::support_test_builds::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportTestBuilds.def() }
}

impl Related<super::support_tickets::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportTickets.def() }
}

impl ActiveModelBehavior for ActiveModel {}
