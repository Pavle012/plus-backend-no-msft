use sea_orm::entity::prelude::*;

use super::sea_orm_active_enums::SupportAttachmentKind;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_uploads")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	pub contact_id: Uuid,
	pub kind: SupportAttachmentKind,
	#[sea_orm(column_type = "Text")]
	pub file_name: String,
	#[sea_orm(column_type = "Text")]
	pub content_type: String,
	pub size_bytes: i64,
	#[sea_orm(column_type = "Text", nullable)]
	pub redaction_version: Option<String>,
	#[sea_orm(column_type = "Text")]
	pub s3_key: String,
	pub created_at: DateTimeWithTimeZone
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
