use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "oauth_requests")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	pub client_id: Uuid,
	#[sea_orm(column_type = "Text")]
	pub redirect_uri: String,
	pub redirect_uri_given: bool,
	#[sea_orm(column_type = "Text", nullable)]
	pub state: Option<String>,
	#[sea_orm(column_type = "Text")]
	pub code_challenge: String,
	#[sea_orm(column_type = "Text")]
	pub scope: String,
	#[sea_orm(column_type = "Text", nullable)]
	pub resource: Option<String>,
	pub user_id: Option<i32>,
	#[sea_orm(column_type = "Text", nullable, unique)]
	pub code_hash: Option<String>,
	pub created_at: DateTimeWithTimeZone,
	pub expires_at: DateTimeWithTimeZone,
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
	User
}

impl Related<super::oauth_clients::Entity> for Entity {
	fn to() -> RelationDef { Relation::OauthClients.def() }
}

impl ActiveModelBehavior for ActiveModel {}
