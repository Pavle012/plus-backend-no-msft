use sea_orm::entity::prelude::*;

use super::sea_orm_active_enums::SupportReadVia;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_read_log")]
pub struct Model {
	#[sea_orm(primary_key)]
	pub id: i64,
	pub actor_user_id: Option<i32>,
	pub via: SupportReadVia,
	#[sea_orm(column_type = "Text")]
	pub route: String,
	pub ticket_ids: Vec<Uuid>,
	pub created_at: DateTimeWithTimeZone
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::ActorUserId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	User
}

impl Related<super::user::Entity> for Entity {
	fn to() -> RelationDef { Relation::User.def() }
}

impl ActiveModelBehavior for ActiveModel {}
