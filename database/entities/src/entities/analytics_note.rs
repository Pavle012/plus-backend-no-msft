//! `SeaORM` Entity

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "analytics_note")]
pub struct Model {
	#[sea_orm(primary_key)]
	pub id: i32,
	pub starts_at: DateTimeWithTimeZone,
	pub ends_at: Option<DateTimeWithTimeZone>,
	#[sea_orm(column_type = "Text")]
	pub title: String,
	#[sea_orm(column_type = "Text", nullable)]
	pub body: Option<String>,
	pub created_by: Option<i32>,
	pub created_at: DateTimeWithTimeZone,
	pub tag_id: Option<i32>,
	#[sea_orm(column_type = "Text", nullable)]
	pub color: Option<String>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::CreatedBy",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	User,
	#[sea_orm(
		belongs_to = "super::analytics_note_tag::Entity",
		from = "Column::TagId",
		to = "super::analytics_note_tag::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	AnalyticsNoteTag,
}

impl Related<super::user::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::User.def()
	}
}

impl ActiveModelBehavior for ActiveModel {}
