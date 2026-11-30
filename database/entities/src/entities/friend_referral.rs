//! `SeaORM` Entity

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "friend_referral")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub referred_id: i32,
	pub referrer_id: i32,
	pub created_at: DateTimeWithTimeZone,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::ReferredId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	Referred,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::ReferrerId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	Referrer,
}

impl ActiveModelBehavior for ActiveModel {}
