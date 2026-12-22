use std::{
	collections::HashMap,
	sync::{Mutex, PoisonError},
	time::{Duration, Instant}
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::RngCore;
use rmcp::{
	RoleServer,
	model::{
		BooleanSchema,
		ElicitRequestParams,
		ElicitResult,
		ElicitationAction,
		ElicitationSchema,
		InputRequest,
		InputRequiredResult,
		InputResponses,
		JsonObject,
		ProtocolVersion,
		Request
	},
	service::RequestContext
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::untrusted::Source;

pub(super) const CODE_FIELD: &str = "confirm_code";
pub(super) const CODE_TTL: Duration = Duration::from_secs(5 * 60);
pub(super) const CANCELLED: &str = "Cancelled by the user.";
pub(super) const IMPACT_UNTRUSTED: &[(&str, Source)] = &[("plan", Source::Catalog)];
const ANSWER_FIELD: &str = "confirm";
const INPUT_KEY: &str = "confirm";
const CODE_BYTES: usize = 9;
const IGNORED: &[&str] = &[super::registry::CONFIRM_FIELD, CODE_FIELD];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ConfirmedBy {
	Elicitation,
	Code
}

impl ConfirmedBy {
	pub(super) fn as_str(self) -> &'static str {
		match self {
			Self::Elicitation => "elicitation",
			Self::Code => "code"
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
	Ask,
	Rounds,
	Code
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Binding {
	user_id: Option<i32>,
	api_token_id: Option<i32>,
	grant: Option<Uuid>,
	tool: String,
	input: String
}

impl Binding {
	pub(super) fn new(
		user_id: Option<i32>,
		api_token_id: Option<i32>,
		grant: Option<Uuid>,
		tool: &str,
		arguments: &JsonObject
	) -> Self {
		Self {
			user_id,
			api_token_id,
			grant,
			tool: tool.to_owned(),
			input: input_hash(arguments)
		}
	}
}

struct Pending {
	binding: Binding,
	expires: Instant
}

#[derive(Default)]
pub(super) struct Codes {
	pending: Mutex<HashMap<String, Pending>>
}

impl Codes {
	pub(super) fn issue(&self, binding: Binding) -> String {
		let mut bytes = [0u8; CODE_BYTES];
		rand::rng().fill_bytes(&mut bytes);
		let code = URL_SAFE_NO_PAD.encode(bytes);
		let now = Instant::now();
		let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
		pending.retain(|_, entry| entry.expires > now);
		pending.insert(code.clone(), Pending {
			binding,
			expires: now + CODE_TTL
		});
		code
	}

	pub(super) fn redeem(&self, code: &str, binding: &Binding) -> bool {
		let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
		let valid = pending.get(code).is_some_and(|entry| {
			entry.expires > Instant::now() && entry.binding == *binding
		});
		if valid {
			pending.remove(code);
		}
		valid
	}
}

fn canonical(value: &Value) -> Value {
	match value {
		Value::Object(map) => {
			let mut keys: Vec<&String> = map.keys().collect();
			keys.sort_unstable();
			Value::Object(
				keys.into_iter()
					.map(|key| (key.clone(), canonical(&map[key])))
					.collect::<Map<String, Value>>()
			)
		}
		Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
		other => other.clone()
	}
}

pub(super) fn input_hash(arguments: &JsonObject) -> String {
	let mut input = arguments.clone();
	for field in IGNORED {
		input.remove(*field);
	}
	let digest = Sha256::digest(canonical(&Value::Object(input)).to_string().as_bytes());
	URL_SAFE_NO_PAD.encode(digest)
}

pub(super) fn mode(context: &RequestContext<RoleServer>) -> Mode {
	let form = context
		.client_capabilities()
		.and_then(|capabilities| capabilities.elicitation)
		.is_some_and(|elicitation| {
			elicitation.form.is_some() || elicitation.url.is_none()
		});
	if !form {
		return Mode::Code;
	}
	if context
		.protocol_version()
		.is_some_and(|version| version >= ProtocolVersion::V_2026_07_28)
	{
		Mode::Rounds
	} else {
		Mode::Ask
	}
}

pub(super) fn elicitation(prompt: &str) -> ElicitRequestParams {
	let schema = ElicitationSchema::builder()
		.required_bool_with(ANSWER_FIELD, |answer: BooleanSchema| {
			answer
				.title("Yes, go ahead")
				.description("Nothing changes until you say yes.")
		})
		.build_unchecked();
	ElicitRequestParams::FormElicitationParams {
		meta: None,
		message: prompt.to_owned(),
		requested_schema: schema
	}
}

pub(super) fn accepted(result: &ElicitResult) -> bool {
	result.action == ElicitationAction::Accept
		&& result
			.content
			.as_ref()
			.and_then(|content| content.get(ANSWER_FIELD))
			.and_then(Value::as_bool)
			== Some(true)
}

pub(super) fn answered(responses: Option<&InputResponses>) -> bool {
	responses
		.and_then(|responses| responses.get(INPUT_KEY))
		.and_then(|answer| serde_json::from_value::<ElicitResult>(answer.clone()).ok())
		.is_some_and(|result| accepted(&result))
}

pub(super) fn ask_again(prompt: &str, code: String) -> InputRequiredResult {
	InputRequiredResult::new(
		Some(
			[(
				INPUT_KEY.to_owned(),
				InputRequest::Elicitation(Request::new(elicitation(prompt)))
			)]
			.into_iter()
			.collect()
		),
		Some(code)
	)
}

pub(super) fn required(prompt: &str, impact: Value, code: &str, stale: bool) -> Value {
	let mut answer = json!({
		"status": 428,
		"error": "confirm_required",
		"prompt": prompt,
		"impact": impact,
		CODE_FIELD: code,
		"expires_in": CODE_TTL.as_secs(),
		"next": "Ask the user this question. Only if they agree, call this tool again \
				 with the same input and this confirm_code."
	});
	if stale {
		answer["code_error"] = json!(
			"That confirm code has expired, was already used, or was for different \
			 input. Use this new one."
		);
	}
	answer
}
