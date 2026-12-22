use std::{collections::HashSet, sync::LazyLock, time::Duration};

use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAttachmentKind, SupportAuthorKind},
	support_attachments,
	support_messages
};
use regex::Regex;
use reqwest::{Client, ClientBuilder, Url, redirect::Policy};
use sea_orm::{
	ColumnTrait,
	EntityTrait,
	QueryFilter,
	QuerySelect,
	QueryTrait,
	TransactionTrait
};
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::{
		SupportResult,
		attachments::{self, StoredFile},
		logs::{self, LogKind}
	}
};

const API_HOST: &str = "api.mclo.gs";
const MAX_LINKS: usize = 3;
const TIMEOUT: Duration = Duration::from_secs(10);
/// Links are fetched one after another; each gets its fetch timeout plus slack for
/// storage and the db.
pub(in crate::api) const IMPORT_PER_LINK: Duration =
	Duration::from_secs(TIMEOUT.as_secs() + 3);

static LINK: LazyLock<Option<Regex>> = LazyLock::new(|| {
	Regex::new(r"(?i:(https?://)?(?:www\.)?mclo\.gs)/([A-Za-z0-9]+)").ok()
});

static CLIENT: LazyLock<Option<Client>> =
	LazyLock::new(|| builder().https_only(true).build().ok());

fn builder() -> ClientBuilder {
	ClientBuilder::new()
		.redirect(Policy::none())
		.no_gzip()
		.no_deflate()
		.no_brotli()
		.no_zstd()
		.timeout(TIMEOUT)
}

/// mclo.gs ids are alphanumeric, 7 characters by default.
pub(in crate::api) fn ids(text: &str) -> Vec<String> {
	let Some(link) = LINK.as_ref() else {
		return Vec::new();
	};
	let mut ids = Vec::new();
	for found in link.captures_iter(text) {
		let (Some(whole), Some(id)) = (found.get(0), found.get(2)) else {
			continue;
		};
		let before = text[..whole.start()].chars().next_back();
		let after = text[id.end()..].chars().next();
		let joined = |c: Option<char>, also: &str| {
			c.is_some_and(|c| c.is_alphanumeric() || also.contains(c))
		};
		// A scheme already marks where the link starts.
		let glued = found.get(1).is_none() && joined(before, ".-_@/");
		if glued || joined(after, "-_") || !(5..=12).contains(&id.len())
		{
			continue;
		}
		if !ids.iter().any(|seen| seen == id.as_str()) {
			ids.push(id.as_str().to_owned());
		}
		if ids.len() == MAX_LINKS {
			break;
		}
	}
	ids
}

pub(in crate::api) fn file_name(id: &str) -> String { format!("mclogs-{id}.log") }

fn allowed(url: &Url) -> bool {
	url.scheme() == "https" && url.host_str() == Some(API_HOST) && url.port().is_none()
}

#[derive(Debug, thiserror::Error)]
enum FetchError {
	#[error("not an api.mclo.gs link")]
	Host,
	#[error("the log is over the cap")]
	TooBig,
	#[error("mclo.gs answered {0}")]
	Status(u16),
	#[error(transparent)]
	Http(reqwest::Error)
}

impl From<reqwest::Error> for FetchError {
	fn from(error: reqwest::Error) -> Self { Self::Http(error.without_url()) }
}

async fn download(client: &Client, url: Url, cap: u64) -> Result<Vec<u8>, FetchError> {
	let mut response = client.get(url).send().await?;
	if !response.status().is_success() {
		return Err(FetchError::Status(response.status().as_u16()));
	}
	if response.content_length().is_some_and(|length| length > cap) {
		return Err(FetchError::TooBig);
	}
	let mut bytes = Vec::new();
	while let Some(chunk) = response.chunk().await? {
		if (bytes.len() + chunk.len()) as u64 > cap {
			return Err(FetchError::TooBig);
		}
		bytes.extend_from_slice(&chunk);
	}
	Ok(bytes)
}

async fn fetch(id: &str, cap: u64) -> Result<Vec<u8>, FetchError> {
	let url = Url::parse(&format!("https://{API_HOST}/1/raw/{id}"))
		.map_err(|_| FetchError::Host)?;
	if !allowed(&url) {
		return Err(FetchError::Host);
	}
	let client = CLIENT.as_ref().ok_or(FetchError::Host)?;
	download(client, url, cap).await
}

