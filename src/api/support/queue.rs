use std::time::Duration;

use chrono::Utc;
use entities::{
	prelude::*,
	sea_orm_active_enums::SupportChannel,
	support_messages,
	support_queued_messages,
	support_tickets
};
use s3::Bucket;
use sea_orm::{
	ActiveModelTrait,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect,
	Set,
	TransactionTrait,
	sea_query::{Expr, LockBehavior, LockType}
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		support::{
			SupportResult,
			attachments::{self, Claimed, StoredFile},
			choices,
			contacts,
			copy,
			discord::{self, DiscordSource, Fetched, InboundAttachment, Intake, Say},
			encrypted,
			incidents,
			intake::{
				self,
				ClientTicket,
				ContactMessage,
				Context,
				FollowUp,
				Landing,
				TicketDetails
			},
			limits::{self, AltFacts, Refusal},
			messages,
			player::{announce_landed, announce_messages},
			realtime,
			rules,
			settings::SupportSettings,
			sweepers,
			tickets
		},
		v0::websocket::structs::ClientBoundPacket
	},
	utils::encryption::{CipherError, MessageCipher}
};

const SWEEP_INTERVAL: Duration = Duration::from_secs(5);

pub(in crate::api) fn spawn_queue_sweeper(state: ApiState) {
	tokio::spawn(async move {
		let mut interval = tokio::time::interval(SWEEP_INTERVAL);
		loop {
			interval.tick().await;
			if state.support_runtime.cipher().is_err() {
				continue;
			}
			if let Err(error) = sweep(&state).await {
				tracing::warn!(error = %error, "couldn't deliver queued support messages");
			}
		}
	});
}

async fn sweep(state: &ApiState) -> SupportResult<()> {
	let deleted = SupportQueuedMessages::find()
		.filter(support_queued_messages::Column::DeletedAt.is_not_null())
		.all(&state.database)
		.await?;
	if !deleted.is_empty() {
		let keys: Vec<String> = deleted
			.iter()
			.flat_map(|row| stored_keys(&row.attachments))
			.collect();
		let txn = state.database.begin().await?;
		sweepers::queue_purges(&txn, &keys).await?;
		SupportQueuedMessages::delete_many()
			.filter(
				support_queued_messages::Column::Id
					.is_in(deleted.iter().map(|row| row.id))
			)
			.exec(&txn)
			.await?;
		txn.commit().await?;
		purge_files(state, &keys).await;
	}
	let contact_ids: Vec<Uuid> = SupportQueuedMessages::find()
		.select_only()
		.column(support_queued_messages::Column::ContactId)
		.distinct()
		.into_tuple()
		.all(&state.database)
		.await?;
	for contact_id in contact_ids {
		if let Err(error) = deliver_for(state, contact_id).await {
			tracing::warn!(%contact_id, error = %error, "couldn't deliver a queued support message");
		}
	}
	Ok(())
}

async fn purge_files(state: &ApiState, keys: &[String]) {
	if let Err(error) = sweepers::purge(state, keys).await {
		tracing::warn!(error = %error, "couldn't delete queued support files");
	}
}

