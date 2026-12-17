use entities::{
	prelude::*,
	sea_orm_active_enums::SupportIncidentStatus,
	support_incidents
};
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder};
use serde_json::{Value, json};

use crate::api::support::{bridge::BotReply, deliveries};

const STATUS: &str = "Status";

pub(super) struct Outage {
	text: String,
	status_url: Option<String>
}

fn sentence(text: &str) -> String {
	let text = text.trim();
	if text.ends_with(['.', '!', '?']) {
		text.to_owned()
	} else {
		format!("{text}.")
	}
}

fn line(incident: &support_incidents::Model, more: usize) -> String {
	let mut text = format!("Known issue right now: {}", sentence(&incident.title));
	let message = incident.public_message.trim();
	if !message.is_empty() {
		text.push(' ');
		text.push_str(message);
	}
	match more {
		0 => {}
		1 => text.push_str("\nThere is 1 more known issue."),
		more => text.push_str(&format!("\nThere are {more} more known issues."))
	}
	text
}

pub(super) async fn current(db: &impl ConnectionTrait) -> Result<Option<Outage>, DbErr> {
	let outages = SupportIncidents::find()
		.filter(support_incidents::Column::Status.eq(SupportIncidentStatus::Active))
		.filter(support_incidents::Column::Outage.eq(true))
		.order_by_desc(support_incidents::Column::CreatedAt)
		.all(db)
		.await?;
	let Some(newest) = outages.first() else {
		return Ok(None);
	};
	Ok(Some(Outage {
		text: line(newest, outages.len() - 1),
		status_url: newest
			.status_url
			.as_deref()
			.map(str::trim)
			.filter(|url| url.starts_with("https://") || url.starts_with("http://"))
			.map(str::to_owned)
	}))
}

impl Outage {
	pub(super) fn before(&self, text: &str) -> String {
		if text.is_empty() {
			self.text.clone()
		} else {
			format!("{}\n\n{text}", self.text)
		}
	}

	pub(super) fn status_row(&self) -> Option<Value> {
		let url = self.status_url.as_deref()?;
		Some(json!({
			"type": 1,
			"components": [deliveries::link_button(STATUS, url)],
		}))
	}

	pub(super) fn with_rows(&self, components: Value) -> Value {
		let mut rows = match components {
			Value::Array(rows) => rows,
			_ => Vec::new()
		};
		if let Some(row) = self.status_row() {
			rows.insert(0, row);
		}
		Value::Array(rows)
	}

	pub(super) fn wrap(&self, reply: BotReply) -> BotReply {
		if reply.flags.is_some() {
			return reply;
		}
		BotReply {
			content: Some(self.before(reply.content.as_deref().unwrap_or_default())),
			components: Some(self.with_rows(reply.components.unwrap_or(json!([])))),
			update: reply.update,
			ephemeral: reply.ephemeral,
			followup: reply.followup,
			flags: None
		}
	}
}