/// Fetches the mclo.gs logs a player linked and attaches them to the message,
/// so they go through the same log intake as uploaded files. Failures stay in
/// the server log; the link is still there as text.
pub(super) async fn attach(state: &ApiState, ticket_id: Uuid, message_id: i64) {
	if let Err(error) = attach_links(state, ticket_id, message_id).await {
		tracing::warn!(error = %error, "couldn't attach mclo.gs logs");
	}
}

async fn attach_links(
	state: &ApiState,
	ticket_id: Uuid,
	message_id: i64
) -> SupportResult<()> {
	let db = &state.database;
	let Some(message) = SupportMessages::find_by_id(message_id).one(db).await? else {
		return Ok(());
	};
	if message.ticket_id != ticket_id
		|| message.author_kind != SupportAuthorKind::Contact
		|| message.internal
		|| message.deleted_at.is_some()
	{
		return Ok(());
	}
	let cipher = state.support_runtime.cipher()?;
	let ids = ids(&cipher.decrypt(&message.content)?);
	if ids.is_empty() {
		return Ok(());
	}
	let names: Vec<String> = ids.iter().map(|id| file_name(id)).collect();
	let messages = SupportMessages::find()
		.select_only()
		.column(support_messages::Column::Id)
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.into_query();
	let seen: HashSet<String> = SupportAttachments::find()
		.select_only()
		.column(support_attachments::Column::FileName)
		.filter(support_attachments::Column::MessageId.in_subquery(messages))
		.filter(support_attachments::Column::FileName.is_in(names))
		.into_tuple::<String>()
		.all(db)
		.await?
		.into_iter()
		.collect();
	let all = state.settings.get();
	let settings = &all.support;
	let mut files = Vec::new();
	for id in ids {
		let name = file_name(&id);
		if seen.contains(&name) {
			continue;
		}
		let bytes = match fetch(&id, settings.limits.max_stored_file_bytes).await {
			Ok(bytes) => bytes,
			Err(error) => {
				tracing::info!(error = %error, id = %id, "couldn't fetch an mclo.gs log");
				continue;
			}
		};
		let prepared = match attachments::prepare(bytes, &name).await {
			Ok(Some(prepared)) => prepared,
			Ok(None) => {
				tracing::info!(id = %id, "an mclo.gs log wasn't text");
				continue;
			}
			Err(error) => {
				attachments::remove_objects(&state.s3_bucket, &stored_keys(&files)).await;
				return Err(error);
			}
		};
		let lower = String::from_utf8_lossy(&prepared.bytes).to_ascii_lowercase();
		let kind = match logs::kind_of(&lower, &name) {
			Some(LogKind::CrashReport | LogKind::HsErr) =>
				SupportAttachmentKind::CrashReport,
			_ => SupportAttachmentKind::Log
		};
		let key = attachments::stored_key(ticket_id, Uuid::now_v7());
		if let Err(error) = state
			.s3_bucket
			.put_object_with_content_type(&key, &prepared.bytes, &prepared.content_type)
			.await
		{
			attachments::remove_objects(&state.s3_bucket, &stored_keys(&files)).await;
			return Err(error.into());
		}
		files.push(StoredFile {
			s3_key: key,
			file_name: name,
			content_type: prepared.content_type,
			size_bytes: prepared.bytes.len() as i64,
			kind,
			redacted: prepared.redacted,
			redaction_version: None,
			discord_channel_id: None,
			discord_attachment_id: None
		});
	}
	let keys = stored_keys(&files);
	let stored = async {
		let txn = db.begin().await?;
		let claimed = attachments::attach_stored(
			&txn,
			settings,
			&message,
			message.discord_message_id.as_deref(),
			files
		)
		.await?;
		txn.commit().await?;
		SupportResult::Ok(claimed)
	};
	match stored.await {
		Ok(claimed) => {
			attachments::remove_objects(&state.s3_bucket, &claimed.cleanup).await;
			for (name, _) in claimed.over_daily {
				tracing::info!(
					file = %name,
					"an mclo.gs log is over the daily ticket cap"
				);
			}
			Ok(())
		}
		Err(error) => {
			attachments::remove_objects(&state.s3_bucket, &keys).await;
			Err(error)
		}
	}
}

fn stored_keys(files: &[StoredFile]) -> Vec<String> {
	files.iter().map(|file| file.s3_key.clone()).collect()
}

#[cfg(test)]
mod tests {
	use tokio::{
		io::{AsyncReadExt, AsyncWriteExt},
		net::TcpListener
	};

	use super::*;

