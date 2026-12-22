use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Map, Value, json};

use super::{scalar, tools::Upload};

pub(super) const FILE_NAME: &str = "file_name";
pub(super) const CONTENT_TYPE: &str = "content_type";
pub(super) const BASE64: &str = "base64";

const DEFAULT_CONTENT_TYPE: &str = "application/octet-stream";

pub(super) struct Form {
	pub(super) content_type: String,
	pub(super) body: Vec<u8>
}

struct Part {
	name: String,
	file: Option<(String, String)>,
	data: Vec<u8>
}

pub(super) fn file_schema() -> Value {
	json!({
		"type": "object",
		"description": "A file, sent as base64.",
		"properties": {
			"file_name": {
				"type": "string",
				"description": "The file's name with its extension, such as cape.zip."
			},
			"content_type": {
				"type": "string",
				"description": "The file's media type, such as image/png. Optional."
			},
			"base64": {
				"type": "string",
				"contentEncoding": "base64",
				"description": "The file's bytes in standard base64."
			}
		},
		"required": ["file_name", "base64"],
		"additionalProperties": false
	})
}

pub(super) fn rewrite_schema(body: &mut Value, upload: &Upload) {
	let Some(properties) = body.get_mut("properties").and_then(Value::as_object_mut)
	else {
		return;
	};
	for name in upload.files {
		if let Some(field) = properties.get_mut(*name) {
			*field = file_field(field);
		}
	}
}

fn file_field(original: &Value) -> Value {
	let mut field = if is_array(original) {
		json!({ "type": "array", "items": file_schema() })
	} else {
		file_schema()
	};
	if let (Some(description), Some(map)) =
		(original.get("description"), field.as_object_mut())
	{
		map.insert("description".to_owned(), description.clone());
	}
	field
}

fn is_array(schema: &Value) -> bool {
	match schema.get("type") {
		Some(Value::String(kind)) => kind == "array",
		Some(Value::Array(kinds)) => kinds.iter().any(|kind| kind == "array"),
		_ => false
	}
}

fn files<'a>(
	body: &'a Value,
	upload: &'a Upload
) -> impl Iterator<Item = (&'a str, &'a Value)> + 'a {
	upload.files.iter().flat_map(move |name| {
		let items: Vec<&Value> = match body.get(*name) {
			Some(Value::Array(items)) => items.iter().collect(),
			Some(value) => vec![value],
			None => Vec::new()
		};
		items
			.into_iter()
			.filter(|value| !value.is_null())
			.map(move |value| (*name, value))
	})
}

fn encoded_size(encoded: &str) -> usize {
	encoded
		.trim_end_matches(|character: char| {
			character == '=' || character.is_ascii_whitespace()
		})
		.len() * 3
		/ 4
}

pub(super) fn decoded_size(body: &Value, upload: &Upload) -> usize {
	files(body, upload)
		.filter_map(|(_, file)| file.get(BASE64).and_then(Value::as_str))
		.map(encoded_size)
		.fold(0, usize::saturating_add)
}

pub(super) fn check_cap(body: Option<&Value>, upload: &Upload) -> Result<(), String> {
	let size = body.map_or(0, |body| decoded_size(body, upload));
	if size > upload.cap {
		return Err(format!(
			"The files add up to {size} bytes, and this tool takes at most {} bytes",
			upload.cap
		));
	}
	Ok(())
}

fn file_part(name: &str, file: &Value) -> Result<Part, String> {
	let invalid = || {
		format!("{name} must be a file: {{\"file_name\", \"content_type\", \"base64\"}}")
	};
	let file_name = file
		.get(FILE_NAME)
		.and_then(Value::as_str)
		.map(str::trim)
		.filter(|file_name| !file_name.is_empty())
		.ok_or_else(invalid)?;
	let content_type = match file.get(CONTENT_TYPE) {
		None | Some(Value::Null) => DEFAULT_CONTENT_TYPE,
		Some(Value::String(content_type)) if !content_type.trim().is_empty() =>
			content_type.trim(),
		Some(_) => return Err(invalid())
	};
	if content_type.chars().any(char::is_control) {
		return Err(format!("{name} has an invalid content_type"));
	}
	let encoded: String = file
		.get(BASE64)
		.and_then(Value::as_str)
		.ok_or_else(invalid)?
		.chars()
		.filter(|character| !character.is_ascii_whitespace())
		.collect();
	let data = STANDARD
		.decode(encoded)
		.map_err(|_| format!("{name} isn't valid base64"))?;
	Ok(Part {
		name: name.to_owned(),
		file: Some((file_name.to_owned(), content_type.to_owned())),
		data
	})
}

fn text_part(name: &str, value: &Value) -> Part {
	Part {
		name: name.to_owned(),
		file: None,
		data: scalar(value).into_bytes()
	}
}

