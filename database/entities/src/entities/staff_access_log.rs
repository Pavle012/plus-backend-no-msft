use super::sea_orm_active_enums::{AuditVia, ImpersonationMode, StaffAccessScope};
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
	pub impersonation_id: Option<Uuid>,
	pub mode: Option<ImpersonationMode>,
	pub full_reason: Option<String>,
	pub ended_at: Option<DateTimeWithTimeZone>,
	pub via: Option<AuditVia>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
