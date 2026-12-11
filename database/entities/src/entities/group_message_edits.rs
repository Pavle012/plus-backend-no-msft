use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "group_message_edits")]
pub struct Model {
	#[sea_orm(primary_key)]
	pub id: i64,
	pub message_id: i64,
	pub content: String,
	pub replaced_at: DateTimeWithTimeZone,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::group_messages::Entity",
		from = "Column::MessageId",
		to = "super::group_messages::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	GroupMessages,
}

impl Related<super::group_messages::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::GroupMessages.def()
	}
}

impl ActiveModelBehavior for ActiveModel {}