pub(super) async fn deliver_for(state: &ApiState, contact_id: Uuid) -> SupportResult<()> {
	let cipher = state.support_runtime.cipher()?;
	loop {
		let settings = state.settings.get();
		let txn = state.database.begin().await?;
		let Some(contact) = contacts::lock(&txn, contact_id).await? else {
			return Ok(());
		};
		if limits::message_rate(&txn, contact_id)
			.await?
			.over(&settings.support)
		{
			return Ok(());
		}
		let Some(row) = SupportQueuedMessages::find()
			.filter(support_queued_messages::Column::ContactId.eq(contact_id))
			.filter(support_queued_messages::Column::DeletedAt.is_null())
			.order_by_asc(support_queued_messages::Column::Id)
			.lock_with_behavior(LockType::Update, LockBehavior::SkipLocked)
			.one(&txn)
			.await?
		else {
			return Ok(());
		};
		let user = match contact.user_id {
			Some(user_id) => User::find_by_id(user_id).one(&txn).await?,
			None => None
		};
		SupportQueuedMessages::delete_by_id(row.id)
			.exec(&txn)
			.await?;
		let files = QueuedFiles::read(cipher, &row.attachments)?;
		let keys = files.keys();
		let Some(destination) = destination(&txn, cipher, &row).await? else {
			sweepers::queue_purges(&txn, &keys).await?;
			txn.commit().await?;
			purge_files(state, &keys).await;
			continue;
		};
		let ticket = match &destination {
			Destination::Ticket(ticket) => Some(ticket),
			_ => None
		};
		let content = cipher.decrypt(&row.content)?;
		let alt = (row.channel == SupportChannel::Discord).then(|| AltFacts {
			guild_joined_at: contact
				.guild_joined_at
				.map(|joined| joined.with_timezone(&Utc))
		});
		let context = Context {
			cipher,
			settings: &settings.support,
			agent: &settings.support_agent,
			contact: &contact,
			user: user.as_ref(),
			alt
		};
		let message = ContactMessage {
			content: &content,
			attachments: files.count(),
			author_user_id: user.as_ref().map(|user| user.id),
			channel: row.channel,
			discord_message_id: row.discord_message_id.clone(),
			idempotency_key: row.idempotency_key.clone(),
			queued_at: Some(row.created_at),
			created_at: None
		};
		let discord_user_id = contact.discord_user_id.clone();
		let target = Target {
			row: &row,
			discord_user_id: discord_user_id.as_deref()
		};
		if let Some(ticket) = ticket
			&& row.channel == SupportChannel::Discord
			&& intake::holds_for_choice(&txn, contact.id, ticket, &content, files.count())
				.await?
		{
			let mut held = choices::hold(&txn, &context, ticket, message).await?;
			carry_queued(&txn, &mut held.message, &row).await?;
			let attached = attach_files(
				&txn,
				state,
				cipher,
				&settings.support,
				&target,
				&held.message,
				files
			)
			.await?;
			sweepers::queue_purges(&txn, &attached.cleanup).await?;
			txn.commit().await?;
			purge_files(state, &attached.cleanup).await;
			state.support_runtime.stream().wake();
			continue;
		}
		let original = ticket.cloned();
		let mut landing = match destination {
			Destination::Ticket(ticket) =>
				intake::land(&txn, &context, ticket, message).await?,
			Destination::NewDiscord => intake::open_new(&txn, &context, message).await?,
			Destination::Client(details) => {
				let opened = intake::open_from_client(&txn, &context, ClientTicket {
					details,
					content: &content,
					attachments: files.count(),
					channel: row.channel,
					idempotency_key: row.idempotency_key.clone()
				})
				.await?;
				match opened {
					Ok(opening) => Landing::FollowUp(Box::new(FollowUp {
						previous: None,
						opening,
						lines: Vec::new()
					})),
					Err(refusal) => Landing::Refused(refusal)
				}
			}
		};
		if let Landing::Refused(refusal) = &landing {
			let mut line = None;
			let mut refused = None;
			if row.channel == SupportChannel::Discord {
				if let Some(discord_user_id) = discord_user_id.as_deref() {
					discord::say(
						&txn,
						cipher,
						discord_user_id,
						refusal_say(
							refusal,
							&refusal.discord_text(&settings.support),
							discord_user_id
						)
					)
					.await?;
				}
			} else {
				let text = refusal.game_text(&settings.support);
				if let Some(original) = &original {
					line = Some(
						messages::system_line(&txn, cipher, original.id, &text).await?
					);
				}
				refused = Some((refusal.code(), text));
			}
			sweepers::queue_purges(&txn, &keys).await?;
			txn.commit().await?;
			purge_files(state, &keys).await;
			state.support_runtime.stream().wake();
			if let (Some(line), Some(original)) = (line, &original) {
				state
					.support_runtime
					.staff_events()
					.message(original, &line);
				if let Some(user) = &user {
					announce_messages(state, user, original, vec![line]).await;
				}
			}
			if let (Some((reason, text)), Some(user)) = (refused, &user) {
				realtime::to_player(state, user.minecraft_uuid, || {
					ClientBoundPacket::SupportQueuedMessageRefused {
						queue_id: row.id,
						ticket_id: original.as_ref().map(|original| original.id),
						reason: reason.to_owned(),
						text: text.clone()
					}
				})
				.await;
			}
			continue;
		}
		match &mut landing {
			Landing::Added(added) => carry_queued(&txn, &mut added.message, &row).await?,
			Landing::FollowUp(follow_up) => {
				carry_queued(&txn, &mut follow_up.opening.first, &row).await?;
				match &original {
					Some(original) =>
						retarget_queued(
							&txn,
							contact.id,
							original.id,
							follow_up.opening.ticket.id
						)
						.await?,
					None => bind_to_opened(&txn, &row, follow_up.opening.ticket.id).await?
				}
			}
			Landing::Refused(_) => {}
		}
		match &landing {
			Landing::Added(added) if added.reopened => {
				discord::line(
					&txn,
					cipher,
					&contact,
					&added.ticket,
					&copy::reopened(added.ticket.number),
					json!([])
				)
				.await?;
			}
			Landing::FollowUp(follow_up) => {
				let opening = &follow_up.opening;
				if discord::send_welcome(
					&txn,
					cipher,
					&settings.support,
					opening.mode,
					&contact,
					&opening.ticket,
					&opening.welcome
				)
				.await?
				.is_some()
				{
					incidents::offer_banner(
						&txn,
						cipher,
						&contact,
						&opening.ticket,
						Some(&content)
					)
					.await?;
				}
				if opening.greeting.is_some() {
					discord::line(
						&txn,
						cipher,
						&contact,
						&opening.ticket,
						copy::GREETING_ONLY,
						json!([])
					)
					.await?;
				}
			}
			_ => {}
		}
		let mut cleanup = Vec::new();
		if let Some(message) = landing.message().cloned() {
			let attached = attach_files(
				&txn,
				state,
				cipher,
				&settings.support,
				&target,
				&message,
				files
			)
			.await?;
			landing.add_lines(attached.lines);
			cleanup = attached.cleanup;
		}
		sweepers::queue_purges(&txn, &cleanup).await?;
		txn.commit().await?;
		purge_files(state, &cleanup).await;
		state.support_runtime.stream().wake();
		state.support_runtime.staff_events().landing(&landing);
		if let Some(user) = &user {
			announce_landed(state, user, &landing).await;
		}
		rules::spawn_for_landing(state, &landing);
	}
}

