use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_settings_history")]
pub struct Model {
	#[sea_orm(primary_key)]
	pub id: i64,
	#[sea_orm(column_type = "Text")]
	pub key: String,
	#[sea_orm(column_type = "JsonBinary", nullable)]
	pub before: Option<Json>,
	#[sea_orm(column_type = "JsonBinary", nullable)]
	pub after: Option<Json>,
	pub actor_user_id: Option<i32>,
	#[sea_orm(column_type = "JsonBinary", nullable)]
	pub data: Option<Json>,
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
