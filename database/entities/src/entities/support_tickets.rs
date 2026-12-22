use sea_orm::entity::prelude::*;

use super::sea_orm_active_enums::{
	SupportAssignment,
	SupportChannel,
	SupportResolution,
	SupportTicketStatus
};

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_tickets")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	#[sea_orm(unique)]
	pub number: i64,
	pub contact_id: Uuid,
	pub status: SupportTicketStatus,
	#[sea_orm(column_type = "Text", nullable)]
	pub category: Option<String>,
	#[sea_orm(column_type = "Text")]
	pub subject: String,
	pub source: SupportChannel,
	pub assignee_id: Option<i32>,
	pub assignment: Option<SupportAssignment>,
	pub agent_paused_until: Option<DateTimeWithTimeZone>,
	pub agent_paused_by: Option<i32>,
	pub rating: Option<i16>,
	pub assigned_by_id: Option<i32>,
	pub owned_at: Option<DateTimeWithTimeZone>,
	pub owner_last_reply_at: Option<DateTimeWithTimeZone>,
	pub up_for_grabs_since: Option<DateTimeWithTimeZone>,
	pub priority: i16,
	#[sea_orm(column_type = "Text", nullable)]
	pub language: Option<String>,
	pub tags: Vec<String>,
	pub previous_ticket_id: Option<Uuid>,
	#[sea_orm(column_type = "JsonBinary", nullable)]
	pub client_info: Option<Json>,
	pub project_ids: Vec<Uuid>,
	pub resolution: Option<SupportResolution>,
	#[sea_orm(column_type = "Text", nullable)]
	pub resolution_detail: Option<String>,
	pub incident_id: Option<Uuid>,
	pub snoozed_until: Option<DateTimeWithTimeZone>,
	#[sea_orm(column_type = "JsonBinary", nullable)]
	pub snooze_release: Option<Json>,
	pub escalated_at: Option<DateTimeWithTimeZone>,
	pub suggested_resolution: Option<SupportResolution>,
	pub ai_disclosed: bool,
	#[sea_orm(column_type = "JsonBinary", nullable)]
	pub log_summary: Option<Json>,
	#[sea_orm(column_type = "Text", nullable)]
	pub agent_notes: Option<String>,
	pub agent_notes_updated_at: Option<DateTimeWithTimeZone>,
	#[sea_orm(column_type = "Text", nullable)]
	pub persona: Option<String>,
	#[sea_orm(column_type = "JsonBinary", nullable)]
	pub solve_check: Option<Json>,
	pub info_gathering_since: Option<DateTimeWithTimeZone>,
	#[sea_orm(column_type = "Text", nullable)]
	pub idempotency_key: Option<String>,
	pub pending_since: Option<DateTimeWithTimeZone>,
	pub reminded_at: Option<DateTimeWithTimeZone>,
	pub last_reply_at: Option<DateTimeWithTimeZone>,
	pub greeting_hold_at: Option<DateTimeWithTimeZone>,
	pub unreachable_at: Option<DateTimeWithTimeZone>,
	pub says_solved_at: Option<DateTimeWithTimeZone>,
	pub created_at: DateTimeWithTimeZone,
	pub updated_at: DateTimeWithTimeZone,
	pub first_response_at: Option<DateTimeWithTimeZone>,
	pub resolved_at: Option<DateTimeWithTimeZone>,
	pub closed_at: Option<DateTimeWithTimeZone>
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(has_one = "super::support_agent_turns::Entity")]
	SupportAgentTurns,
	#[sea_orm(
		belongs_to = "super::support_contacts::Entity",
		from = "Column::ContactId",
		to = "super::support_contacts::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	SupportContacts,
	#[sea_orm(has_many = "super::support_deliveries::Entity")]
	SupportDeliveries,
	#[sea_orm(has_many = "super::support_events::Entity")]
	SupportEvents,
	#[sea_orm(
		belongs_to = "super::support_incidents::Entity",
		from = "Column::IncidentId",
		to = "super::support_incidents::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	SupportIncidents,
	#[sea_orm(has_many = "super::support_link_approvals::Entity")]
	SupportLinkApprovals,
	#[sea_orm(has_many = "super::support_messages::Entity")]
	SupportMessages,
	#[sea_orm(has_many = "super::support_needs_you::Entity")]
	SupportNeedsYou,
	#[sea_orm(has_many = "super::support_queued_messages::Entity")]
	SupportQueuedMessages,
	#[sea_orm(has_many = "super::support_read_state::Entity")]
	SupportReadState,
	#[sea_orm(has_many = "super::support_release_watches::Entity")]
	SupportReleaseWatches,
	#[sea_orm(has_many = "super::support_requests::Entity")]
	SupportRequests,
	#[sea_orm(has_many = "super::support_reviews::Entity")]
	SupportReviews,
	#[sea_orm(has_many = "super::support_test_builds::Entity")]
	SupportTestBuilds,
	#[sea_orm(has_many = "super::support_ticket_issues::Entity")]
	SupportTicketIssues,
	#[sea_orm(
		belongs_to = "Entity",
		from = "Column::PreviousTicketId",
		to = "Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	SelfRef,
	#[sea_orm(has_many = "super::support_watchers::Entity")]
	SupportWatchers,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::AgentPausedBy",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	User3,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::AssignedById",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	User2,
	#[sea_orm(
		belongs_to = "super::user::Entity",
		from = "Column::AssigneeId",
		to = "super::user::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	User1
}

impl Related<super::support_agent_turns::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportAgentTurns.def() }
}

impl Related<super::support_contacts::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportContacts.def() }
}

impl Related<super::support_deliveries::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportDeliveries.def() }
}

impl Related<super::support_events::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportEvents.def() }
}

impl Related<super::support_incidents::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportIncidents.def() }
}

impl Related<super::support_link_approvals::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportLinkApprovals.def() }
}

impl Related<super::support_messages::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportMessages.def() }
}

impl Related<super::support_needs_you::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportNeedsYou.def() }
}

impl Related<super::support_queued_messages::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportQueuedMessages.def() }
}

impl Related<super::support_read_state::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportReadState.def() }
}

impl Related<super::support_release_watches::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportReleaseWatches.def() }
}

impl Related<super::support_requests::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportRequests.def() }
}

impl Related<super::support_reviews::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportReviews.def() }
}

impl Related<super::support_test_builds::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportTestBuilds.def() }
}

impl Related<super::support_ticket_issues::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportTicketIssues.def() }
}

impl Related<super::support_watchers::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportWatchers.def() }
}

impl ActiveModelBehavior for ActiveModel {}
