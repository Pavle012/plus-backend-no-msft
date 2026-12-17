use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "issue_overrides")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub issue_id: Uuid,
	#[sea_orm(column_type = "Text", nullable)]
	pub severity: Option<String>,
	pub data_loss_kinds: Option<Vec<String>>,
	#[sea_orm(column_type = "Text", nullable)]
	pub severity_note: Option<String>,
	pub severity_by: Option<i32>,
	pub severity_at: Option<DateTimeWithTimeZone>,
	pub has_repro: Option<bool>,
	pub has_repro_by: Option<i32>,
	pub has_repro_at: Option<DateTimeWithTimeZone>,
	pub regression: Option<bool>,
	pub regression_by: Option<i32>,
	pub regression_at: Option<DateTimeWithTimeZone>,
	pub pinned_at: Option<DateTimeWithTimeZone>,
	pub pinned_by: Option<i32>,
	#[sea_orm(column_type = "Text", nullable)]
	pub pin_note: Option<String>,
	pub manual_band: Option<i16>,
	pub manual_band_by: Option<i32>,
	pub manual_band_at: Option<DateTimeWithTimeZone>,
	#[sea_orm(column_type = "Text", nullable)]
	pub manual_band_note: Option<String>,
	pub updated_at: DateTimeWithTimeZone,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
