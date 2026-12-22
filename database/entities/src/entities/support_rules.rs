use sea_orm::entity::prelude::*;

use super::sea_orm_active_enums::SupportRuleMode;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_rules")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	#[sea_orm(column_type = "Text")]
	pub name: String,
	pub enabled: bool,
	#[sea_orm(column_type = "JsonBinary")]
	pub r#match: Json,
	#[sea_orm(column_type = "JsonBinary", nullable)]
	pub set: Option<Json>,
	pub macro_id: Option<Uuid>,
	pub mode: SupportRuleMode,
	pub hits: i32,
	pub accepted: i32,
	pub updated_at: DateTimeWithTimeZone,
	pub updated_by: Option<i32>
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::support_macros::Entity",
		from = "Column::MacroId",
		to = "super::support_macros::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	SupportMacros
}

impl Related<super::support_macros::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportMacros.def() }
}

impl ActiveModelBehavior for ActiveModel {}
