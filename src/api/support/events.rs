use chrono::Utc;
use entities::{prelude::*, support_events};
use sea_orm::{ConnectionTrait, DbErr, EntityTrait, Set};
use serde_json::Value;
use uuid::Uuid;

use crate::api::mcp::audit;

pub(super) async fn write(
	db: &impl ConnectionTrait,
	ticket_id: Uuid,
	actor_user_id: Option<i32>,
	kind: &str,
	data: Value
) -> Result<i64, DbErr> {
	let inserted = SupportEvents::insert(support_events::ActiveModel {
		ticket_id: Set(ticket_id),
		actor_user_id: Set(actor_user_id),
		kind: Set(kind.to_owned()),
		data: Set(audit::stamp_event(data)),
		created_at: Set(Utc::now().fixed_offset()),
		..Default::default()
	})
	.exec(db)
	.await?;
	Ok(inserted.last_insert_id)
}