fn refusal_say<'a>(
	refusal: &Refusal,
	text: &'a str,
	discord_user_id: &str
) -> Say<'a> {
	let components = match refusal {
		Refusal::AltAccount | Refusal::AltUnsolved =>
			json!([discord::link_row(discord_user_id)]),
		_ => json!([])
	};
	Say {
		components,
		..Say::text(None, text)
	}
}

enum Destination {
	Ticket(support_tickets::Model),
	NewDiscord,
	Client(TicketDetails)
}

async fn destination(
	db: &impl ConnectionTrait,
	cipher: &MessageCipher,
	row: &support_queued_messages::Model
) -> SupportResult<Option<Destination>> {
	if let Some(ticket_id) = row.ticket_id {
		return Ok(tickets::lock(db, ticket_id)
			.await?
			.map(Destination::Ticket));
	}
	if row.channel != SupportChannel::Discord {
		return Ok(match &row.opening {
			Some(sealed) =>
				Some(Destination::Client(TicketDetails::open(cipher, sealed)?)),
			None => None
		});
	}
	Ok(Some(Destination::NewDiscord))
}

async fn bind_to_opened(
	db: &impl ConnectionTrait,
	row: &support_queued_messages::Model,
	ticket_id: Uuid
) -> Result<(), DbErr> {
	if row.channel != SupportChannel::Discord {
		return Ok(());
	}
	SupportQueuedMessages::update_many()
		.col_expr(support_queued_messages::Column::TicketId, Expr::value(ticket_id))
		.filter(support_queued_messages::Column::ContactId.eq(row.contact_id))
		.filter(support_queued_messages::Column::Channel.eq(SupportChannel::Discord))
		.filter(support_queued_messages::Column::TicketId.is_null())
		.filter(support_queued_messages::Column::OpensTicket.eq(false))
		.filter(support_queued_messages::Column::Id.gt(row.id))
		.exec(db)
		.await?;
	Ok(())
}

async fn carry_queued(
	db: &impl ConnectionTrait,
	message: &mut support_messages::Model,
	row: &support_queued_messages::Model
) -> Result<(), DbErr> {
	if message.queued_at.is_some() && message.edited_at == row.edited_at {
		return Ok(());
	}
	let mut active: support_messages::ActiveModel = message.clone().into();
	active.queued_at = Set(Some(row.created_at));
	active.edited_at = Set(row.edited_at);
	*message = active.update(db).await?;
	Ok(())
}

