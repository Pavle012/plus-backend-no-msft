use std::time::Duration;

use chrono::{DateTime, FixedOffset, TimeDelta, TimeZone, Utc};
use entities::{
	sea_orm_active_enums::SupportChannel,
	support_contacts,
	support_tickets,
	user
};
use schemars::JsonSchema;
use sea_orm::{ConnectionTrait, DbBackend, DbErr, Statement};
use serde::Serialize;
use uuid::Uuid;

use crate::api::support::{
	SupportError,
	contacts::{self, Block},
	copy,
	settings::SupportSettings,
	tickets
};

const DISCORD_EPOCH_MS: i64 = 1_420_070_400_000;

pub(super) enum Refusal {
	Blocked(Block),
	OpenTickets(Vec<support_tickets::Model>),
	NewTicketsPerDay { count: u32, retry_at: DateTime<Utc> },
	Cooldown { retry_at: DateTime<Utc> },
	AltAccount,
	AltUnsolved
}

impl Refusal {
	pub(super) fn code(&self) -> &'static str {
		match self {
			Self::Blocked(_) => "blocked",
			Self::OpenTickets(_) => "open_tickets",
			Self::NewTicketsPerDay { .. } => "new_tickets_per_day",
			Self::Cooldown { .. } => "cooldown",
			Self::AltAccount => "alt_account",
			Self::AltUnsolved => "alt_unsolved"
		}
	}

	pub(super) fn retry_after(&self) -> Option<Duration> {
		match self {
			Self::Blocked(block) => block.retry_after(),
			Self::NewTicketsPerDay { retry_at, .. } | Self::Cooldown { retry_at } =>
				(*retry_at - Utc::now()).to_std().ok(),
			_ => None
		}
	}

	pub(super) fn discord_text(&self, settings: &SupportSettings) -> String {
		match self {
			Self::Blocked(block) => block.message(&settings.privacy_contact),
			Self::OpenTickets(open) => copy::open_tickets_dm(&numbers(open)),
			Self::NewTicketsPerDay { count, retry_at } =>
				copy::new_tickets_per_day(*count, &copy::discord_time(*retry_at)),
			Self::Cooldown { retry_at } => copy::cooldown(&copy::discord_time(*retry_at)),
			Self::AltAccount => copy::ALT_ACCOUNT.to_owned(),
			Self::AltUnsolved => copy::alt_unsolved(settings.alt.discord_only_unsolved)
		}
	}

	pub(super) fn press_text(&self, settings: &SupportSettings) -> String {
		match self {
			Self::AltAccount | Self::AltUnsolved => copy::ALT_PRESS.to_owned(),
			Self::OpenTickets(open) => copy::open_tickets_press(&numbers(open)),
			other => other.discord_text(settings)
		}
	}

	pub(super) fn game_text(&self, settings: &SupportSettings) -> String {
		match self {
			Self::Blocked(block) => block.message(&settings.privacy_contact),
			Self::OpenTickets(open) => copy::open_tickets_in_game(&numbers(open)),
			Self::NewTicketsPerDay { count, retry_at } =>
				copy::new_tickets_per_day(*count, &copy::plain_time(*retry_at)),
			Self::Cooldown { retry_at } => copy::cooldown(&copy::plain_time(*retry_at)),
			Self::AltAccount => copy::ALT_ACCOUNT.to_owned(),
			Self::AltUnsolved => copy::alt_unsolved(settings.alt.discord_only_unsolved)
		}
	}

	pub(super) fn into_game_error(self, settings: &SupportSettings) -> SupportError {
		let message = self.game_text(settings);
		let code = self.code();
		let retry_after = self.retry_after();
		match self {
			Self::OpenTickets(_) => SupportError::conflict(code, message),
			Self::Blocked(_) => SupportError::refused(code, message, retry_after),
			_ => SupportError::refused(code, message, retry_after)
		}
	}
}

fn numbers(tickets: &[support_tickets::Model]) -> Vec<i64> {
	tickets.iter().map(|ticket| ticket.number).collect()
}

#[derive(Clone, Copy, Default)]
pub(super) struct AltFacts {
	pub(super) guild_joined_at: Option<DateTime<Utc>>
}

