use sea_orm::entity::prelude::*;

use super::sea_orm_active_enums::SupportTurnOutcome;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "support_agent_turns")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	#[sea_orm(unique)]
	pub ticket_id: Uuid,
	pub run_id: Uuid,
	#[sea_orm(column_type = "Text", nullable)]
	pub model: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub prompt_version: Option<String>,
	pub started_at: DateTimeWithTimeZone,
	pub ended_at: Option<DateTimeWithTimeZone>,
	pub outcome: Option<SupportTurnOutcome>,
	pub tokens_in: i64,
	pub tokens_out: i64,
	#[sea_orm(column_type = "Double")]
	pub cost_usd: f64,
	#[sea_orm(column_type = "Text", nullable)]
	pub key_ref: Option<String>,
	pub log_bytes: i64,
	pub failed: bool,
	pub replied: bool,
	pub screening_error: bool,
	pub canary_id: Option<Uuid>,
	#[sea_orm(column_type = "Text", nullable)]
	pub main_model: Option<String>,
	pub skip_breaker: bool
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::support_tickets::Entity",
		from = "Column::TicketId",
		to = "super::support_tickets::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	SupportTickets
}

impl Related<super::support_tickets::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportTickets.def() }
}

impl ActiveModelBehavior for ActiveModel {}