fn parts_of(body: &Map<String, Value>, upload: &Upload) -> Result<Vec<Part>, String> {
	let mut parts = Vec::new();
	for (name, value) in body {
		let is_file = upload.files.contains(&name.as_str());
		let items: Vec<&Value> = match value {
			Value::Array(items) => items.iter().collect(),
			value => vec![value]
		};
		for item in items.into_iter().filter(|item| !item.is_null()) {
			parts.push(
				if is_file {
					file_part(name, item)?
				} else {
					text_part(name, item)
				}
			);
		}
	}
	Ok(parts)
}

fn quoted(text: &str) -> String {
	text.replace('"', "%22")
		.replace('\r', "%0D")
		.replace('\n', "%0A")
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
	haystack
		.windows(needle.len())
		.any(|window| window == needle)
}

fn boundary_for(parts: &[Part]) -> String {
	loop {
		let boundary = format!("mcp-{:032x}", rand::random::<u128>());
		if !parts
			.iter()
			.any(|part| contains(&part.data, boundary.as_bytes()))
		{
			return boundary;
		}
	}
}

pub(super) fn encode(body: &Value, upload: &Upload) -> Result<Form, String> {
	let Value::Object(fields) = body else {
		return Err("body must be an object".to_owned());
	};
	let parts = parts_of(fields, upload)?;
	let boundary = boundary_for(&parts);
	let mut encoded = Vec::with_capacity(
		parts
			.iter()
			.map(|part| part.data.len() + 256)
			.sum::<usize>()
			+ 64
	);
	for part in &parts {
		encoded.extend_from_slice(
			format!(
				"--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"",
				quoted(&part.name)
			)
			.as_bytes()
		);
		if let Some((file_name, content_type)) = &part.file {
			encoded.extend_from_slice(
				format!(
					"; filename=\"{}\"\r\nContent-Type: {content_type}",
					quoted(file_name)
				)
				.as_bytes()
			);
		}
		encoded.extend_from_slice(b"\r\n\r\n");
		encoded.extend_from_slice(&part.data);
		encoded.extend_from_slice(b"\r\n");
	}
	encoded.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
	Ok(Form {
		content_type: format!("multipart/form-data; boundary={boundary}"),
		body: encoded
	})
}

#[cfg(test)]
mod tests {
	use std::sync::Arc;

	use axum::{
		Router,
		body::{Body, to_bytes},
		extract::Multipart,
		http::{Method, Request, StatusCode, header},
		routing::post
	};
	use base64::{Engine as _, engine::general_purpose::STANDARD};
	use rmcp::model::{JsonObject, Tool};
	use serde_json::{Value, json};
	use tower::ServiceExt as _;

	use super::{check_cap, decoded_size, encode, file_schema, rewrite_schema};
	use crate::api::mcp::{
		McpCaller,
		audit::McpCall,
		audit_entry,
		registry::{Entry, Gate, Kind, Location, Param},
		tools::Upload
	};

	const UPLOAD: Upload = Upload {
		files: &["file", "cover", "extras"],
		cap: 8
	};

	async fn fields(form: super::Form) -> Vec<String> {
		let api = Router::new().route(
			"/upload",
			post(|mut multipart: Multipart| async move {
				let mut seen = Vec::new();
				while let Some(field) = multipart.next_field().await.expect("a field") {
					let name = field.name().unwrap_or_default().to_owned();
					let file = field.file_name().map(|file_name| {
						format!(
							"{file_name} {}",
							field.content_type().unwrap_or_default()
						)
					});
					let data = field.bytes().await.expect("field bytes");
					seen.push(match file {
						Some(file) => format!("{name}={file} {:?}", data.as_ref()),
						None => format!("{name}={}", String::from_utf8_lossy(&data))
					});
				}
				seen.join("\n")
			})
		);
		let request = Request::builder()
			.method(Method::POST)
			.uri("/upload")
			.header(header::CONTENT_TYPE, form.content_type)
			.body(Body::from(form.body))
			.expect("a request");
		let response = api.oneshot(request).await.expect("routers never fail");
		assert_eq!(response.status(), StatusCode::OK);
		let body = to_bytes(response.into_body(), 1 << 20)
			.await
			.expect("a body");
		String::from_utf8_lossy(&body)
			.lines()
			.map(str::to_owned)
			.collect()
	}

