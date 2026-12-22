use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_regression_cases")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	pub review_id: Option<Uuid>,
	pub ticket_id: Option<Uuid>,
	pub contact_id: Uuid,
	#[sea_orm(column_type = "JsonBinary")]
	pub first_messages: Json,
	#[sea_orm(column_type = "JsonBinary")]
	pub attachments: Json,
	#[sea_orm(column_type = "JsonBinary", nullable)]
	pub client_info: Option<Json>,
	#[sea_orm(column_type = "JsonBinary", nullable)]
	pub log_summary: Option<Json>,
	#[sea_orm(column_type = "JsonBinary")]
	pub expected: Json,
	#[sea_orm(column_type = "JsonBinary", nullable)]
	pub matching_issue: Option<Json>,
	pub created_by: Option<i32>,
	pub created_at: DateTimeWithTimeZone,
	pub expires_at: Option<DateTimeWithTimeZone>
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
