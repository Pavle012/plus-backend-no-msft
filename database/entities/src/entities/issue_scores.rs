use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "issue_scores")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub issue_id: Uuid,
	pub score: f64,
	pub computed_band: i16,
	pub band: i16,
	#[sea_orm(column_type = "JsonBinary")]
	pub breakdown: Json,
	#[sea_orm(column_type = "JsonBinary")]
	pub inputs: Json,
	pub settings_version: i32,
	pub computed_at: DateTimeWithTimeZone,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
