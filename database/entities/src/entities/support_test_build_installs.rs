use sea_orm::entity::prelude::*;

use super::sea_orm_active_enums::SupportInstallAction;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_test_build_installs")]
pub struct Model {
	#[sea_orm(primary_key)]
	pub id: i64,
	pub test_build_id: Uuid,
	pub contact_id: Uuid,
	pub user_id: Option<i32>,
	#[sea_orm(column_type = "Text", nullable)]
	pub instance_id: Option<String>,
	pub action: SupportInstallAction,
	#[sea_orm(column_type = "Text", nullable)]
	pub reason: Option<String>,
	pub updated_at: DateTimeWithTimeZone,
	#[sea_orm(column_type = "Text", nullable)]
	pub instance_name: Option<String>
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::support_contacts::Entity",
		from = "Column::ContactId",
		to = "super::support_contacts::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	SupportContacts,
	#[sea_orm(
		belongs_to = "super::support_test_builds::Entity",
		from = "Column::TestBuildId",
		to = "super::support_test_builds::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	SupportTestBuilds,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::UserId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	User
}

impl Related<super::support_contacts::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportContacts.def() }
}

impl Related<super::support_test_builds::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportTestBuilds.def() }
}

impl Related<super::user::Entity> for Entity {
	fn to() -> RelationDef { Relation::User.def() }
}

impl ActiveModelBehavior for ActiveModel {}
