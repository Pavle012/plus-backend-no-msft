use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "github_issues")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	pub repo_id: Uuid,
	pub github_id: i64,
	#[sea_orm(column_type = "Text")]
	pub node_id: String,
	pub number: i32,
	#[sea_orm(column_type = "Text")]
	pub title: String,
	#[sea_orm(column_type = "Text")]
	pub body: String,
	pub body_truncated: bool,
	#[sea_orm(column_type = "Text")]
	pub author_login: String,
	#[sea_orm(column_type = "Text")]
	pub state: String,
	#[sea_orm(column_type = "Text", nullable)]
	pub state_reason: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub issue_type: Option<String>,
	pub labels: Vec<String>,
	pub assignee_logins: Vec<String>,
	pub comments_count: i32,
	pub reactions_up: i32,
	pub support_issue_id: Option<Uuid>,
	pub project_id: Option<Uuid>,
	#[sea_orm(column_type = "Text")]
	pub kind: String,
	#[sea_orm(column_type = "Text")]
	pub kind_source: String,
	pub has_repro: bool,
	#[sea_orm(column_type = "Text", nullable)]
	pub repro_source: Option<String>,
	pub regression: bool,
	#[sea_orm(column_type = "Text", nullable)]
	pub regression_source: Option<String>,
	pub github_created_at: DateTimeWithTimeZone,
	pub github_updated_at: DateTimeWithTimeZone,
	pub closed_at: Option<DateTimeWithTimeZone>,
	pub last_comment_at: Option<DateTimeWithTimeZone>,
	pub last_activity_at: DateTimeWithTimeZone,
	#[sea_orm(column_type = "JsonBinary")]
	pub previous_refs: Json,
	pub gone_at: Option<DateTimeWithTimeZone>,
	#[sea_orm(column_type = "Text", nullable)]
	pub gone_reason: Option<String>,
	pub synced_at: DateTimeWithTimeZone,
	pub created_at: DateTimeWithTimeZone,
	pub updated_at: DateTimeWithTimeZone,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
