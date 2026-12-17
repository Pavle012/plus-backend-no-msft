use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_contacts")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	#[sea_orm(unique)]
	pub user_id: Option<i32>,
	#[sea_orm(column_type = "Text", nullable, unique)]
	pub discord_user_id: Option<String>,
	#[sea_orm(column_type = "Text")]
	pub display_name: String,
	pub blocked_until: Option<DateTimeWithTimeZone>,
	#[sea_orm(column_type = "Text", nullable)]
	pub block_reason: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub discord_dm_channel_id: Option<String>,
	pub agent_cutoff_until: Option<DateTimeWithTimeZone>,
	#[sea_orm(column_type = "JsonBinary", nullable)]
	pub link_notice: Option<Json>,
	#[sea_orm(column_type = "JsonBinary", nullable)]
	pub panel_greeting: Option<Json>,
	pub launcher_notifications: bool,
	pub created_at: DateTimeWithTimeZone,
	#[sea_orm(column_type = "Text", nullable)]
	pub discord_username: Option<String>,
	pub guild_joined_at: Option<DateTimeWithTimeZone>,
	pub active_ticket_id: Option<Uuid>,
	pub new_ticket_at: Option<DateTimeWithTimeZone>,
	pub switcher_delivery_id: Option<Uuid>
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(has_many = "super::support_dm_choices::Entity")]
	SupportDmChoices,
	#[sea_orm(has_many = "super::support_queued_messages::Entity")]
	SupportQueuedMessages,
	#[sea_orm(has_many = "super::support_test_build_installs::Entity")]
	SupportTestBuildInstalls,
	#[sea_orm(has_many = "super::support_tickets::Entity")]
	SupportTickets,
	#[sea_orm(has_many = "super::support_uploads::Entity")]
	SupportUploads,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::UserId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	User
}

impl Related<super::support_dm_choices::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportDmChoices.def() }
}

impl Related<super::support_queued_messages::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportQueuedMessages.def() }
}

impl Related<super::support_test_build_installs::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportTestBuildInstalls.def() }
}

impl Related<super::support_tickets::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportTickets.def() }
}

impl Related<super::support_uploads::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportUploads.def() }
}

impl Related<super::user::Entity> for Entity {
	fn to() -> RelationDef { Relation::User.def() }
}

impl ActiveModelBehavior for ActiveModel {}
