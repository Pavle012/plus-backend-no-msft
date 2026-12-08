//! `SeaORM` Entity

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "gift_code")]
pub struct Model {
	#[sea_orm(primary_key)]
	pub id: i32,
	#[sea_orm(column_type = "Text", unique)]
	pub code: String,
	#[sea_orm(column_type = "Text", nullable)]
	pub name: Option<String>,
	#[sea_orm(column_type = "JsonBinary", nullable)]
	pub rewards: Option<Json>,
	pub max_redemptions: Option<i32>,
	pub starts_at: Option<DateTimeWithTimeZone>,
	pub ends_at: Option<DateTimeWithTimeZone>,
	pub enabled: bool,
	pub created_at: DateTimeWithTimeZone,
	pub group_id: Option<i32>,
	pub redemptions: i32,
	pub first_exported_at: Option<DateTimeWithTimeZone>,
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
	#[sea_orm(has_many = "super::gift_code_redemption::Entity")]
	GiftCodeRedemption,
}

impl Related<super::gift_code_group::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::GiftCodeGroup.def()
	}
}

impl Related<super::gift_code_redemption::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::GiftCodeRedemption.def()
	}
}

impl ActiveModelBehavior for ActiveModel {}
