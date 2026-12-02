//! `SeaORM` Entity

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "gift_code")]
pub struct Model {
	#[sea_orm(primary_key)]
	pub id: i32,
	#[sea_orm(column_type = "Text", unique)]
	pub code: String,
	#[sea_orm(column_type = "Text")]
	pub name: String,
	#[sea_orm(column_type = "JsonBinary")]
	pub rewards: Json,
	pub max_redemptions: Option<i32>,
	pub starts_at: Option<DateTimeWithTimeZone>,
	pub ends_at: Option<DateTimeWithTimeZone>,
	pub enabled: bool,
	pub created_at: DateTimeWithTimeZone,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(has_many = "super::gift_code_redemption::Entity")]
	GiftCodeRedemption,
}

impl Related<super::gift_code_redemption::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::GiftCodeRedemption.def()
	}
}

impl ActiveModelBehavior for ActiveModel {}
