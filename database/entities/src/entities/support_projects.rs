use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_projects")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	#[sea_orm(column_type = "Text", unique)]
	pub slug: String,
	#[sea_orm(column_type = "Text")]
	pub name: String,
	#[sea_orm(column_type = "Text", nullable)]
	pub github_repo: Option<String>,
	#[sea_orm(column_type = "Text")]
	pub release_source: String,
	#[sea_orm(column_type = "Text", nullable)]
	pub release_ref: Option<String>,
	pub in_oneclient_bundles: bool,
	pub mod_ids: Vec<String>,
	pub keywords: Vec<String>,
	pub maintainer_ids: Vec<i32>,
	pub archived: bool
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(has_many = "super::support_incidents::Entity")]
	SupportIncidents,
	#[sea_orm(has_many = "super::support_issues::Entity")]
	SupportIssues,
	#[sea_orm(has_many = "super::support_needs_you::Entity")]
	SupportNeedsYou,
	#[sea_orm(has_many = "super::support_release_notes::Entity")]
	SupportReleaseNotes,
	#[sea_orm(has_many = "super::support_release_watches::Entity")]
	SupportReleaseWatches,
	#[sea_orm(has_many = "super::support_test_builds::Entity")]
	SupportTestBuilds
}

impl Related<super::support_incidents::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportIncidents.def() }
}

impl Related<super::support_issues::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportIssues.def() }
}

impl Related<super::support_needs_you::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportNeedsYou.def() }
}

impl Related<super::support_release_notes::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportReleaseNotes.def() }
}

impl Related<super::support_release_watches::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportReleaseWatches.def() }
}

impl Related<super::support_test_builds::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportTestBuilds.def() }
}

impl ActiveModelBehavior for ActiveModel {}
