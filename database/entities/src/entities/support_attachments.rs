use sea_orm::entity::prelude::*;

use super::sea_orm_active_enums::{SupportAttachmentKind, SupportAttachmentStorage};

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "support_attachments")]
pub struct Model {
	#[sea_orm(primary_key, auto_increment = false)]
	pub id: Uuid,
	pub message_id: i64,
	pub kind: SupportAttachmentKind,
	pub storage: SupportAttachmentStorage,
	#[sea_orm(column_type = "Text", nullable)]
	pub s3_key: Option<String>,
	#[sea_orm(column_type = "Text")]
	pub file_name: String,
	#[sea_orm(column_type = "Text")]
	pub content_type: String,
	pub size_bytes: i64,
	#[sea_orm(column_type = "Text", nullable)]
	pub discord_channel_id: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub discord_message_id: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub discord_attachment_id: Option<String>,
	#[sea_orm(column_type = "Text", nullable)]
	pub discord_url: Option<String>,
	pub discord_url_expires_at: Option<DateTimeWithTimeZone>,
	pub parsed_at: Option<DateTimeWithTimeZone>,
	pub gone_at: Option<DateTimeWithTimeZone>,
	pub redacted: bool,
	#[sea_orm(column_type = "Text", nullable)]
	pub redaction_version: Option<String>,
	pub created_at: DateTimeWithTimeZone
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
	#[sea_orm(
		belongs_to = "super::support_messages::Entity",
		from = "Column::MessageId",
		to = "super::support_messages::Column::Id",
		on_update = "NoAction",
		on_delete = "Cascade"
	)]
	SupportMessages,
	#[sea_orm(has_many = "super::support_requests::Entity")]
	SupportRequests
}

impl Related<super::support_messages::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportMessages.def() }
}

impl Related<super::support_requests::Entity> for Entity {
	fn to() -> RelationDef { Relation::SupportRequests.def() }
}

impl ActiveModelBehavior for ActiveModel {}
