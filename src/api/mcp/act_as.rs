use std::{
	collections::HashMap,
	sync::{Mutex, PoisonError},
	time::{Duration, Instant}
};

use axum::{
	body::to_bytes,
	extract::Request,
	http::{HeaderName, HeaderValue, Method, StatusCode, header, request::Parts}
};
use rmcp::model::JsonObject;
use serde_json::{Value, json};
use tower::ServiceExt as _;
use uuid::Uuid;

use super::{
	McpCaller,
	PLAYER_FORBIDDEN,
	Refusal,
	Shared,
	internal_request,
	tools::ChatAs
};
use crate::api::{api_tokens::TOKEN_HEADER, v0::groups::ACT_AS_HEADER};

pub(super) const FIELD: &str = "as";
pub(super) const DELEGATOR: &str = "delegator";
pub(super) const TARGET: &str = "target";

const MINT_PATH: &str = "/v1/admin/special-chat/token";
const MINT_RESPONSE_LIMIT: usize = 64 * 1024;
const SESSION_HEADER: &str = "mcp-session-id";
const TARGET_TOKEN_TTL: Duration = Duration::from_secs(2 * 60 * 60);
const RENEW_BEFORE: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ActAs {
	Caller,
	Delegator(Uuid),
	Target(Uuid)
}

type Key = (i32, String, Uuid);

#[derive(Debug, Default)]
pub(super) struct TargetTokens {
	cached: Mutex<HashMap<Key, (String, Instant)>>
}

impl TargetTokens {
	fn get(&self, key: &Key, now: Instant) -> Option<String> {
		self.cached
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.get(key)
			.filter(|(_, until)| *until > now)
			.map(|(token, _)| token.clone())
	}

	fn keep(&self, key: Key, token: String, now: Instant) {
		let mut cached = self.cached.lock().unwrap_or_else(PoisonError::into_inner);
		cached.retain(|_, (_, until)| *until > now);
		cached.insert(key, (token, now + TARGET_TOKEN_TTL - RENEW_BEFORE));
	}
}

fn option(key: &str, description: &str) -> Value {
	json!({
		"type": "object",
		"properties": {
			key: {"type": "string", "format": "uuid", "description": description}
		},
		"required": [key],
		"additionalProperties": false
	})
}

pub(super) fn schema(chat: &ChatAs) -> Option<Value> {
	let mut options = Vec::new();
	if chat.delegator {
		options.push(option(
			DELEGATOR,
			"The UUID of a player who delegated their chats to you."
		));
	}
	if chat.target {
		options.push(option(TARGET, "The UUID of a Special Chat target account."));
	}
	(!options.is_empty()).then(|| {
		json!({
			"description": "Who to act as. Leave it out to act as yourself.",
			"oneOf": options
		})
	})
}

fn accepted(chat: Option<&ChatAs>) -> String {
	let mut shapes = Vec::new();
	if chat.is_some_and(|chat| chat.delegator) {
		shapes.push(format!("{{\"{DELEGATOR}\": \"<uuid>\"}}"));
	}
	if chat.is_some_and(|chat| chat.target) {
		shapes.push(format!("{{\"{TARGET}\": \"<uuid>\"}}"));
	}
	if shapes.is_empty() {
		return format!("This tool only runs as you, so leave out \"{FIELD}\"");
	}
	format!(
		"\"{FIELD}\" must be {}, or left out to run as you",
		shapes.join(" or ")
	)
}

pub(super) fn parse(
	chat: Option<&ChatAs>,
	arguments: &JsonObject
) -> Result<ActAs, String> {
	let Some(value) = arguments.get(FIELD).filter(|value| !value.is_null()) else {
		return Ok(ActAs::Caller);
	};
	let refused = || accepted(chat);
	let Some(chat) = chat else {
		return Err(refused());
	};
	let Some((key, id)) = value
		.as_object()
		.filter(|map| map.len() == 1)
		.and_then(|map| map.iter().next())
	else {
		return Err(refused());
	};
	let allowed = match key.as_str() {
		DELEGATOR => chat.delegator,
		TARGET => chat.target,
		_ => false
	};
	if !allowed {
		return Err(refused());
	}
	let uuid = id
		.as_str()
		.and_then(|id| Uuid::parse_str(id.trim()).ok())
		.ok_or_else(|| format!("\"{FIELD}\".{key} must be a player UUID"))?;
	Ok(if key == DELEGATOR {
		ActAs::Delegator(uuid)
	} else {
		ActAs::Target(uuid)
	})
}

