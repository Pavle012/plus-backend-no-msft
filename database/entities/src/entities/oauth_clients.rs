use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "oauth_clients")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	#[sea_orm(column_type = "Text", nullable)]
	pub secret_hash: Option<String>,
	#[sea_orm(column_type = "Text")]
	pub auth_method: String,
	#[sea_orm(column_type = "Text")]
	pub name: String,
	#[sea_orm(column_type = "Text", nullable)]
	pub uri: Option<String>,
	pub redirect_uris: Vec<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub software_id: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub software_version: Option<String>,
	pub created_at: DateTimeWithTimeZone,
	pub last_used_at: Option<DateTimeWithTimeZone>
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(has_many = "super::oauth_grants::Entity")]
	OauthGrants,
	#[sea_orm(has_many = "super::oauth_requests::Entity")]
	OauthRequests
}

impl Related<super::oauth_grants::Entity> for Entity {
	fn to() -> RelationDef { Relation::OauthGrants.def() }
}

impl Related<super::oauth_requests::Entity> for Entity {
	fn to() -> RelationDef { Relation::OauthRequests.def() }
}

impl ActiveModelBehavior for ActiveModel {}
