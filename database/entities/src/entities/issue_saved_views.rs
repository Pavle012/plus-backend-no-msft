use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "issue_saved_views")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	#[sea_orm(column_type = "Text")]
	pub slug: String,
	#[sea_orm(column_type = "Text")]
	pub name: String,
	pub owner_id: Option<i32>,
	pub built_in: bool,
	#[sea_orm(column_type = "JsonBinary")]
	pub filters: Json,
	#[sea_orm(column_type = "Text")]
	pub sort: String,
	pub created_at: DateTimeWithTimeZone,
	pub updated_at: DateTimeWithTimeZone,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
