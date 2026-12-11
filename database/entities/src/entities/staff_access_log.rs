use super::sea_orm_active_enums::StaffAccessScope;
use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "staff_access_log")]
pub struct Model {
	#[sea_orm(primary_key)]
	pub id: i32,
	pub staff_id: Option<i32>,
	pub api_token_id: Option<i32>,
	pub target_id: Option<i32>,
	pub scope: StaffAccessScope,
	pub reason: Option<String>,
	pub group_id: Option<i32>,
	pub message_id: Option<i64>,
	pub report_id: Option<i32>,
	pub created_at: DateTimeWithTimeZone,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
