use super::sea_orm_active_enums::ProfileVisibility;
use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "player_profiles")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub user_id: i32,
	pub pronouns: Vec<String>,
	pub show_discord: bool,
	pub visibility: ProfileVisibility,
	pub friend_list_visibility: ProfileVisibility,
	pub show_in_mutual_friends: bool,
	pub show_recent_activity: bool,
	pub updated_at: DateTimeWithTimeZone,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
