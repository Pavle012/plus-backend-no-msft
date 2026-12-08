use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "gift_code_group")]
pub struct Model {
	#[sea_orm(primary_key)]
	pub id: i32,
	#[sea_orm(column_type = "Text")]
	pub name: String,
	#[sea_orm(column_type = "Text", nullable)]
	pub prefix: Option<String>,
	#[sea_orm(column_type = "JsonBinary")]
	pub rewards: Json,
	pub max_redemptions: Option<i32>,
	pub starts_at: Option<DateTimeWithTimeZone>,
	pub ends_at: Option<DateTimeWithTimeZone>,
	pub enabled: bool,
	pub code_length: i32,
	#[sea_orm(column_type = "Text")]
	pub recipient_kind: String,
	#[sea_orm(column_type = "Text", nullable)]
	pub recipient: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub notes: Option<String>,
	pub one_per_player: bool,
	pub pending_codes: i32,
	pub created_by: Option<i32>,
	pub created_at: DateTimeWithTimeZone,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(has_many = "super::gift_code::Entity")]
	GiftCode,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::CreatedBy",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	User,
}

impl Related<super::gift_code::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::GiftCode.def()
	}
}

impl Related<super::user::Entity> for Entity {
	fn to() -> RelationDef {
		Relation::User.def()
	}
}

impl ActiveModelBehavior for ActiveModel {}
