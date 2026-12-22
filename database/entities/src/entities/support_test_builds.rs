use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_test_builds")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	pub ticket_id: Uuid,
	pub project_id: Uuid,
	#[sea_orm(column_type = "Text")]
	pub label: String,
	#[sea_orm(column_type = "Text")]
	pub s3_key: String,
	#[sea_orm(column_type = "Text")]
	pub file_name: String,
	#[sea_orm(column_type = "Text")]
	pub sha256: String,
	pub size_bytes: i64,
	pub uploaded_by: Option<i32>,
	#[sea_orm(column_type = "Text", nullable)]
	pub target_version: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub mod_id: Option<String>,
	pub bad: bool,
	#[sea_orm(column_type = "Text", nullable)]
	pub bad_reason: Option<String>,
	pub released_at: Option<DateTimeWithTimeZone>,
	pub created_at: DateTimeWithTimeZone,
	pub expires_at: DateTimeWithTimeZone,
	pub sent_at: Option<DateTimeWithTimeZone>,
	pub target_set_at: Option<DateTimeWithTimeZone>,
	pub batch_id: Option<Uuid>
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::support_projects::Entity",
		from = "Column::ProjectId",
		to = "super::support_projects::Column::Id",
		on_update = "NoAction",
		on_delete = "NoAction"
	)]
	SupportProjects,
	#[sea_orm(has_many = "super::support_release_watches::Entity")]
	SupportReleaseWatches,
	#[sea_orm(has_many = "super::support_test_build_installs::Entity")]
	SupportTestBuildInstalls,
	#[sea_orm(
		belongs_to = "super::support_tickets::Entity",
		from = "Column::TicketId",
		to = "super::support_tickets::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	SupportTickets,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::UploadedBy",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	User
}

impl Related<super::support_projects::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportProjects.def() }
}

impl Related<super::support_release_watches::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportReleaseWatches.def() }
}

impl Related<super::support_test_build_installs::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportTestBuildInstalls.def() }
}

impl Related<super::support_tickets::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportTickets.def() }
}

impl Related<super::user::Entity> for Entity {
	fn to() -> RelationDef { Relation::User.def() }
}

impl ActiveModelBehavior for ActiveModel {}
