use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "support_agent_org_usage")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false, column_type = "Text")]
	pub organization: String,
	#[sea_orm(primary_key, auto_increment = false)]
	pub day: Date,
	#[sea_orm(primary_key, auto_increment = false, column_type = "Text")]
	pub model: String,
	pub uncached_input_tokens: i64,
	pub cache_creation_input_tokens: i64,
	pub cache_read_input_tokens: i64,
	pub output_tokens: i64,
	pub requests: i64,
	#[sea_orm(column_type = "Double")]
	pub cost_usd: f64,
	#[sea_orm(column_type = "Double")]
	pub list_cost_usd: f64,
	pub pulled_at: DateTimeWithTimeZone
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
