use sea_orm::entity::prelude::*;

use super::sea_orm_active_enums::{SupportExampleLabel, SupportExampleSource};

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_pointer_examples")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	pub label: SupportExampleLabel,
	#[sea_orm(column_type = "Text")]
	pub text: String,
	#[sea_orm(column_type = "Text", nullable)]
	pub replied_to_text: Option<String>,
	pub reply_to_author: bool,
	pub source: SupportExampleSource,
	pub created_by: Option<i32>,
	pub created_at: DateTimeWithTimeZone
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(has_many = "super::support_pointer_replies::Entity")]
	SupportPointerReplies,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::CreatedBy",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	User
}

impl Related<super::support_pointer_replies::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportPointerReplies.def() }
}

impl Related<super::user::Entity> for Entity {
	fn to() -> RelationDef { Relation::User.def() }
}

impl ActiveModelBehavior for ActiveModel {}
