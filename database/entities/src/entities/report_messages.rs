use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "report_messages")]
pub struct Model {
	#[sea_orm(primary_key)]
	pub id: i64,
	pub report_id: i32,
	pub message_id: i64,
	pub sender_id: Option<i32>,
	pub sent_at: DateTimeWithTimeZone,
	pub edited_at: Option<DateTimeWithTimeZone>,
	pub deleted_at: Option<DateTimeWithTimeZone>,
	pub content: String,
	#[sea_orm(column_type = "JsonBinary")]
	pub edits: Json,
	pub is_context: bool,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::reports::Entity",
		from = "Column::ReportId",
		to = "super::reports::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	Reports,
}

impl Related<super::reports::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::Reports.def()
	}
}

impl ActiveModelBehavior for ActiveModel {}