fn internal(error: impl ToString) -> Refusal {
	Refusal::new(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
}

impl Shared {
	pub(super) async fn act_as(
		&self,
		act_as: ActAs,
		request: &mut Request,
		parts: &Parts,
		caller: &McpCaller
	) -> Result<(), Refusal> {
		match act_as {
			ActAs::Caller => {}
			ActAs::Delegator(uuid) => {
				let value = HeaderValue::from_str(&uuid.to_string()).map_err(internal)?;
				request
					.headers_mut()
					.insert(HeaderName::from_static(ACT_AS_HEADER), value);
			}
			ActAs::Target(uuid) => {
				let token = self.target_token(uuid, parts, caller).await?;
				let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
					.map_err(internal)?;
				value.set_sensitive(true);
				let headers = request.headers_mut();
				headers.remove(TOKEN_HEADER);
				headers.insert(header::AUTHORIZATION, value);
			}
		}
		Ok(())
	}

	async fn target_token(
		&self,
		target: Uuid,
		parts: &Parts,
		caller: &McpCaller
	) -> Result<String, Refusal> {
		let Some(user) = caller.user_id else {
			return Err(Refusal::new(StatusCode::FORBIDDEN, PLAYER_FORBIDDEN));
		};
		let session = parts
			.headers
			.get(SESSION_HEADER)
			.and_then(|value| value.to_str().ok())
			.unwrap_or_default()
			.to_owned();
		let key = (user, session, target);
		if let Some(token) = self.targets.get(&key, Instant::now()) {
			return Ok(token);
		}

		let body = serde_json::to_vec(&json!({ "uuid": target })).map_err(internal)?;
		let request = internal_request(
			Method::POST,
			MINT_PATH,
			parts,
			Some(("application/json".to_owned(), body))
		)
		.map_err(internal)?;
		let Ok(response) = self.api.clone().oneshot(request).await;
		let status = response.status();
		let bytes = to_bytes(response.into_body(), MINT_RESPONSE_LIMIT)
			.await
			.map_err(internal)?;
		if !status.is_success() {
			return Err(Refusal::new(status, String::from_utf8_lossy(&bytes)));
		}
		let token = serde_json::from_slice::<Value>(&bytes)
			.ok()
			.and_then(|value| value.get("token")?.as_str().map(str::to_owned))
			.ok_or_else(|| internal("The Special Chat token couldn't be read"))?;
		self.targets.keep(key, token.clone(), Instant::now());
		Ok(token)
	}
}

#[cfg(test)]
mod tests {
	use std::time::{Duration, Instant};

	use rmcp::model::JsonObject;
	use serde_json::{Value, json};
	use uuid::Uuid;

	use super::{
		ActAs,
		FIELD,
		RENEW_BEFORE,
		TARGET_TOKEN_TTL,
		TargetTokens,
		parse,
		schema
	};
	use crate::api::mcp::tools::ChatAs;

	const ALL: ChatAs = ChatAs {
		delegator: true,
		target: true
	};
	const DELEGATOR: ChatAs = ChatAs {
		delegator: true,
		target: false
	};
	const SELF_ONLY: ChatAs = ChatAs {
		delegator: false,
		target: false
	};

	fn arguments(value: Value) -> JsonObject {
		value.as_object().cloned().expect("an object")
	}

	#[test]
	fn as_takes_only_what_the_tool_lists() {
		let uuid = Uuid::now_v7();
		let delegator = arguments(json!({"as": {"delegator": uuid.to_string()}}));
		let target = arguments(json!({"as": {"target": uuid.to_string()}}));

		assert_eq!(parse(Some(&ALL), &arguments(json!({}))), Ok(ActAs::Caller));
		assert_eq!(
			parse(Some(&SELF_ONLY), &arguments(json!({"as": null}))),
			Ok(ActAs::Caller)
		);
		assert_eq!(parse(None, &arguments(json!({}))), Ok(ActAs::Caller));
		assert_eq!(parse(Some(&ALL), &delegator), Ok(ActAs::Delegator(uuid)));
		assert_eq!(parse(Some(&ALL), &target), Ok(ActAs::Target(uuid)));
		assert_eq!(
			parse(Some(&DELEGATOR), &delegator),
			Ok(ActAs::Delegator(uuid))
		);

		assert!(parse(Some(&DELEGATOR), &target).is_err());
		assert!(parse(Some(&SELF_ONLY), &delegator).is_err());
		assert!(parse(None, &delegator).is_err());
		for refused in [
			json!({"as": "self"}),
			json!({"as": {}}),
			json!({"as": {"owner": uuid.to_string()}}),
			json!({"as": {"delegator": uuid.to_string(), "target": uuid.to_string()}}),
			json!({"as": {"delegator": "not a uuid"}}),
			json!({"as": {"delegator": 4}})
		] {
			assert!(
				parse(Some(&ALL), &arguments(refused.clone())).is_err(),
				"{refused}"
			);
		}
	}

	#[test]
	fn the_schema_lists_the_accounts_a_tool_takes() {
		assert!(schema(&SELF_ONLY).is_none());

		let only = schema(&DELEGATOR).expect("a schema");
		assert_eq!(only["oneOf"].as_array().map(Vec::len), Some(1));
		assert_eq!(only["oneOf"][0]["required"], json!(["delegator"]));

		let all = schema(&ALL).expect("a schema");
		assert_eq!(all["oneOf"][1]["required"], json!(["target"]));
		assert_eq!(
			all["oneOf"][1]["properties"]["target"]["format"],
			json!("uuid")
		);
		assert_eq!(FIELD, "as");
	}

	#[test]
	fn target_tokens_are_kept_per_session_until_close_to_expiry() {
		let tokens = TargetTokens::default();
		let target = Uuid::now_v7();
		let now = Instant::now();
		let key = (1, "session".to_owned(), target);
		tokens.keep(key.clone(), "minted".to_owned(), now);

		assert_eq!(tokens.get(&key, now), Some("minted".to_owned()));
		assert_eq!(tokens.get(&(1, "other".to_owned(), target), now), None);
		assert_eq!(tokens.get(&(2, "session".to_owned(), target), now), None);
		let renew_at = now + TARGET_TOKEN_TTL - RENEW_BEFORE;
		assert_eq!(
			tokens.get(&key, renew_at - Duration::from_secs(1)),
			Some("minted".to_owned())
		);
		assert_eq!(tokens.get(&key, renew_at), None);

		tokens.keep(
			(3, "session".to_owned(), target),
			"fresh".to_owned(),
			renew_at
		);
		assert_eq!(tokens.get(&key, now), None);
	}
}