	#[test]
	fn links_are_found_in_every_shape() {
		assert_eq!(ids("mclo.gs/AbC1234"), ["AbC1234"]);
		assert_eq!(ids("www.mclo.gs/AbC1234"), ["AbC1234"]);
		assert_eq!(ids("https://mclo.gs/AbC1234"), ["AbC1234"]);
		assert_eq!(ids("HTTPS://WWW.MCLO.GS/AbC1234"), ["AbC1234"]);
		assert_eq!(ids("log: https://mclo.gs/AbC1234."), ["AbC1234"]);
		assert_eq!(ids("(mclo.gs/AbC1234), thanks"), ["AbC1234"]);
		assert_eq!(ids("<https://mclo.gs/AbC1234>"), ["AbC1234"]);
		assert_eq!(ids("see https://mclo.gs/AbC1234#L12 ok"), ["AbC1234"]);
		assert_eq!(ids("here is it mclo.gs/AbC1234 it crashes"), ["AbC1234"]);
		assert_eq!(ids("log...https://mclo.gs/AbC1234"), ["AbC1234"]);
		assert_eq!(ids("log:https://mclo.gs/AbC1234"), ["AbC1234"]);
	}

	#[test]
	fn junk_ids_and_other_hosts_are_skipped() {
		assert!(ids("mclo.gs/").is_empty());
		assert!(ids("mclo.gs/new").is_empty());
		assert!(ids("mclo.gs/abc-1234").is_empty());
		assert!(ids("mclo.gs/AbC1234_x").is_empty());
		assert!(ids("mclo.gs/aaaaaaaaaaaaaaaaaaaa").is_empty());
		assert!(ids("mclo.gs/ÄbC1234").is_empty());
		assert!(ids("notmclo.gs/AbC1234").is_empty());
		assert!(ids("evil.mclo.gs/AbC1234").is_empty());
		assert!(ids("evil.com/mclo.gs/AbC1234").is_empty());
		assert!(ids("me@mclo.gs/AbC1234").is_empty());
		assert!(ids("log...mclo.gs/AbC1234").is_empty());
	}

	#[test]
	fn at_most_three_distinct_links_are_taken() {
		let text = "mclo.gs/aaaaaa1 mclo.gs/aaaaaa1 mclo.gs/bbbbbb2\nmclo.gs/ccccccc \
		            mclo.gs/ddddddd";
		assert_eq!(ids(text), ["aaaaaa1", "bbbbbb2", "ccccccc"]);
	}

	#[test]
	fn only_the_api_host_is_fetched() {
		let ok = |url: &str| allowed(&Url::parse(url).unwrap());
		assert!(ok("https://api.mclo.gs/1/raw/AbC1234"));
		assert!(!ok("http://api.mclo.gs/1/raw/AbC1234"));
		assert!(!ok("https://mclo.gs/AbC1234"));
		assert!(!ok("https://api.mclo.gs.evil.com/1/raw/AbC1234"));
		assert!(!ok("https://api.mclo.gs:8443/1/raw/AbC1234"));
		assert!(!ok("https://evil.com/1/raw/AbC1234"));
	}

	async fn serve(reply: &'static str) -> Url {
		// main installs the provider in production
		let _ = rustls::crypto::ring::default_provider().install_default();
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = listener.local_addr().unwrap();
		tokio::spawn(async move {
			while let Ok((mut socket, _)) = listener.accept().await {
				let mut request = [0; 1024];
				let _ = socket.read(&mut request).await;
				let _ = socket.write_all(reply.as_bytes()).await;
			}
		});
		Url::parse(&format!("http://{address}/1/raw/AbC1234")).unwrap()
	}

	#[tokio::test]
	async fn redirects_are_not_followed() {
		let url = serve(
			"HTTP/1.1 302 Found\r\nLocation: https://evil.com/\r\nContent-Length: \
			 0\r\nConnection: close\r\n\r\n"
		)
		.await;
		let client = builder().build().unwrap();
		assert!(matches!(
			download(&client, url, 1024).await,
			Err(FetchError::Status(302))
		));
	}

	#[tokio::test]
	async fn logs_over_the_cap_are_dropped() {
		let url = serve(
			"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\nhello \
			 world"
		)
		.await;
		let client = builder().build().unwrap();
		assert!(matches!(
			download(&client, url.clone(), 5).await,
			Err(FetchError::TooBig)
		));
		assert_eq!(download(&client, url, 64).await.unwrap(), b"hello world");
	}

	#[tokio::test]
	async fn the_fetch_client_refuses_plain_http() {
		let url = serve("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await;
		let client = CLIENT.as_ref().unwrap();
		assert!(download(client, url, 64).await.is_err());
	}
}
