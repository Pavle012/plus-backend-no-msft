use std::collections::HashMap;

use chrono::{DateTime, FixedOffset};
use entities::prelude::*;
use schemars::JsonSchema;
use sea_orm::{DbBackend, EntityTrait, FromQueryResult, Statement};
use serde::Serialize;
use serde_json::Value;

use super::list::RowData;
use crate::api::{
	ApiState,
	support::{
		SupportResult,
		count_comment::{LOADER_KEYS, MINECRAFT_KEYS, capitalized, text_of},
		staff::{issues::public_value, views::open_json},
		test_builds::recorded_version
	}
};

const TOP: usize = 5;

const TICKETS_SQL: &str = concat!(
	"WITH links AS (SELECT l.ticket_id FROM github_issues g ",
	"JOIN support_ticket_issues l ON l.issue_id = g.support_issue_id WHERE g.id = $1 ",
	"UNION SELECT k.id FROM github_issues g JOIN github_repos r ON r.id = g.repo_id ",
	"JOIN support_incidents i ON ",
	incident_url_matches!(),
	" JOIN support_tickets k ON k.incident_id = i.id WHERE g.id = $1) ",
	"SELECT k.id, k.created_at, k.client_info, k.log_summary, ",
	"(c.blocked_until > now() OR COALESCE(u.blacklisted, false)) IS TRUE AS blocked ",
	"FROM links x JOIN support_tickets k ON k.id = x.ticket_id ",
	"LEFT JOIN support_contacts c ON c.id = k.contact_id ",
	"LEFT JOIN \"user\" u ON u.id = c.user_id ORDER BY k.created_at, k.id"
);

const FIELDS: [&str; 8] = [
	"mod_version",
	"minecraft",
	"loader",
	"os",
	"renderer",
	"gpu",
	"launcher",
	"instance_type"
];

#[derive(Debug, FromQueryResult)]
struct TicketRow {
	created_at: DateTime<FixedOffset>,
	client_info: Option<Value>,
	log_summary: Option<Value>,
	blocked: bool
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct EnvironmentValue {
	value: String,
	tickets: usize
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct EnvironmentField {
	field: &'static str,
	top: Vec<EnvironmentValue>,
	other: usize
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Environments {
	tickets: usize,
	blocked_left_out: usize,
	fields: Vec<EnvironmentField>,
	first_version: Option<String>,
	last_version: Option<String>
}

fn field_of(counts: HashMap<String, usize>, field: &'static str) -> Option<EnvironmentField> {
	if counts.is_empty() {
		return None;
	}
	let mut values: Vec<(String, usize)> = counts.into_iter().collect();
	values.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
	let other = values.iter().skip(TOP).map(|(_, count)| count).sum();
	values.truncate(TOP);
	Some(EnvironmentField {
		field,
		top: values
			.into_iter()
			.map(|(value, tickets)| EnvironmentValue { value, tickets })
			.collect(),
		other
	})
}

fn values_of(
	info: Option<&Value>,
	summary: Option<&Value>,
	mod_ids: &[String]
) -> [Option<String>; 8] {
	let sources = [info, summary];
	let text = |keys: &[&str]| text_of(&sources, keys).and_then(|text| public_value(text, &[]));
	[
		recorded_version(info, summary, mod_ids).and_then(|version| public_value(&version, &[])),
		text(&MINECRAFT_KEYS),
		text(&LOADER_KEYS).map(|loader| capitalized(&loader)),
		text(&["os"]),
		text(&["renderer"]),
		text(&["gpu"]),
		text(&["launcher"]),
		text(&["instance_type"])
	]
}

pub(super) async fn environments(
	state: &ApiState,
	row: &RowData
) -> SupportResult<Option<Environments>> {
	let db = &state.database;
	let tickets = TicketRow::find_by_statement(Statement::from_sql_and_values(
		DbBackend::Postgres,
		TICKETS_SQL,
		[row.id.into()]
	))
	.all(db)
	.await?;
	let (blocked, tickets): (Vec<TicketRow>, Vec<TicketRow>) =
		tickets.into_iter().partition(|ticket| ticket.blocked);
	if tickets.is_empty() {
		return Ok(None);
	}
	let fixed_mod = match row.support_issue_id {
		Some(id) => SupportIssues::find_by_id(id)
			.one(db)
			.await?
			.and_then(|issue| issue.fixed_mod_id),
		None => None
	};
	let mod_ids: Vec<String> = match (fixed_mod, row.project_id) {
		(Some(id), _) => vec![id],
		(None, Some(project)) => SupportProjects::find_by_id(project)
			.one(db)
			.await?
			.map(|project| project.mod_ids)
			.unwrap_or_default(),
		(None, None) => Vec::new()
	};
	let cipher = state.support_runtime.cipher()?;
	let mut counts: Vec<HashMap<String, usize>> = FIELDS.iter().map(|_| HashMap::new()).collect();
	let mut versions: Vec<(DateTime<FixedOffset>, String)> = Vec::new();
	for ticket in &tickets {
		let info = open_json(cipher, ticket.client_info.clone()).ok().flatten();
		let summary = open_json(cipher, ticket.log_summary.clone()).ok().flatten();
		let values = values_of(info.as_ref(), summary.as_ref(), &mod_ids);
		if let Some(version) = &values[0] {
			versions.push((ticket.created_at, version.clone()));
		}
		for (index, value) in values.into_iter().enumerate() {
			if let (Some(value), Some(field)) = (value, counts.get_mut(index)) {
				*field.entry(value).or_default() += 1;
			}
		}
	}
	versions.sort_by_key(|(at, _)| *at);
	Ok(Some(Environments {
		tickets: tickets.len(),
		blocked_left_out: blocked.len(),
		fields: FIELDS
			.iter()
			.zip(counts)
			.filter_map(|(field, counts)| field_of(counts, field))
			.collect(),
		first_version: versions.first().map(|(_, version)| version.clone()),
		last_version: versions.last().map(|(_, version)| version.clone())
	}))
}