#[derive(Clone, Copy)]
pub(super) struct NewTicketCheck {
	pub(super) follow_up: bool,
	pub(super) open_cap: bool,
	pub(super) alt: Option<AltFacts>
}

pub(super) async fn check_new_ticket(
	db: &impl ConnectionTrait,
	settings: &SupportSettings,
	contact: &support_contacts::Model,
	user: Option<&user::Model>,
	check: NewTicketCheck
) -> Result<Option<Refusal>, DbErr> {
	if let Some(block) = contacts::block_of(contact, user) {
		return Ok(Some(Block::into_refusal(block)));
	}
	let limits = &settings.limits;
	let unsolved = tickets::unsolved_of(db, contact.id).await?;
	if check.open_cap && unsolved.len() >= limits.open_tickets as usize {
		return Ok(Some(Refusal::OpenTickets(unsolved)));
	}
	if user.is_none()
		&& let Some(discord_user_id) = contact.discord_user_id.as_deref()
	{
		if !account_old_enough(discord_user_id, settings)
			|| check
				.alt
				.is_some_and(|facts| !member_long_enough(facts, settings))
		{
			return Ok(Some(Refusal::AltAccount));
		}
		if unsolved.len() >= settings.alt.discord_only_unsolved as usize {
			return Ok(Some(Refusal::AltUnsolved));
		}
	}

	let now = Utc::now();
	if let Some(refusal) = per_day(db, settings, contact.id, now).await? {
		return Ok(Some(refusal));
	}

	if !check.follow_up
		&& let Some(retry_at) = cooldown_until(db, settings, contact.id, now).await?
		&& retry_at > now
	{
		return Ok(Some(Refusal::Cooldown { retry_at }));
	}
	Ok(None)
}

async fn per_day(
	db: &impl ConnectionTrait,
	settings: &SupportSettings,
	contact_id: Uuid,
	at: DateTime<Utc>
) -> Result<Option<Refusal>, DbErr> {
	let limit = settings.limits.new_tickets_per_day as usize;
	let recent: Vec<_> = tickets::created_since(db, contact_id, at - TimeDelta::days(1))
		.await?
		.into_iter()
		.filter(|ticket| ticket.source != SupportChannel::Panel)
		.filter(|ticket| ticket.created_at.with_timezone(&Utc) <= at)
		.collect();
	if recent.len() < limit {
		return Ok(None);
	}
	let oldest = recent[recent.len() - limit].created_at.with_timezone(&Utc);
	Ok(Some(Refusal::NewTicketsPerDay {
		count: settings.limits.new_tickets_per_day,
		retry_at: oldest + TimeDelta::days(1)
	}))
}

async fn cooldown_until(
	db: &impl ConnectionTrait,
	settings: &SupportSettings,
	contact_id: Uuid,
	at: DateTime<Utc>
) -> Result<Option<DateTime<Utc>>, DbErr> {
	let row = db
		.query_one(Statement::from_sql_and_values(
			DbBackend::Postgres,
			LAST_CLOSE,
			[contact_id.into(), at.fixed_offset().into()]
		))
		.await?;
	let closed_at = match row {
		Some(row) => row.try_get::<Option<DateTime<FixedOffset>>>("", "closed_at")?,
		None => None
	};
	Ok(closed_at.map(|closed_at| {
		closed_at.with_timezone(&Utc)
			+ TimeDelta::seconds(settings.limits.cooldown_secs as i64)
	}))
}

const LAST_CLOSE: &str = "SELECT t.closed_at FROM support_tickets t
	WHERE t.contact_id = $1 AND t.closed_at IS NOT NULL AND t.closed_at <= $2
	ORDER BY t.closed_at DESC LIMIT 1";

pub(super) async fn replay(
	db: &impl ConnectionTrait,
	settings: &SupportSettings,
	contact: &support_contacts::Model,
	user: Option<&user::Model>,
	code: &str,
	at: DateTime<Utc>
) -> Result<Option<Refusal>, DbErr> {
	Ok(match code {
		"blocked" => contacts::block_of(contact, user).map(Refusal::Blocked),
		"open_tickets" => {
			let unsolved = tickets::unsolved_of(db, contact.id).await?;
			(!unsolved.is_empty()).then_some(Refusal::OpenTickets(unsolved))
		}
		"new_tickets_per_day" => per_day(db, settings, contact.id, at).await?,
		"cooldown" => cooldown_until(db, settings, contact.id, at)
			.await?
			.map(|retry_at| Refusal::Cooldown { retry_at }),
		"alt_account" => Some(Refusal::AltAccount),
		"alt_unsolved" => Some(Refusal::AltUnsolved),
		_ => None
	})
}

