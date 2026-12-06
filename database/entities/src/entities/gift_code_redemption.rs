//! `SeaORM` Entity

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "gift_code_redemption")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub gift_code_id: i32,
	#[sea_orm(primary_key, auto_increment = false)]
	pub user_id: i32,
	#[sea_orm(column_type = "JsonBinary")]
	pub granted: Json,
	pub redeemed_at: DateTimeWithTimeZone,
	pub group_id: Option<i32>,
	#[sea_orm(column_type = "Text", nullable)]
	pub country: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub client_version: Option<String>,
	pub in_game: Option<bool>,
	#[sea_orm(column_type = "Text", nullable)]
	pub ip_hash: Option<String>,
	pub revoked_at: Option<DateTimeWithTimeZone>,
	pub revoked_by: Option<i32>,
	pub revoke_pending: bool,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::gift_code::Entity",
		from = "Column::GiftCodeId",
		to = "super::gift_code::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	GiftCode,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::UserId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	User,
}

impl Related<super::gift_code::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::GiftCode.def()
	}
}

impl Related<super::user::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::User.def()
	}
}

impl ActiveModelBehavior for ActiveModel {}
