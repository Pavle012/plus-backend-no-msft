use sea_orm::entity::prelude::*;

use super::sea_orm_active_enums::AuditVia;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "admin_audit_events")]
pub struct Model {
	#[sea_orm(primary_key)]
	pub id: i64,
	pub actor_user_id: Option<i32>,
	pub api_token_id: Option<i32>,
	pub via: AuditVia,
	#[sea_orm(column_type = "Text", nullable)]
	pub client_name: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub client_version: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub tool: Option<String>,
	#[sea_orm(column_type = "Text")]
	pub method: String,
	#[sea_orm(column_type = "Text")]
	pub route: String,
	#[sea_orm(column_type = "JsonBinary")]
	pub target: Json,
	#[sea_orm(column_type = "JsonBinary")]
	pub input: Json,
	pub status: i16,
	pub impersonation_id: Option<Uuid>,
	pub created_at: DateTimeWithTimeZone,
	#[sea_orm(column_type = "Text", nullable)]
	pub confirmed_by: Option<String>,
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
	User,
	#[sea_orm(
		belongs_to = "super::api_token::Entity",
		from = "Column::ApiTokenId",
		to = "super::api_token::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	ApiToken,
}

impl Related<super::user::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::User.def()
	}
}

impl Related<super::api_token::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::ApiToken.def()
	}
}

impl ActiveModelBehavior for ActiveModel {}