impl Block {
	fn into_refusal(self) -> Refusal { Refusal::Blocked(self) }
}

pub(super) fn discord_account_created(discord_user_id: &str) -> Option<DateTime<Utc>> {
	let snowflake: i64 = discord_user_id.parse().ok()?;
	Utc.timestamp_millis_opt((snowflake >> 22) + DISCORD_EPOCH_MS)
		.single()
}

fn account_old_enough(discord_user_id: &str, settings: &SupportSettings) -> bool {
	discord_account_created(discord_user_id).is_some_and(|created| {
		Utc::now() - created
			>= TimeDelta::days(i64::from(settings.alt.min_account_age_days))
	})
}

fn member_long_enough(facts: AltFacts, settings: &SupportSettings) -> bool {
	facts.guild_joined_at.is_some_and(|joined| {
		Utc::now() - joined >= TimeDelta::days(i64::from(settings.alt.min_member_days))
	})
}

#[derive(Debug, Clone, Copy)]
pub(super) struct MessageRate {
	pub(super) last_minute: u64,
	pub(super) last_hour: u64,
	pub(super) minute_frees_at: Option<DateTime<Utc>>,
	pub(super) hour_frees_at: Option<DateTime<Utc>>
}

impl MessageRate {
	pub(super) fn over(&self, settings: &SupportSettings) -> bool {
		self.last_minute >= u64::from(settings.limits.messages_per_minute)
			|| self.last_hour >= u64::from(settings.limits.messages_per_hour)
	}
}

pub(super) async fn message_rate(
	db: &impl ConnectionTrait,
	contact_id: Uuid
) -> Result<MessageRate, DbErr> {
	let row = db
		.query_one(Statement::from_sql_and_values(
			DbBackend::Postgres,
			"SELECT count(*) FILTER (WHERE m.created_at > now() - interval '1 minute') \
			 AS last_minute, count(*) AS last_hour, min(m.created_at) FILTER (WHERE \
			 m.created_at > now() - interval '1 minute') AS minute_oldest, \
			 min(m.created_at) AS hour_oldest FROM support_messages m JOIN \
			 support_tickets t ON t.id = m.ticket_id WHERE t.contact_id = $1 AND \
			 m.author_kind = 'contact' AND m.created_at > now() - interval '1 hour'",
			[contact_id.into()]
		))
		.await?;
	let (last_minute, last_hour, minute_oldest, hour_oldest) = match row {
		Some(row) => (
			row.try_get::<i64>("", "last_minute")?,
			row.try_get::<i64>("", "last_hour")?,
			row.try_get::<Option<DateTime<FixedOffset>>>("", "minute_oldest")?,
			row.try_get::<Option<DateTime<FixedOffset>>>("", "hour_oldest")?
		),
		None => (0, 0, None, None)
	};
	Ok(MessageRate {
		last_minute: last_minute.max(0) as u64,
		last_hour: last_hour.max(0) as u64,
		minute_frees_at: minute_oldest
			.map(|at| at.with_timezone(&Utc) + TimeDelta::minutes(1)),
		hour_frees_at: hour_oldest.map(|at| at.with_timezone(&Utc) + TimeDelta::hours(1))
	})
}

