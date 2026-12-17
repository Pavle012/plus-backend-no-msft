use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "issue_events")]
pub struct Model {
	#[sea_orm(primary_key)]
	pub id: i64,
	pub issue_id: Uuid,
	pub actor_user_id: Option<i32>,
	#[sea_orm(column_type = "Text")]
	pub via: String,
	#[sea_orm(column_type = "Text", nullable)]
	pub client_name: Option<String>,
	#[sea_orm(column_type = "Text")]
	pub kind: String,
	#[sea_orm(column_type = "JsonBinary")]
	pub data: Json,
	pub created_at: DateTimeWithTimeZone,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
