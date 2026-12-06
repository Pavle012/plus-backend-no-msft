use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "gift_code_attempt")]
pub struct Model {
	#[sea_orm(primary_key)]
	pub id: i64,
	pub user_id: i32,
	#[sea_orm(column_type = "Text")]
	pub input: String,
	pub gift_code_id: Option<i32>,
	pub group_id: Option<i32>,
	#[sea_orm(column_type = "Text")]
	pub outcome: String,
	#[sea_orm(column_type = "Text", nullable)]
	pub ip_hash: Option<String>,
	pub attempted_at: DateTimeWithTimeZone,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::UserId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	User,
	#[sea_orm(
		belongs_to = "super::gift_code::Entity",
		from = "Column::GiftCodeId",
		to = "super::gift_code::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	GiftCode,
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

impl Related<super::gift_code::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::GiftCode.def()
	}
}

impl Related<super::gift_code_group::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::GiftCodeGroup.def()
	}
}

impl ActiveModelBehavior for ActiveModel {}
