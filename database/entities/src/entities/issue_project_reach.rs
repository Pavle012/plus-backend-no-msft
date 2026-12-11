use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "issue_project_reach")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub project_id: Uuid,
	pub players_30d: i32,
	#[sea_orm(column_type = "Text")]
	pub source: String,
	pub computed_at: DateTimeWithTimeZone,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
