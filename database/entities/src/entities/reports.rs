use super::sea_orm_active_enums::{GroupKind, ReportPlace, ReportReason};
use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "reports")]
pub struct Model {
	#[sea_orm(primary_key)]
	pub id: i32,
	pub reporter_id: Option<i32>,
	pub target_id: Option<i32>,
	pub group_id: Option<i32>,
	pub lfg_card_id: Option<Uuid>,
	pub reason: ReportReason,
	pub note: String,
	pub created_at: DateTimeWithTimeZone,
	pub place: ReportPlace,
	pub group_kind: Option<GroupKind>,
	pub group_name: Option<String>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(has_many = "super::report_messages::Entity")]
	ReportMessages,
}

impl Related<super::report_messages::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::ReportMessages.def()
	}
}

impl ActiveModelBehavior for ActiveModel {}