	#[tokio::test]
	async fn base64_files_become_the_multipart_form_the_route_reads() {
		let body = json!({
			"file": {"file_name": "cape \"a\".zip", "content_type": "application/zip", "base64": STANDARD.encode([1u8, 2, 3])},
			"cover": {"file_name": "cover.png", "base64": "\n/w==\n"},
			"extras": [{"file_name": "a.bin", "base64": "AA=="}, null],
			"slots": ["hat", "back"],
			"base_price": 4.99,
			"enabled": false,
			"name": "Wings",
			"group": null
		});

		let seen = fields(encode(&body, &UPLOAD).expect("a form")).await;
		let position = |field: &str| seen.iter().position(|seen| seen == field);
		assert!(position("slots=hat") < position("slots=back"));
		let mut sorted = seen.clone();
		sorted.sort();
		assert_eq!(sorted, vec![
			"base_price=4.99",
			"cover=cover.png application/octet-stream [255]",
			"enabled=false",
			"extras=a.bin application/octet-stream [0]",
			"file=cape %22a%22.zip application/zip [1, 2, 3]",
			"name=Wings",
			"slots=back",
			"slots=hat"
		]);
	}

	#[test]
	fn bad_files_are_refused() {
		for body in [
			json!({"file": "AAAA"}),
			json!({"file": {"base64": "AAAA"}}),
			json!({"file": {"file_name": "a.png", "base64": "not base64!"}}),
			json!({"file": {"file_name": "a.png", "content_type": "a\r\nb: c", "base64": "AA=="}}),
			json!(["file"])
		] {
			assert!(encode(&body, &UPLOAD).is_err(), "{body}");
		}
	}

	#[test]
	fn the_cap_counts_decoded_bytes_across_every_file() {
		let six = STANDARD.encode([0u8; 6]);
		let three = STANDARD.encode([0u8; 3]);
		let body = json!({
			"file": {"file_name": "a", "base64": six},
			"extras": [{"file_name": "b", "base64": three}],
			"name": STANDARD.encode([0u8; 30])
		});

		assert_eq!(decoded_size(&body, &UPLOAD), 9);
		assert!(check_cap(Some(&body), &UPLOAD).is_err());
		assert!(
			check_cap(
				Some(
					&json!({"file": {"file_name": "a", "base64": STANDARD.encode([0u8; 8])}})
				),
				&UPLOAD
			)
			.is_ok()
		);
		assert_eq!(
			decoded_size(
				&json!({"file": {"file_name": "a", "base64": "AA=="}}),
				&UPLOAD
			),
			1
		);
		assert!(check_cap(None, &UPLOAD).is_ok());
	}

	#[test]
	fn listed_file_fields_take_the_file_object() {
		let mut body = json!({
			"type": "object",
			"properties": {
				"file": {"type": "string", "description": "The bundle."},
				"cover": {"type": ["string", "null"]},
				"extras": {"type": "array", "items": {"type": "string"}},
				"name": {"type": "string"}
			}
		});
		rewrite_schema(&mut body, &UPLOAD);

		let mut file = file_schema();
		file["description"] = json!("The bundle.");
		assert_eq!(body["properties"]["file"], file);
		assert_eq!(body["properties"]["cover"], file_schema());
		assert_eq!(
			body["properties"]["extras"],
			json!({"type": "array", "items": file_schema()})
		);
		assert_eq!(body["properties"]["name"], json!({"type": "string"}));
	}

	#[test]
	fn uploads_are_audited_without_their_bytes() {
		let entry = Entry {
			tool: Tool::new("create_cosmetic", "", Arc::new(JsonObject::new())),
			method: Method::POST,
			path: "/cosmetics/{id}/create".to_owned(),
			params: vec![Param {
				name: "id".to_owned(),
				location: Location::Path,
				required: true
			}],
			body: true,
			gate: Gate::Signed,
			keys: false,
			player_only: true,
			confirm: None,
			spec: None
		};
		let caller = McpCaller {
			kind: Kind::Player,
			bits: 1,
			user_id: Some(7),
			api_token_id: None,
			limit_key: "user:7".to_owned(),
			grant: None,
			limits: None
		};
		let call = McpCall {
			tool: "create_cosmetic".to_owned(),
			client: Some("claude-code".to_owned()),
			client_version: Some("2.1".to_owned())
		};
		let arguments = json!({
			"id": 4,
			"body": {"file": {"file_name": "a.zip", "base64": STANDARD.encode([0u8; 12])}, "name": "Wings"}
		});
		let row = audit_entry(
			&entry,
			arguments.as_object().expect("an object"),
			&caller,
			&call,
			StatusCode::PAYLOAD_TOO_LARGE
		);

		assert_eq!(row.target, json!({"id": "4"}));
		assert_eq!(row.route, "/cosmetics/{id}/create");
		assert_eq!(row.method, "POST");
		assert_eq!(row.status, 413);
		assert_eq!(row.tool.as_deref(), Some("create_cosmetic"));
		assert_eq!(row.client_name.as_deref(), Some("claude-code"));
		assert_eq!(
			row.input["body"]["file"]["base64"],
			json!({"omitted": "file", "length": 12})
		);
		assert_eq!(row.input["body"]["name"], Value::from("Wings"));
	}
}
