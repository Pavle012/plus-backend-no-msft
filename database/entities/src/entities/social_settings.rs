use super::sea_orm_active_enums::{FriendRequestsFrom, GroupAddsFrom};
use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "social_settings")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub user_id: i32,
	pub notify_friends_online: bool,
	pub notify_best_friends_only: bool,
	pub record_encounters: bool,
	pub friend_requests_from: FriendRequestsFrom,
	pub group_adds_from: GroupAddsFrom,
	pub updated_at: DateTimeWithTimeZone,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
