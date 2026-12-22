use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::SupportReviewSource,
	support_agent_turns,
	support_reviews,
	support_settings_history,
	support_tickets
};
use rand::random_range;
use sea_orm::{
	ColumnTrait,
	Condition,
	ConnectionTrait,
	DbBackend,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QueryOrder,
	Set,
	Statement
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::settings::{AgentCanary, SupportAgentSettings}
};

pub(in crate::api) const FULL_DAYS: i64 = 7;
const SAMPLE_PERCENT: u32 = 10;
const SEND: &str = "send";
const GLOBAL_MODE_KEY: &str = "support_agent.mode";

const THUMBS_DOWN_SQL: &str =
	"INSERT INTO support_reviews (id, ticket_id, source, created_at) SELECT \
	 gen_random_uuid(), t.id, 'thumbs_down', now() FROM support_tickets t WHERE \
	 t.rating = -1 AND t.updated_at > now() - interval '30 days' AND (SELECT \
	 e.data->>'reason' FROM support_events e WHERE e.ticket_id = t.id AND e.kind = \
	 'status' AND e.data->>'to' = 'resolved' ORDER BY e.id DESC LIMIT 1) = 'agent' AND \
	 NOT EXISTS (SELECT 1 FROM support_reviews r WHERE r.ticket_id = t.id AND r.source \
	 = 'thumbs_down')";

const REOPEN_SQL: &str =
	"INSERT INTO support_reviews (id, ticket_id, source, created_at) SELECT \
	 gen_random_uuid(), x.ticket_id, 'reopen', now() FROM (SELECT DISTINCT e.ticket_id \
	 FROM support_events e WHERE e.kind = 'status' AND e.data->>'from' = 'resolved' AND \
	 e.data->>'to' = 'open' AND e.created_at > now() - interval '30 days' AND (SELECT \
	 r.data->>'reason' FROM support_events r WHERE r.ticket_id = e.ticket_id AND r.kind \
	 = 'status' AND r.data->>'to' = 'resolved' AND r.id < e.id ORDER BY r.id DESC LIMIT \
	 1) = 'agent' AND NOT EXISTS (SELECT 1 FROM support_reviews v WHERE v.ticket_id = \
	 e.ticket_id AND v.source = 'reopen' AND v.created_at >= e.created_at)) x";

fn category_key(category: &str) -> String {
	format!("support_agent.category_modes.{category}")
}

fn set_mode(value: Option<Value>) -> Option<Value> {
	value.filter(|mode| !mode.is_null())
}

fn sends(own: Option<&Value>, global: Option<&Value>) -> bool {
	own.or(global).is_some_and(|mode| *mode == json!(SEND))
}

async fn send_starts(
	db: &impl ConnectionTrait,
	category: &str
) -> Result<Vec<DateTime<FixedOffset>>, DbErr> {
	let own_key = category_key(category);
	let rows = SupportSettingsHistory::find()
		.filter(
			Condition::any()
				.add(support_settings_history::Column::Key.eq(own_key.as_str()))
				.add(support_settings_history::Column::Key.eq(GLOBAL_MODE_KEY))
		)
		.order_by_asc(support_settings_history::Column::CreatedAt)
		.order_by_asc(support_settings_history::Column::Id)
		.all(db)
		.await?;
	let before = |key: &str| {
		rows.iter()
			.find(|row| row.key == key)
			.and_then(|row| set_mode(row.before.clone()))
	};
	let mut own = before(&own_key);
	let mut global = before(GLOBAL_MODE_KEY);
	let mut sending = sends(own.as_ref(), global.as_ref());
	let mut starts = Vec::new();
	for row in rows {
		if row.key == GLOBAL_MODE_KEY {
			global = set_mode(row.after);
		} else {
			own = set_mode(row.after);
		}
		let now_sending = sends(own.as_ref(), global.as_ref());
		if now_sending && !sending {
			starts.push(row.created_at);
		}
		sending = now_sending;
	}
	Ok(starts)
}

