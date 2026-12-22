use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_issue_edits")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	#[sea_orm(unique)]
	pub issue_id: Uuid,
	#[sea_orm(column_type = "Text")]
	pub repo: String,
	pub number: i32,
	#[sea_orm(column_type = "Text")]
	pub body: String,
	pub attempts: i32,
	pub next_attempt_at: DateTimeWithTimeZone,
	#[sea_orm(column_type = "Text", nullable)]
	pub last_error: Option<String>,
	pub created_at: DateTimeWithTimeZone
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
	SupportIssues
}

impl ActiveModelBehavior for ActiveModel {}
