use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "gift_code_group_claim")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub group_id: i32,
	#[sea_orm(primary_key, auto_increment = false)]
	pub user_id: i32,
	pub claimed_at: DateTimeWithTimeZone,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::gift_code_group::Entity",
		from = "Column::GroupId",
		to = "super::gift_code_group::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	GiftCodeGroup,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::UserId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	User,
}

impl Related<super::gift_code_group::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::GiftCodeGroup.def()
	}
}

impl Related<super::user::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::User.def()
	}
}

impl ActiveModelBehavior for ActiveModel {}
