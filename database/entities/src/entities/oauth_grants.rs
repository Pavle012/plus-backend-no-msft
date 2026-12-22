use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "oauth_grants")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	pub client_id: Uuid,
	pub user_id: i32,
	#[sea_orm(column_type = "Text")]
	pub scope: String,
	pub created_at: DateTimeWithTimeZone,
	pub last_used_at: DateTimeWithTimeZone,
	pub revoked_at: Option<DateTimeWithTimeZone>,
	#[sea_orm(column_type = "JsonBinary", nullable)]
	pub limits: Option<Json>
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::oauth_clients::Entity",
		from = "Column::ClientId",
		to = "super::oauth_clients::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	OauthClients,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::UserId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	User,
	#[sea_orm(has_many = "super::oauth_tokens::Entity")]
	OauthTokens
}

impl Related<super::oauth_clients::Entity> for Entity {
	fn to() -> RelationDef { Relation::OauthClients.def() }
}

impl Related<super::oauth_tokens::Entity> for Entity {
	fn to() -> RelationDef { Relation::OauthTokens.def() }
}

impl ActiveModelBehavior for ActiveModel {}
