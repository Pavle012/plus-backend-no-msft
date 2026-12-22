use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_macros")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	#[sea_orm(column_type = "Text")]
	pub name: String,
	#[sea_orm(column_type = "Text")]
	pub body: String,
	#[sea_orm(column_type = "Text", nullable)]
	pub category: Option<String>,
	#[sea_orm(column_type = "JsonBinary")]
	pub actions: Json,
	pub triage: bool,
	#[sea_orm(column_type = "Text", nullable)]
	pub kb_url: Option<String>,
	pub owner_id: Option<i32>,
	pub reviewed_at: Option<DateTimeWithTimeZone>,
	pub reviewed_by: Option<i32>,
	pub created_by: Option<i32>,
	pub updated_at: DateTimeWithTimeZone,
	pub uses: i32
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(has_many = "super::support_rules::Entity")]
	SupportRules,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::CreatedBy",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	User2,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::OwnerId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	User1
}

impl Related<super::support_rules::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportRules.def() }
}

impl ActiveModelBehavior for ActiveModel {}