async fn retarget_queued(
	db: &impl ConnectionTrait,
	contact_id: Uuid,
	from: Uuid,
	to: Uuid
) -> Result<(), DbErr> {
	SupportQueuedMessages::update_many()
		.col_expr(support_queued_messages::Column::TicketId, Expr::value(to))
		.filter(support_queued_messages::Column::ContactId.eq(contact_id))
		.filter(support_queued_messages::Column::TicketId.eq(from))
		.exec(db)
		.await?;
	Ok(())
}

struct Target<'a> {
	row: &'a support_queued_messages::Model,
	discord_user_id: Option<&'a str>
}

struct Attached {
	lines: Vec<support_messages::Model>,
	cleanup: Vec<String>
}

async fn attach_files(
	db: &impl ConnectionTrait,
	state: &ApiState,
	cipher: &MessageCipher,
	settings: &SupportSettings,
	target: &Target<'_>,
	message: &support_messages::Model,
	files: QueuedFiles
) -> SupportResult<Attached> {
	let discord_message_id = target.row.discord_message_id.as_deref();
	let kept = files.count();
	let mut claimed = attachments::attach_stored(
		db,
		settings,
		message,
		discord_message_id,
		files.stored
	)
	.await?;
	claimed.wrong_type = files.wrong_type;
	claimed.missing = files.missing;
	if let (Some(dm_channel_id), Some(discord_user_id), Some(discord_message_id)) = (
		files.discord_channel.as_deref(),
		target.discord_user_id,
		discord_message_id
	) && !files.discord.is_empty()
	{
		let fetched: Vec<Fetched> = files
			.discord
			.into_iter()
			.map(|(file, failed)| {
				if failed {
					Fetched::Failed(file)
				} else {
					Fetched::Reference(file)
				}
			})
			.collect();
		let sent = fetched.len();
		discord::store_files(
			db,
			&state.s3_bucket,
			cipher,
			settings,
			message,
			&DiscordSource {
				discord_user_id,
				dm_channel_id,
				discord_message_id
			},
			Intake {
				fetched,
				sent,
				max: sent
			}
		)
		.await?;
	}
	let mut lines = Vec::new();
	if target.row.channel == SupportChannel::Discord {
		let notes =
			discord_notes(settings, &claimed, kept, &files.too_big, files.too_many);
		if !notes.is_empty()
			&& let Some(discord_user_id) = target.discord_user_id
		{
			discord::say(
				db,
				cipher,
				discord_user_id,
				Say::text(Some(message.ticket_id), &notes.join("\n\n"))
			)
			.await?;
		}
	} else {
		for note in attachments::claim_notes(&claimed, settings) {
			lines
				.push(messages::system_line(db, cipher, message.ticket_id, &note).await?);
		}
	}
	Ok(Attached {
		lines,
		cleanup: claimed.cleanup
	})
}

fn discord_notes(
	settings: &SupportSettings,
	claimed: &Claimed,
	kept: usize,
	too_big: &[String],
	too_many: Option<(usize, usize)>
) -> Vec<String> {
	let mut notes = Vec::new();
	if let Some((sent, max)) = too_many {
		notes.push(copy::too_many_files(sent, max));
	}
	if !claimed.wrong_type.is_empty() {
		notes.push(copy::wrong_types(&claimed.wrong_type, kept));
	}
	for (file, retry_at) in &claimed.over_daily {
		notes.push(copy::daily_bytes(
			attachments::daily_cap(file, settings.limits.daily_ticket_bytes),
			file,
			&copy::discord_time(*retry_at)
		));
	}
	for file in too_big {
		notes.push(copy::reference_too_big(
			attachments::reference_cap(file, &settings.limits),
			file
		));
	}
	notes
}

pub(super) enum Entry {
	Stored(StoredFile),
	Discord {
		file: InboundAttachment,
		dm_channel_id: String,
		failed: bool
	},
	WrongType(String),
	TooBig(String),
	Missing,
	TooMany {
		sent: usize,
		max: usize
	}
}

impl Entry {
	fn seal(&self, cipher: &MessageCipher) -> Value {
		match self {
			Self::Stored(file) => json!({ "stored": file }),
			Self::Discord {
				file,
				dm_channel_id,
				failed
			} => json!({
				"discord": encrypted::seal_queued_file(cipher, file),
				"dm_channel_id": dm_channel_id,
				"failed": failed
			}),
			Self::WrongType(file) => json!({ "wrong_type": file }),
			Self::TooBig(file) => json!({ "too_big": file }),
			Self::Missing => json!({ "missing": true }),
			Self::TooMany { sent, max } =>
				json!({ "too_many": { "sent": sent, "max": max } }),
		}
	}

