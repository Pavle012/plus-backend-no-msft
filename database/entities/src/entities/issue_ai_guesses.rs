use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "issue_ai_guesses")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub issue_id: Uuid,
	#[sea_orm(column_type = "Text")]
	pub status: String,
	#[sea_orm(column_type = "Text", nullable)]
	pub summary: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub severity: Option<String>,
	pub data_loss_kinds: Vec<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub reason: Option<String>,
	#[sea_orm(column_type = "Text")]
	pub model: String,
	#[sea_orm(column_type = "Text")]
	pub prompt_version: String,
	#[sea_orm(column_type = "Text", nullable)]
	pub input_hash: Option<String>,
	pub tokens_in: i32,
	pub tokens_out: i32,
	pub cost_usd: f64,
	pub created_at: DateTimeWithTimeZone,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
