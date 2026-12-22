use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_release_notes")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	pub project_id: Uuid,
	#[sea_orm(column_type = "Text")]
	pub version: String,
	pub released_at: Option<DateTimeWithTimeZone>,
	#[sea_orm(column_type = "Text", nullable)]
	pub body: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub source_url: Option<String>,
	pub fetched_at: DateTimeWithTimeZone
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::support_projects::Entity",
		from = "Column::ProjectId",
		to = "super::support_projects::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	SupportProjects
}

impl Related<super::support_projects::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportProjects.def() }
}

impl ActiveModelBehavior for ActiveModel {}
