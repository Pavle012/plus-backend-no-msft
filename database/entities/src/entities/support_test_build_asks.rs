use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_test_build_asks")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub test_build_id: Uuid,
	pub first_downloaded_at: DateTimeWithTimeZone,
	pub asked_at: Option<DateTimeWithTimeZone>
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::support_test_builds::Entity",
		from = "Column::TestBuildId",
		to = "super::support_test_builds::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	SupportTestBuilds
}

impl Related<super::support_test_builds::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportTestBuilds.def() }
}

impl ActiveModelBehavior for ActiveModel {}
