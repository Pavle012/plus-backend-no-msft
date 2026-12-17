use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "github_repos")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	pub github_id: i64,
	#[sea_orm(column_type = "Text")]
	pub node_id: String,
	#[sea_orm(column_type = "Text")]
	pub owner: String,
	#[sea_orm(column_type = "Text")]
	pub name: String,
	#[sea_orm(column_type = "Text")]
	pub full_name: String,
	pub private: bool,
	pub archived: bool,
	pub has_issues: bool,
	pub installation_id: i64,
	pub project_id: Option<Uuid>,
	pub removed_at: Option<DateTimeWithTimeZone>,
	pub issues_synced_at: Option<DateTimeWithTimeZone>,
	pub access_synced_at: Option<DateTimeWithTimeZone>,
	pub created_at: DateTimeWithTimeZone,
	pub updated_at: DateTimeWithTimeZone,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
