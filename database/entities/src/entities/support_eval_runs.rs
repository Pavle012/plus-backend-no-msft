use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "support_eval_runs")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	#[sea_orm(column_type = "Text")]
	pub kind: String,
	pub run_id: Uuid,
	pub token_id: Option<i32>,
	#[sea_orm(column_type = "Text", nullable)]
	pub token_label: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub ran_by: Option<String>,
	#[sea_orm(column_type = "Text")]
	pub prompt_version: String,
	pub tickets: i32,
	#[sea_orm(column_type = "Double")]
	pub score: f64,
	#[sea_orm(column_type = "Text", nullable)]
	pub baseline_version: Option<String>,
	#[sea_orm(column_type = "Double", nullable)]
	pub baseline_score: Option<f64>,
	pub passed: bool,
	#[sea_orm(column_type = "Text", nullable)]
	pub results_url: Option<String>,
	pub summary: Json,
	pub created_at: DateTimeWithTimeZone
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
