use sea_orm::entity::prelude::*;

use super::sea_orm_active_enums::{
	SupportPointerActor,
	SupportPointerMode,
	SupportPointerStatus
};

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "support_pointer_replies")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	#[sea_orm(column_type = "Text")]
	pub channel_id: String,
	#[sea_orm(column_type = "Text")]
	pub message_id: String,
	#[sea_orm(column_type = "Text")]
	pub author_discord_user_id: String,
	#[sea_orm(column_type = "Text")]
	pub author_name: String,
	#[sea_orm(column_type = "Text", nullable)]
	pub repost_bot_id: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub content: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub replied_to_content: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub replied_to_author_discord_user_id: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub replied_to_author_name: Option<String>,
	#[sea_orm(column_type = "JsonBinary", nullable)]
	pub author_names: Option<Json>,
	#[sea_orm(column_type = "JsonBinary", nullable)]
	pub replied_to_author_names: Option<Json>,
	pub reply_to_author: bool,
	#[sea_orm(column_type = "Float")]
	pub score: f32,
	#[sea_orm(column_type = "Text")]
	pub model_version: String,
	pub mode: SupportPointerMode,
	#[sea_orm(column_type = "Text", nullable)]
	pub reply_message_id: Option<String>,
	pub status: SupportPointerStatus,
	pub open_pressed_at: Option<DateTimeWithTimeZone>,
	pub not_a_question_at: Option<DateTimeWithTimeZone>,
	pub not_a_question_by: Option<SupportPointerActor>,
	pub example_id: Option<Uuid>,
	pub created_at: DateTimeWithTimeZone
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::support_pointer_examples::Entity",
		from = "Column::ExampleId",
		to = "super::support_pointer_examples::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	SupportPointerExamples
}

impl Related<super::support_pointer_examples::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportPointerExamples.def() }
}

impl ActiveModelBehavior for ActiveModel {}