pub(super) async fn rate_frees_at(
	db: &impl ConnectionTrait,
	contact_id: Uuid,
	settings: &SupportSettings
) -> Result<DateTime<Utc>, DbErr> {
	let rows = db
		.query_all(Statement::from_sql_and_values(
			DbBackend::Postgres,
			"SELECT m.created_at FROM support_messages m JOIN support_tickets t ON t.id \
			 = m.ticket_id WHERE t.contact_id = $1 AND m.author_kind = 'contact' AND \
			 m.created_at > now() - interval '1 hour' ORDER BY m.created_at DESC",
			[contact_id.into()]
		))
		.await?;
	let times: Vec<DateTime<Utc>> = rows
		.iter()
		.filter_map(|row| row.try_get::<DateTime<FixedOffset>>("", "created_at").ok())
		.map(|at| at.with_timezone(&Utc))
		.collect();
	let now = Utc::now();
	let mut frees = now;
	let per_minute = settings.limits.messages_per_minute as usize;
	if per_minute > 0 && times.len() >= per_minute {
		frees = frees.max(times[per_minute - 1] + TimeDelta::minutes(1));
	}
	let per_hour = settings.limits.messages_per_hour as usize;
	if per_hour > 0 && times.len() >= per_hour {
		frees = frees.max(times[per_hour - 1] + TimeDelta::hours(1));
	}
	Ok(frees)
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct LimitState {
	pub(super) used: u64,
	pub(super) max: u64,
	pub(super) resets_at: Option<DateTime<Utc>>
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct LimitsView {
	pub(super) open_tickets: LimitState,
	pub(super) new_tickets_per_day: LimitState,
	pub(super) cooldown_until: Option<DateTime<Utc>>,
	pub(super) messages_per_minute: LimitState,
	pub(super) messages_per_hour: LimitState,
	pub(super) queued: LimitState,
	pub(super) max_message_chars: usize,
	pub(super) attachments_per_message: usize,
	pub(super) max_file_bytes: u64,
	pub(super) daily_ticket_bytes: u64,
	pub(super) blocked: bool,
	pub(super) blocked_until: Option<DateTime<Utc>>,
	pub(super) privacy_contact: Option<String>
}

pub(super) async fn view(
	db: &impl ConnectionTrait,
	settings: &SupportSettings,
	contact: &support_contacts::Model,
	user: Option<&user::Model>,
	queued: u64
) -> Result<LimitsView, DbErr> {
	let limits = &settings.limits;
	let now = Utc::now();
	let unsolved = tickets::count_unsolved(db, contact.id).await?;
	let recent: Vec<_> = tickets::created_since(db, contact.id, now - TimeDelta::days(1))
		.await?
		.into_iter()
		.filter(|ticket| ticket.source != SupportChannel::Panel)
		.collect();
	let cooldown_until = cooldown_until(db, settings, contact.id, now)
		.await?
		.filter(|until| *until > now);
	let rate = message_rate(db, contact.id).await?;
	let block = contacts::block_of(contact, user);
	Ok(LimitsView {
		open_tickets: LimitState {
			used: unsolved,
			max: u64::from(limits.open_tickets),
			resets_at: None
		},
		new_tickets_per_day: LimitState {
			used: recent.len() as u64,
			max: u64::from(limits.new_tickets_per_day),
			resets_at: recent
				.first()
				.map(|ticket| ticket.created_at.with_timezone(&Utc) + TimeDelta::days(1))
		},
		cooldown_until,
		messages_per_minute: LimitState {
			used: rate.last_minute,
			max: u64::from(limits.messages_per_minute),
			resets_at: rate.minute_frees_at
		},
		messages_per_hour: LimitState {
			used: rate.last_hour,
			max: u64::from(limits.messages_per_hour),
			resets_at: rate.hour_frees_at
		},
		queued: LimitState {
			used: queued,
			max: u64::from(settings.queue.max_per_contact),
			resets_at: None
		},
		max_message_chars: limits.max_message_chars,
		attachments_per_message: limits.attachments_per_message,
		max_file_bytes: limits.max_stored_file_bytes,
		daily_ticket_bytes: limits.daily_ticket_bytes,
		blocked: block.is_some(),
		blocked_until: match block {
			Some(Block::Until(until)) => Some(until),
			_ => None
		},
		privacy_contact: Some(settings.privacy_contact.trim())
			.filter(|contact| !contact.is_empty())
			.map(str::to_owned)
	})
}

#[cfg(test)]
mod tests {
	use super::discord_account_created;

	#[test]
	fn account_age_comes_from_the_snowflake() {
		let created =
			discord_account_created("175928847299117063").expect("valid snowflake");
		assert_eq!(created.timestamp_millis(), 1_462_015_105_796);
		assert!(discord_account_created("not a number").is_none());
	}
}
