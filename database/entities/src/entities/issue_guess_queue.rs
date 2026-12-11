use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "issue_guess_queue")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub issue_id: Uuid,
	pub due_at: Option<DateTimeWithTimeZone>,
	#[sea_orm(column_type = "Text", nullable)]
	pub reason: Option<String>,
	pub attempts: i16,
	pub run_id: Option<Uuid>,
	#[sea_orm(column_type = "Text", nullable)]
	pub input_hash: Option<String>,
	pub ticket_guess_at: Option<DateTimeWithTimeZone>,
	pub updated_at: DateTimeWithTimeZone,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
