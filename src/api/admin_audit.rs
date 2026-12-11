use std::{
	future::Future,
	mem,
	sync::{Arc, Mutex, PoisonError}
};

use axum::{
	body::{Body, Bytes, to_bytes},
	extract::{FromRequestParts, MatchedPath, Query, RawPathParams, Request, State},
	http::{Method, StatusCode, Uri, header, request::Parts},
	middleware::Next,
	response::{IntoResponse, Response}
};
use entities::{admin_audit_events, prelude::*, sea_orm_active_enums::AuditVia};
use sea_orm::{ActiveValue::Set, EntityTrait};
use serde_json::{Map, Value, json};

use crate::api::{
	ApiState,
	admin_alerts::{self, AlertContext},
	mcp
};

const BODY_LIMIT: usize = 64 * 1024;

const SECRET_KEYS: &[&str] = &[
	"token",
	"secret",
	"password",
	"passphrase",
	"api_key",
	"private_key",
	"secret_key",
	"authorization",
	"cookie",
	"code_verifier"
];
const SECRET_SUFFIXES: &[&str] = &["_token", "_secret", "_password"];
const FILE_KEYS: &[&str] = &["base64"];
const TEXT_KEYS: &[&str] = &[
	"content",
	"replied_to_content",
	"text",
	"replied_to_text",
	"subject",
	"note",
	"whisper"
];
const PERSON_KEYS: &[&str] = &[
	"author_id",
	"author_name",
	"author_names",
	"author_roles",
	"replied_to_author_id",
	"replied_to_author_name",
	"replied_to_author_names"
];
const OMITTED_KINDS: &[&str] = &[
	"secret", "file", "text", "person", "multipart", "body"
];
const TARGET_KEYS: &[&str] = &[
	"player",
	"players",
	"cosmetic_id",
	"cosmetic_ids",
	"bundle_id",
	"bundle_ids",
	"discount_id",
	"role_id"
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Via {
	Panel,
	Mcp,
	Api
}

impl From<Via> for AuditVia {
	fn from(via: Via) -> Self {
		match via {
			Via::Panel => Self::Panel,
			Via::Mcp => Self::Mcp,
			Via::Api => Self::Api
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Actor {
	Player(i32),
	Token(i32)
}

#[derive(Debug, Clone)]
pub(crate) struct AuditEntry {
	pub actor: Option<Actor>,
	pub via: Via,
	pub client_name: Option<String>,
	pub client_version: Option<String>,
	pub tool: Option<String>,
	pub method: String,
	pub route: String,
	pub target: Value,
	pub input: Value,
	pub status: u16
}

#[derive(Debug, Clone)]
pub(crate) struct HighRisk {
	pub action: &'static str,
	pub object: String,
	pub details: Value
}

#[derive(Debug, Default)]
pub(crate) struct Noted {
	pub alert: Option<HighRisk>,
	pub targets: Map<String, Value>
}

#[derive(Debug, Default)]
struct Slot {
	actor: Option<(Actor, Via)>,
	gated: bool,
	alert: Option<HighRisk>,
	targets: Map<String, Value>
}

tokio::task_local! {
	static SLOT: Arc<Mutex<Slot>>;
}

fn with_slot(update: impl FnOnce(&mut Slot)) {
	let _ = SLOT.try_with(|slot| {
		update(&mut slot.lock().unwrap_or_else(PoisonError::into_inner));
	});
}

pub(crate) fn note_actor(actor: Actor, via: Via) {
	with_slot(|slot| {
		slot.actor.get_or_insert((actor, via));
	});
}

pub(crate) fn note_gated() { with_slot(|slot| slot.gated = true); }

pub(crate) fn note_alert(alert: HighRisk) { with_slot(|slot| slot.alert = Some(alert)); }

pub(crate) fn note_target(key: &str, id: impl ToString) {
	let id = Value::String(id.to_string());
	with_slot(|slot| match slot.targets.get_mut(key) {
		Some(Value::Array(ids)) => ids.push(id),
		Some(existing) => {
			let first = existing.take();
			*existing = Value::Array(vec![first, id]);
		}
		None => {
			slot.targets.insert(key.to_owned(), id);
		}
	});
}

pub(crate) fn add_targets(target: &mut Value, targets: Map<String, Value>) {
	if let Value::Object(target) = target {
		for (key, ids) in targets {
			target.entry(key).or_insert(ids);
		}
	}
}

pub(crate) async fn with_alerts<F: Future>(future: F) -> (F::Output, Noted) {
	let slot = Arc::new(Mutex::new(Slot::default()));
	let output = SLOT.scope(slot.clone(), future).await;
	let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
	let noted = Noted {
		alert: slot.alert.take(),
		targets: mem::take(&mut slot.targets)
	};
	(output, noted)
}

pub(crate) async fn record(state: &ApiState, mut entry: AuditEntry, alert: Option<HighRisk>) {
	add_body_targets(&mut entry.target, &entry.input);
	let alert = alert
		.or_else(|| admin_alerts::by_route(&entry))
		.filter(|_| (200..300).contains(&entry.status));
	let context = AlertContext {
		actor: entry.actor,
		via: entry.via,
		client_name: entry.client_name.clone()
	};
	let mut input = entry.input;
	redact(&mut input);
	let (actor_user_id, api_token_id) = match entry.actor {
		Some(Actor::Player(id)) => (Some(id), None),
		Some(Actor::Token(id)) => (None, Some(id)),
		None => (None, None)
	};
	let row = admin_audit_events::ActiveModel {
		actor_user_id: Set(actor_user_id),
		api_token_id: Set(api_token_id),
		via: Set(entry.via.into()),
		client_name: Set(entry.client_name),
		client_version: Set(entry.client_version),
		tool: Set(entry.tool),
		method: Set(entry.method),
		route: Set(entry.route.clone()),
		target: Set(entry.target),
		input: Set(input),
		status: Set(i16::try_from(entry.status).unwrap_or(i16::MAX)),
		..Default::default()
	};
	match AdminAuditEvents::insert(row).exec(&state.database).await {
		Ok(inserted) =>
			if let Some(alert) = alert {
				admin_alerts::raise(state, context, inserted.last_insert_id, alert).await;
			},
		Err(error) => {
			tracing::warn!(%error, route = %entry.route, "Unable to write an audit row");
		}
	}
}

fn add_body_targets(target: &mut Value, input: &Value) {
	let (Value::Object(target), Some(Value::Object(body))) = (target, input.get("body")) else {
		return;
	};
	for key in TARGET_KEYS {
		let ids = match body.get(*key) {
			Some(Value::Array(items)) =>
				Value::Array(items.iter().filter_map(id_text).map(Value::String).collect()),
			Some(value) => match id_text(value) {
				Some(id) => Value::String(id),
				None => continue
			},
			None => continue
		};
		target.entry((*key).to_owned()).or_insert(ids);
	}
}

fn id_text(value: &Value) -> Option<String> {
	match value {
		Value::String(text) => Some(text.clone()),
		Value::Number(number) => Some(number.to_string()),
		_ => None
	}
}

pub(crate) fn redact(input: &mut Value) {
	match input {
		Value::Object(map) => {
			for (key, value) in map.iter_mut() {
				redact_field(&key.to_ascii_lowercase(), value);
			}
		}
		Value::Array(items) => items.iter_mut().for_each(redact),
		_ => {}
	}
}

fn redact_field(key: &str, value: &mut Value) {
	if value.is_null() || is_omitted(value) {
		return;
	}
	if SECRET_KEYS.contains(&key)
		|| SECRET_SUFFIXES.iter().any(|suffix| key.ends_with(suffix))
	{
		*value = json!({ "omitted": "secret" });
	} else if FILE_KEYS.contains(&key) {
		*value = json!({ "omitted": "file", "length": decoded_length(value) });
	} else if TEXT_KEYS.contains(&key) {
		*value = json!({ "omitted": "text", "length": text_length(value) });
	} else if PERSON_KEYS.contains(&key) {
		*value = json!({ "omitted": "person" });
	} else {
		redact(value);
	}
}

fn is_omitted(value: &Value) -> bool {
	let Value::Object(map) = value else {
		return false;
	};
	map.get("omitted")
		.and_then(Value::as_str)
		.is_some_and(|kind| OMITTED_KINDS.contains(&kind))
		&& map.iter().all(|(key, value)| match key.as_str() {
			"omitted" => true,
			"length" => value.is_u64(),
			_ => false
		})
}

fn text_length(value: &Value) -> usize {
	match value {
		Value::String(text) => text.chars().count(),
		other => other.to_string().chars().count()
	}
}

fn decoded_length(value: &Value) -> usize {
	match value {
		Value::String(encoded) => encoded.trim_end_matches('=').len() * 3 / 4,
		other => other.to_string().len()
	}
}

enum Captured {
	Nothing,
	Json(Bytes),
	Omitted(Value)
}

pub(crate) async fn layer(
	State(state): State<ApiState>,
	request: Request,
	next: Next
) -> Response {
	if matches!(*request.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
		return next.run(request).await;
	}
	let Some(route) = request
		.extensions()
		.get::<MatchedPath>()
		.map(|path| path.as_str().to_owned())
		.filter(|route| route != mcp::PATH)
	else {
		return next.run(request).await;
	};

	let (mut parts, body) = request.into_parts();
	let mut target = path_target(&mut parts).await;
	let (captured, body) = match capture(&parts, body).await {
		Ok(captured) => captured,
		Err(response) => return response
	};
	let method = parts.method.to_string();
	let uri = parts.uri.clone();

	let slot = Arc::new(Mutex::new(Slot::default()));
	let response = SLOT
		.scope(slot.clone(), next.run(Request::from_parts(parts, body)))
		.await;

	let (noted, alert, targets) = {
		let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
		(
			slot.actor.filter(|_| slot.gated),
			slot.alert.take(),
			mem::take(&mut slot.targets)
		)
	};
	if let Some((actor, via)) = noted {
		add_targets(&mut target, targets);
		let entry = AuditEntry {
			actor: Some(actor),
			via,
			client_name: None,
			client_version: None,
			tool: None,
			method,
			route,
			target,
			input: input_of(&uri, captured),
			status: response.status().as_u16()
		};
		tokio::spawn(async move { record(&state, entry, alert).await });
	}
	response
}

async fn path_target(parts: &mut Parts) -> Value {
	let Ok(params) = RawPathParams::from_request_parts(parts, &()).await else {
		return Value::Object(Map::new());
	};
	Value::Object(
		params
			.iter()
			.map(|(name, value)| (name.to_owned(), Value::String(value.to_owned())))
			.collect()
	)
}

async fn capture(parts: &Parts, body: Body) -> Result<(Captured, Body), Response> {
	let length = parts
		.headers
		.get(header::CONTENT_LENGTH)
		.and_then(|value| value.to_str().ok())
		.and_then(|value| value.parse::<usize>().ok());
	if length == Some(0) {
		return Ok((Captured::Nothing, body));
	}
	let content_type = parts
		.headers
		.get(header::CONTENT_TYPE)
		.and_then(|value| value.to_str().ok())
		.map(|value| value.split(';').next().unwrap_or_default().trim().to_ascii_lowercase());
	let Some(content_type) = content_type else {
		return Ok(match length {
			Some(length) => (Captured::Omitted(omitted_body(Some(length))), body),
			None => (Captured::Nothing, body)
		});
	};
	if content_type.starts_with("multipart/") {
		return Ok((Captured::Omitted(json!({ "omitted": "multipart" })), body));
	}
	let is_json = content_type == "application/json" || content_type.ends_with("+json");
	match length {
		Some(length)
			if is_json
				&& length <= BODY_LIMIT
				&& !parts.headers.contains_key(header::CONTENT_ENCODING) =>
		{
			let bytes = to_bytes(body, BODY_LIMIT).await.map_err(|_| {
				(StatusCode::BAD_REQUEST, "Unable to read the request body").into_response()
			})?;
			Ok((Captured::Json(bytes.clone()), Body::from(bytes)))
		}
		length => Ok((Captured::Omitted(omitted_body(length)), body))
	}
}

fn omitted_body(length: Option<usize>) -> Value {
	match length {
		Some(length) => json!({ "omitted": "body", "length": length }),
		None => json!({ "omitted": "body" })
	}
}

fn input_of(uri: &Uri, captured: Captured) -> Value {
	let mut input = Map::new();
	if let Ok(Query(pairs)) = Query::<Vec<(String, String)>>::try_from_uri(uri) {
		for (key, value) in pairs {
			match input.get_mut(&key) {
				Some(Value::Array(values)) => values.push(Value::String(value)),
				Some(existing) => {
					let first = existing.take();
					*existing = Value::Array(vec![first, Value::String(value)]);
				}
				None => {
					input.insert(key, Value::String(value));
				}
			}
		}
	}
	let body = match captured {
		Captured::Nothing => None,
		Captured::Json(bytes) => Some(
			serde_json::from_slice(&bytes)
				.unwrap_or_else(|_| omitted_body(Some(bytes.len())))
		),
		Captured::Omitted(value) => Some(value)
	};
	if let Some(body) = body {
		input.insert("body".to_owned(), body);
	}
	Value::Object(input)
}

#[cfg(test)]
mod tests {
	use axum::http::Uri;
	use serde_json::json;

	use super::{Captured, input_of, redact};

	#[test]
	fn message_text_and_pointer_people_are_stripped() {
		let mut input = json!({
			"body": {
				"content": "hello there",
				"subject": "My cape is gone",
				"hits": [{
					"content": "abc",
					"replied_to_content": "hi",
					"author_id": "123",
					"author_names": ["a", "b"],
					"replied_to_author_name": "c",
					"channel": "general"
				}],
				"text": null,
				"note": "kept"
			}
		});
		redact(&mut input);
		assert_eq!(
			input,
			json!({
				"body": {
					"content": { "omitted": "text", "length": 11 },
					"subject": { "omitted": "text", "length": 15 },
					"hits": [{
						"content": { "omitted": "text", "length": 3 },
						"replied_to_content": { "omitted": "text", "length": 2 },
						"author_id": { "omitted": "person" },
						"author_names": { "omitted": "person" },
						"replied_to_author_name": { "omitted": "person" },
						"channel": "general"
					}],
					"text": null,
					"note": { "omitted": "text", "length": 4 }
				}
			})
		);
	}

	#[test]
	fn secrets_and_file_bytes_are_stripped() {
		let mut input = json!({
			"token": "abc",
			"Client_Secret": "def",
			"refresh_token": "ghi",
			"api_token_id": 4,
			"body": { "file": { "file_name": "a.zip", "base64": "AAAAAA==" } }
		});
		redact(&mut input);
		assert_eq!(
			input,
			json!({
				"token": { "omitted": "secret" },
				"Client_Secret": { "omitted": "secret" },
				"refresh_token": { "omitted": "secret" },
				"api_token_id": 4,
				"body": { "file": { "file_name": "a.zip", "base64": { "omitted": "file", "length": 4 } } }
			})
		);
	}

	#[test]
	fn redacting_twice_changes_nothing_and_fake_markers_do_not_hide_text() {
		let mut input = json!({ "content": "four" });
		redact(&mut input);
		let once = input.clone();
		redact(&mut input);
		assert_eq!(input, once);

		let mut sneaky = json!({ "content": { "omitted": "text", "length": "the real message" } });
		redact(&mut sneaky);
		assert_eq!(sneaky["content"]["omitted"], "text");
		assert!(sneaky["content"]["length"].is_u64());
	}

	#[test]
	fn query_params_sit_beside_the_body() {
		let uri: Uri = "/v1/admin/things/7?force=true&tag=a&tag=b".parse().unwrap();
		assert_eq!(
			input_of(&uri, Captured::Json(br#"{"name":"x"}"#.as_slice().into())),
			json!({ "force": "true", "tag": ["a", "b"], "body": { "name": "x" } })
		);
		let uri: Uri = "/v1/admin/things/7".parse().unwrap();
		assert_eq!(input_of(&uri, Captured::Nothing), json!({}));
	}
}
