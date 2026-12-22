use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_agent_org_pulls")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false, column_type = "Text")]
	pub organization: String,
	pub pulled_at: Option<DateTimeWithTimeZone>,
	pub refreshed_at: Option<DateTimeWithTimeZone>,
	pub covered_from: Option<Date>,
	pub failures: i32,
	pub retry_at: Option<DateTimeWithTimeZone>,
	#[sea_orm(column_type = "Text", nullable)]
	pub error: Option<String>,
	pub updated_at: DateTimeWithTimeZone
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
