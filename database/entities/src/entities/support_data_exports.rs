use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_data_exports")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	pub contact_id: Uuid,
	pub requested_by: Option<i32>,
	#[sea_orm(column_type = "Text")]
	pub reason: String,
	#[sea_orm(column_type = "Text")]
	pub status: String,
	#[sea_orm(column_type = "Text", nullable)]
	pub s3_key: Option<String>,
	pub size_bytes: Option<i64>,
	pub created_at: DateTimeWithTimeZone,
	pub ready_at: Option<DateTimeWithTimeZone>,
	pub expires_at: Option<DateTimeWithTimeZone>,
	pub downloaded_at: Option<DateTimeWithTimeZone>,
	pub downloaded_by: Option<i32>,
	#[sea_orm(column_type = "Text", nullable)]
	pub failure_reason: Option<String>
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::support_contacts::Entity",
		from = "Column::ContactId",
		to = "super::support_contacts::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	SupportContacts
}

impl Related<super::support_contacts::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportContacts.def() }
}

impl ActiveModelBehavior for ActiveModel {}
