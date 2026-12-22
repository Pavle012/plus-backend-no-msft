use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "github_repo_access")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub repo_id: Uuid,
	#[sea_orm(primary_key, auto_increment = false)]
	pub github_user_id: i64,
	#[sea_orm(column_type = "Text")]
	pub permission: String,
	pub synced_at: DateTimeWithTimeZone,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
