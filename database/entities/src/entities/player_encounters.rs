use super::sea_orm_active_enums::EncounterContext;
use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "player_encounters")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub user_id: i32,
	#[sea_orm(primary_key, auto_increment = false)]
	pub other_id: i32,
	pub first_at: DateTimeWithTimeZone,
	pub last_at: DateTimeWithTimeZone,
	pub count: i32,
	pub context: EncounterContext,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
