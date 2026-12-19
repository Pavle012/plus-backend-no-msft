use sea_orm::entity::prelude::*;

use super::sea_orm_active_enums::SupportIssueState;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_issues")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	pub project_id: Option<Uuid>,
	#[sea_orm(column_type = "Text")]
	pub repo: String,
	pub number: Option<i32>,
	#[sea_orm(column_type = "Text", nullable)]
	pub url: Option<String>,
	#[sea_orm(column_type = "Text")]
	pub title: String,
	pub state: SupportIssueState,
	pub duplicate_of: Option<Uuid>,
	#[sea_orm(column_type = "JsonBinary")]
	pub fields: Json,
	#[sea_orm(column_type = "Text", nullable)]
	pub draft_reason: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub fixed_in_version: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub fixed_mod_id: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub pr_url: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub pr_state: Option<String>,
	pub created_by: Option<i32>,
	pub agent_run_id: Option<Uuid>,
	pub created_at: DateTimeWithTimeZone,
	pub filed_at: Option<DateTimeWithTimeZone>,
	pub closed_at: Option<DateTimeWithTimeZone>,
	pub gone_at: Option<DateTimeWithTimeZone>,
	#[sea_orm(column_type = "Text", nullable)]
	pub gone_reason: Option<String>,
	pub count_comment_id: Option<i64>,
	pub count_comment_due_at: Option<DateTimeWithTimeZone>,
	pub after_fix_at: Option<DateTimeWithTimeZone>,
	pub body_ticket_id: Option<Uuid>,
	pub retry_at: Option<DateTimeWithTimeZone>
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "Entity",
		from = "Column::DuplicateOf",
		to = "Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	SelfRef,
	#[sea_orm(has_many = "super::support_needs_you::Entity")]
	SupportNeedsYou,
	#[sea_orm(
		belongs_to = "super::support_projects::Entity",
		from = "Column::ProjectId",
		to = "super::support_projects::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	SupportProjects,
	#[sea_orm(has_many = "super::support_ticket_issues::Entity")]
	SupportTicketIssues,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::CreatedBy",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	User
}

impl Related<super::support_needs_you::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportNeedsYou.def() }
}

impl Related<super::support_projects::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportProjects.def() }
}

impl Related<super::support_ticket_issues::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportTicketIssues.def() }
}

impl Related<super::user::Entity> for Entity {
	fn to() -> RelationDef { Relation::User.def() }
}

impl ActiveModelBehavior for ActiveModel {}