	fn open(cipher: &MessageCipher, value: &Value) -> Result<Option<Self>, CipherError> {
		let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
		if let Some(file) = value
			.get("stored")
			.cloned()
			.and_then(|file| serde_json::from_value::<StoredFile>(file).ok())
		{
			return Ok(Some(Self::Stored(file)));
		}
		if let Some(file) = value
			.get("discord")
			.cloned()
			.and_then(|file| serde_json::from_value::<InboundAttachment>(file).ok())
		{
			return Ok(Some(Self::Discord {
				file: encrypted::open_queued_file(cipher, file)?,
				dm_channel_id: text("dm_channel_id").unwrap_or_default(),
				failed: value
					.get("failed")
					.and_then(Value::as_bool)
					.unwrap_or(false)
			}));
		}
		if let Some(file) = text("wrong_type") {
			return Ok(Some(Self::WrongType(file)));
		}
		if let Some(file) = text("too_big") {
			return Ok(Some(Self::TooBig(file)));
		}
		if value.get("missing").is_some() {
			return Ok(Some(Self::Missing));
		}
		let count = |key: &str| {
			value
				.get("too_many")
				.and_then(|many| many.get(key))
				.and_then(Value::as_u64)
				.map(|count| count as usize)
		};
		Ok(match (count("sent"), count("max")) {
			(Some(sent), Some(max)) if sent > max => Some(Self::TooMany { sent, max }),
			_ => None
		})
	}
}

pub(super) fn seal_entries(cipher: &MessageCipher, entries: &[Entry]) -> Value {
	Value::Array(entries.iter().map(|entry| entry.seal(cipher)).collect())
}

pub(super) fn entry_keys(entries: &[Entry]) -> Vec<String> {
	entries
		.iter()
		.filter_map(|entry| match entry {
			Entry::Stored(file) => Some(file.s3_key.clone()),
			_ => None
		})
		.collect()
}

pub(super) fn stored_keys(value: &Value) -> Vec<String> {
	value
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(|entry| entry.get("stored")?.get("s3_key")?.as_str())
		.map(str::to_owned)
		.collect()
}

pub(super) async fn discord_entries(
	bucket: &Bucket,
	contact_id: Uuid,
	dm_channel_id: &str,
	intake: Intake
) -> SupportResult<Vec<Entry>> {
	let mut entries = Vec::new();
	let mut stored = Vec::new();
	for fetched in intake.fetched {
		let entry = match fetched {
			Fetched::Stored {
				file,
				prepared,
				kind
			} => {
				let s3_key = match attachments::store_queued(
					bucket, contact_id, &prepared
				)
				.await
				{
					Ok(s3_key) => s3_key,
					Err(error) => {
						attachments::remove_objects(bucket, &stored).await;
						return Err(error);
					}
				};
				stored.push(s3_key.clone());
				Entry::Stored(StoredFile {
					s3_key,
					file_name: file.file_name,
					size_bytes: prepared.bytes.len() as i64,
					content_type: prepared.content_type,
					kind,
					redacted: prepared.redacted,
					redaction_version: None,
					discord_channel_id: Some(dm_channel_id.to_owned()),
					discord_attachment_id: Some(file.id)
				})
			}
			Fetched::Reference(file) => Entry::Discord {
				file,
				dm_channel_id: dm_channel_id.to_owned(),
				failed: false
			},
			// Fetched again once it lands on a ticket, where storing applies the daily cap.
			Fetched::Failed(file) | Fetched::OverDaily(file) => Entry::Discord {
				file,
				dm_channel_id: dm_channel_id.to_owned(),
				failed: true
			},
			Fetched::WrongType(file) => Entry::WrongType(file),
			Fetched::TooBig(file) => Entry::TooBig(file)
		};
		entries.push(entry);
	}
	if intake.sent > intake.max {
		entries.push(Entry::TooMany {
			sent: intake.sent,
			max: intake.max
		});
	}
	Ok(entries)
}

#[derive(Default)]
struct QueuedFiles {
	stored: Vec<StoredFile>,
	discord: Vec<(InboundAttachment, bool)>,
	discord_channel: Option<String>,
	wrong_type: Vec<String>,
	too_big: Vec<String>,
	missing: usize,
	too_many: Option<(usize, usize)>
}