pub(in crate::api) async fn first_send_at(
	db: &impl ConnectionTrait,
	category: &str
) -> Result<Option<DateTime<FixedOffset>>, DbErr> {
	Ok(send_starts(db, category).await?.first().copied())
}

pub(in crate::api) async fn last_send_at(
	db: &impl ConnectionTrait,
	category: &str
) -> Result<Option<DateTime<FixedOffset>>, DbErr> {
	Ok(send_starts(db, category).await?.last().copied())
}

pub(in crate::api) fn full_until(first: DateTime<FixedOffset>) -> DateTime<FixedOffset> {
	first + TimeDelta::days(FULL_DAYS)
}

fn sampled(full: bool, roll: u32) -> bool { full || roll < SAMPLE_PERCENT }

fn review(
	ticket_id: Uuid,
	source: SupportReviewSource,
	now: DateTime<FixedOffset>
) -> support_reviews::ActiveModel {
	support_reviews::ActiveModel {
		id: Set(Uuid::now_v7()),
		ticket_id: Set(ticket_id),
		message_id: Set(None),
		source: Set(source),
		flag_kind: Set(None),
		note: Set(None),
		created_by: Set(None),
		verdict: Set(None),
		fix_note: Set(None),
		reviewed_by: Set(None),
		created_at: Set(now),
		reviewed_at: Set(None)
	}
}

async fn review_canary(
	db: &impl ConnectionTrait,
	canary: &AgentCanary,
	ticket_id: Uuid,
	now: DateTime<FixedOffset>
) -> Result<bool, DbErr> {
	let worked = SupportAgentTurns::find()
		.filter(support_agent_turns::Column::TicketId.eq(ticket_id))
		.filter(support_agent_turns::Column::CanaryId.eq(canary.id))
		.count(db)
		.await?;
	if worked == 0 {
		return Ok(false);
	}
	let queued = SupportReviews::find()
		.filter(support_reviews::Column::TicketId.eq(ticket_id))
		.filter(support_reviews::Column::Source.eq(SupportReviewSource::Canary))
		.filter(support_reviews::Column::CreatedAt.gte(canary.started_at.fixed_offset()))
		.count(db)
		.await?;
	if queued == 0 {
		SupportReviews::insert(review(ticket_id, SupportReviewSource::Canary, now))
			.exec_without_returning(db)
			.await?;
	}
	Ok(true)
}

pub(in crate::api) async fn sample_resolved(
	db: &impl ConnectionTrait,
	agent: &SupportAgentSettings,
	ticket: &support_tickets::Model
) -> Result<(), DbErr> {
	let now = Utc::now().fixed_offset();
	if let Some(canary) = &agent.canary
		&& review_canary(db, canary, ticket.id, now).await?
	{
		return Ok(());
	}
	let full = match &ticket.category {
		Some(category) => first_send_at(db, category)
			.await?
			.is_some_and(|first| now < full_until(first)),
		None => false
	};
	if !sampled(full, random_range(0..100)) {
		return Ok(());
	}
	let open = SupportReviews::find()
		.filter(support_reviews::Column::TicketId.eq(ticket.id))
		.filter(support_reviews::Column::Source.eq(SupportReviewSource::Sample))
		.filter(support_reviews::Column::Verdict.is_null())
		.count(db)
		.await?;
	if open > 0 {
		return Ok(());
	}
	SupportReviews::insert(review(ticket.id, SupportReviewSource::Sample, now))
		.exec_without_returning(db)
		.await?;
	Ok(())
}

pub(in crate::api) async fn sweep(state: &ApiState) -> Result<(), DbErr> {
	let db = &state.database;
	for sql in [THUMBS_DOWN_SQL, REOPEN_SQL] {
		db.execute(Statement::from_string(DbBackend::Postgres, sql))
			.await?;
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::sampled;

	#[test]
	fn the_first_week_reviews_everything_then_one_in_ten() {
		assert!(sampled(true, 99));
		assert!(sampled(false, 9));
		assert!(!sampled(false, 10));
	}
}
