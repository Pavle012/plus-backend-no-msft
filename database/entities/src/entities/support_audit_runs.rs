use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_audit_runs")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	#[sea_orm(column_type = "Text", nullable)]
	pub batch_id: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub organization: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub key_ref: Option<String>,
	#[sea_orm(column_type = "Text")]
	pub model: String,
	#[sea_orm(column_type = "Text")]
	pub status: String,
	pub ticket_ids: Vec<Uuid>,
	pub retry_ticket_ids: Vec<Uuid>,
	pub requests: i32,
	pub findings: i32,
	#[sea_orm(column_type = "Text", nullable)]
	pub error: Option<String>,
	pub created_at: DateTimeWithTimeZone,
	pub ended_at: Option<DateTimeWithTimeZone>
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
