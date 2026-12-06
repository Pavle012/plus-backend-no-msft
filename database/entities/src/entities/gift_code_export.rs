use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "gift_code_export")]
pub struct Model {
	#[sea_orm(primary_key)]
	pub id: i32,
	pub user_id: Option<i32>,
	pub group_id: Option<i32>,
	#[sea_orm(column_type = "JsonBinary")]
	pub filters: Json,
	pub rows: i64,
	pub exported_at: DateTimeWithTimeZone,
	pub completed_at: Option<DateTimeWithTimeZone>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::UserId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	User,
	#[sea_orm(
		belongs_to = "super::gift_code_group::Entity",
		from = "Column::GroupId",
		to = "super::gift_code_group::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	GiftCodeGroup,
}

impl Related<super::user::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::User.def()
	}
}

impl Related<super::gift_code_group::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::GiftCodeGroup.def()
	}
}

impl ActiveModelBehavior for ActiveModel {}
