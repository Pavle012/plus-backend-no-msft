use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "github_webhook_deliveries")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false, column_type = "Text")]
	pub delivery_id: String,
	#[sea_orm(column_type = "Text")]
	pub event: String,
	#[sea_orm(column_type = "Text", nullable)]
	pub action: Option<String>,
	pub received_at: DateTimeWithTimeZone,
	pub processed_at: Option<DateTimeWithTimeZone>,
	#[sea_orm(column_type = "Text", nullable)]
	pub error: Option<String>,
	#[sea_orm(column_type = "JsonBinary", nullable)]
	pub payload: Option<Json>
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
