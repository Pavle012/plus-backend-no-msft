use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "support_agent_usage")]
pub struct Model {
	#[sea_orm(primary_key)]
	pub id: i64,
	pub run_id: Uuid,
	pub turn_id: Option<Uuid>,
	#[sea_orm(column_type = "Text", nullable)]
	pub organization: Option<String>,
	#[sea_orm(column_type = "Text")]
	pub model: String,
	pub tokens_in: i64,
	pub tokens_out: i64,
	#[sea_orm(column_type = "Double")]
	pub cost_usd: f64,
	pub created_at: DateTimeWithTimeZone
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::support_agent_turns::Entity",
		from = "Column::TurnId",
		to = "super::support_agent_turns::Column::Id",
		on_update = "NoAction",
		on_delete = "SetNull"
	)]
	SupportAgentTurns
}

impl Related<super::support_agent_turns::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportAgentTurns.def() }
}

impl ActiveModelBehavior for ActiveModel {}