impl QueuedFiles {
	fn read(cipher: &MessageCipher, value: &Value) -> Result<Self, CipherError> {
		let mut files = Self::default();
		for entry in value.as_array().into_iter().flatten() {
			match Entry::open(cipher, entry)? {
				Some(Entry::Stored(file)) => files.stored.push(file),
				Some(Entry::Discord {
					file,
					dm_channel_id,
					failed
				}) => {
					if files.discord_channel.is_none() && !dm_channel_id.is_empty() {
						files.discord_channel = Some(dm_channel_id);
					}
					files.discord.push((file, failed));
				}
				Some(Entry::WrongType(file)) => files.wrong_type.push(file),
				Some(Entry::TooBig(file)) => files.too_big.push(file),
				Some(Entry::Missing) => files.missing += 1,
				Some(Entry::TooMany { sent, max }) => files.too_many = Some((sent, max)),
				None => {}
			}
		}
		Ok(files)
	}

	fn count(&self) -> usize { self.stored.len() + self.discord.len() }

	fn keys(&self) -> Vec<String> {
		self.stored.iter().map(|file| file.s3_key.clone()).collect()
	}
}

#[cfg(test)]
mod tests {
	use entities::sea_orm_active_enums::SupportAttachmentKind;

	use super::{Entry, QueuedFiles, seal_entries, stored_keys};
	use crate::{
		api::support::{attachments::StoredFile, discord::InboundAttachment},
		utils::encryption::MessageCipher
	};

	fn cipher() -> MessageCipher {
		MessageCipher::from_config("a:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=", "a")
			.expect("valid config")
			.expect("keys set")
	}

	#[test]
	fn queued_files_round_trip() {
		let cipher = cipher();
		let stored = StoredFile {
			s3_key: "support/queued/a/b".to_owned(),
			file_name: "latest.log".to_owned(),
			content_type: "text/plain".to_owned(),
			size_bytes: 12,
			kind: SupportAttachmentKind::Log,
			redacted: true,
			redaction_version: None,
			discord_channel_id: Some("9".to_owned()),
			discord_attachment_id: Some("7".to_owned())
		};
		let sealed = seal_entries(&cipher, &[
			Entry::Stored(stored.clone()),
			Entry::Discord {
				file: InboundAttachment {
					id: "8".to_owned(),
					url: "https://cdn.discordapp.com/attachments/1/2/big.log".to_owned(),
					file_name: "big.log".to_owned(),
					size: 30,
					content_type: None
				},
				dm_channel_id: "9".to_owned(),
				failed: true
			},
			Entry::WrongType("mods.zip".to_owned()),
			Entry::TooBig("huge.log".to_owned()),
			Entry::Missing,
			Entry::TooMany { sent: 7, max: 5 }
		]);
		assert!(!sealed.to_string().contains("cdn.discordapp.com"));
		assert_eq!(stored_keys(&sealed), vec!["support/queued/a/b".to_owned()]);
		let files = QueuedFiles::read(&cipher, &sealed).expect("opens");
		assert_eq!(files.stored, vec![stored]);
		assert_eq!(files.discord.len(), 1);
		assert!(files.discord[0].1);
		assert!(
			files.discord[0]
				.0
				.url
				.starts_with("https://cdn.discordapp.com/")
		);
		assert_eq!(files.discord_channel.as_deref(), Some("9"));
		assert_eq!(files.wrong_type, vec!["mods.zip".to_owned()]);
		assert_eq!(files.too_big, vec!["huge.log".to_owned()]);
		assert_eq!(files.missing, 1);
		assert_eq!(files.too_many, Some((7, 5)));
		assert_eq!(files.count(), 2);
	}

	#[test]
	fn a_queued_link_that_cannot_be_opened_is_an_error() {
		let sealed = seal_entries(&cipher(), &[Entry::Discord {
			file: InboundAttachment {
				id: "8".to_owned(),
				url: "https://cdn.discordapp.com/attachments/1/2/a.log".to_owned(),
				file_name: "a.log".to_owned(),
				size: 3,
				content_type: None
			},
			dm_channel_id: "9".to_owned(),
			failed: false
		}]);
		let other = MessageCipher::from_config(
			"b:AQECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
			"b"
		)
		.expect("valid config")
		.expect("keys set");
		assert!(QueuedFiles::read(&other, &sealed).is_err());
	}
}
