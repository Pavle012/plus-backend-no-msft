use std::future::Future;

use serde_json::{Value, json};

const VIA: &str = "via";
const ACTION_VIA: &str = "action_via";
const MCP: &str = "mcp";

#[derive(Debug, Clone)]
pub(in crate::api) struct McpCall {
	pub(super) tool: String,
	pub(super) client: Option<String>,
	pub(super) client_version: Option<String>
}

tokio::task_local! {
	static CALL: McpCall;
}

pub(super) async fn within<F: Future>(call: McpCall, future: F) -> F::Output {
	CALL.scope(call, future).await
}

fn current() -> Option<McpCall> { CALL.try_with(McpCall::clone).ok() }

pub(in crate::api) fn active() -> bool { CALL.try_with(|_| ()).is_ok() }

pub(in crate::api) fn stamp_event(data: Value) -> Value { stamp(data) }

pub(in crate::api) fn stamp_history(data: Value) -> Value { stamp(data) }

pub(in crate::api) fn action_via(data: &Value) -> Option<&str> {
	data.get(ACTION_VIA)
		.or_else(|| data.get(VIA))
		.and_then(Value::as_str)
}

fn stamp(data: Value) -> Value {
	let Some(call) = current() else {
		return data;
	};
	let mut map = match data {
		Value::Object(map) => map,
		Value::Null => Default::default(),
		other => return other
	};
	if let Some(via) = map.insert(VIA.to_owned(), json!(MCP))
		&& via != json!(MCP)
	{
		map.insert(ACTION_VIA.to_owned(), via);
	}
	map.insert("client".to_owned(), json!(call.client));
	map.insert("client_version".to_owned(), json!(call.client_version));
	map.insert("tool".to_owned(), json!(call.tool));
	Value::Object(map)
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::{McpCall, action_via, stamp_event, stamp_history, within};

	fn call() -> McpCall {
		McpCall {
			tool: "post_support_staff_message".to_owned(),
			client: Some("claude-code".to_owned()),
			client_version: Some("2.1".to_owned())
		}
	}

	#[tokio::test]
	async fn writes_outside_mcp_are_left_alone() {
		assert_eq!(stamp_event(json!({"a": 1})), json!({"a": 1}));
		assert_eq!(
			stamp_history(json!({"via": "panel"})),
			json!({"via": "panel"})
		);
	}

	#[tokio::test]
	async fn mcp_writes_carry_the_client() {
		let (event, kept, history) = within(call(), async {
			(
				stamp_event(json!({"from": 3})),
				stamp_event(json!({"via": "takeover"})),
				stamp_history(json!({"via": "panel"}))
			)
		})
		.await;

		assert_eq!(event["via"], json!("mcp"));
		assert_eq!(event["from"], json!(3));
		assert_eq!(event["client"], json!("claude-code"));
		assert_eq!(event["tool"], json!("post_support_staff_message"));
		assert_eq!(kept["via"], json!("mcp"));
		assert_eq!(kept["action_via"], json!("takeover"));
		assert_eq!(action_via(&kept), Some("takeover"));
		assert_eq!(kept["client"], json!("claude-code"));
		assert_eq!(history["via"], json!("mcp"));
		assert_eq!(history["action_via"], json!("panel"));
		assert_eq!(history["client_version"], json!("2.1"));
	}
}
