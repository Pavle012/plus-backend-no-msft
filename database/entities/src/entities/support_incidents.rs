use sea_orm::entity::prelude::*;

use super::sea_orm_active_enums::SupportIncidentStatus;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_incidents")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	#[sea_orm(column_type = "Text")]
	pub title: String,
	pub project_id: Option<Uuid>,
	pub status: SupportIncidentStatus,
	pub show_banner: bool,
	pub outage: bool,
	#[sea_orm(column_type = "Text", nullable)]
	pub status_url: Option<String>,
	#[sea_orm(column_type = "Text")]
	pub public_message: String,
	#[sea_orm(column_type = "Text", nullable)]
	pub fix_message: Option<String>,
	#[sea_orm(column_type = "JsonBinary")]
	pub r#match: Json,
	#[sea_orm(column_type = "Text", nullable)]
	pub github_issue_url: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub fixed_in_version: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub fixed_mod_id: Option<String>,
	pub created_by: Option<i32>,
	pub created_at: DateTimeWithTimeZone,
	pub fixed_at: Option<DateTimeWithTimeZone>,
	pub overflow_until: Option<DateTimeWithTimeZone>
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::support_projects::Entity",
		from = "Column::ProjectId",
		to = "super::support_projects::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	SupportProjects,
	#[sea_orm(has_many = "super::support_tickets::Entity")]
	SupportTickets,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::CreatedBy",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	User
}

impl Related<super::support_projects::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportProjects.def() }
}

impl Related<super::support_tickets::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportTickets.def() }
}

impl Related<super::user::Entity> for Entity {
	fn to() -> RelationDef { Relation::User.def() }
}

impl ActiveModelBehavior for ActiveModel {}
