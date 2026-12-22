use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "oauth_tokens")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	pub grant_id: Uuid,
	#[sea_orm(column_type = "Text")]
	pub kind: String,
	#[sea_orm(column_type = "Text", unique)]
	pub token_hash: String,
	pub expires_at: DateTimeWithTimeZone,
	pub used_at: Option<DateTimeWithTimeZone>,
	pub created_at: DateTimeWithTimeZone
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::oauth_grants::Entity",
		from = "Column::GrantId",
		to = "super::oauth_grants::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	OauthGrants
}

impl Related<super::oauth_grants::Entity> for Entity {
	fn to() -> RelationDef { Relation::OauthGrants.def() }
}

impl ActiveModelBehavior for ActiveModel {}
