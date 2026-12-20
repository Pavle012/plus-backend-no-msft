use std::{collections::HashMap, fmt::Write as _};

use aide::{
	axum::{ApiRouter, routing::get_with},
	transform::TransformOperation,
};
use axum::{
	body::{Body, Bytes},
	extract::{Query, State},
	http::{HeaderName, header},
	response::{IntoResponse, Response},
};
use chrono::Utc;
use entities::{
	gift_code, gift_code_export, gift_code_group, gift_code_redemption, prelude::*, user,
};
use futures::stream::try_unfold;
use sea_orm::{
	AccessMode, ActiveValue, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection,
	DatabaseTransaction, DbBackend, DbErr, EntityTrait, IsolationLevel, JoinType, QueryFilter,
	QueryOrder, QuerySelect, RelationTrait, Select, Set, Statement, TransactionTrait,
	prelude::{DateTimeWithTimeZone, Expr},
};
use serde_json::to_value;

use super::{
	EventError,
	gift_codes::{CodeFilter, Settings, groups_of, matching, matching_from},
};
use crate::api::{
	ApiState,
	permissions::{Caller, Require, perm},
};

const EXPORT_CHUNK: u64 = 5_000;
pub(in crate::api) const SKIPPED_HEADER: HeaderName =
	HeaderName::from_static("x-gift-codes-skipped");
const HEADER: &str = "code,name,group,recipient,status,redemptions,max_redemptions,\
	first_redeemed_by,first_redeemed_by_uuid,first_redeemed_at,starts_at,ends_at,\
	first_exported_at,created_at\r\n";

struct Cursor {
	db: DatabaseConnection,
	filter: CodeFilter,
	now: DateTimeWithTimeZone,
	after: i32,
	started: bool,
	groups: HashMap<i32, gift_code_group::Model>,
	export_id: i32,
	last_id: i32,
	generating: Vec<i32>,
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route(
		"/admin/gift-codes/export",
		get_with(self::export, self::export_doc),
	)
}

fn export_doc(op: TransformOperation) -> TransformOperation {
	op.id("exportGiftCodes")
		.summary("Export gift codes as CSV")
		.description(
			"Streams every gift code matching the list filters as a CSV file, \
			 oldest first, with who redeemed each first. It covers the codes \
			 that existed when it started, each as it is when its row is \
			 sent. Groups whose codes were still being \
			 made then are left out, `X-Gift-Codes-Skipped` says how many \
			 of those groups the filters would have included, and \
			 asking for one by `group_id` fails. \
			 The export is logged with how many rows went out and whether it \
			 finished, and codes get `first_exported_at` as they go out if they \
			 had none. The `code` column is written exactly as stored, so \
			 import it as text in a spreadsheet; other text columns that \
			 start like a formula get a leading `'`. Requires `MANAGE_EVENTS`.",
		)
		.tag("gift codes")
}

#[tracing::instrument(level = "debug", skip(state, auth))]
async fn export(
	State(state): State<ApiState>,
	auth: Require<{ perm::MANAGE_EVENTS }>,
	Query(filter): Query<CodeFilter>,
) -> Result<Response, EventError> {
	let now = Utc::now().fixed_offset();
	let snapshot = snapshot(&state.database).await?;
	let group = match filter.group_id {
		Some(id) => GiftCodeGroup::find_by_id(id).one(&snapshot).await?,
		None => None,
	};
	let (last_id, generating) = snapshot
		.query_one(Statement::from_string(
			DbBackend::Postgres,
			"SELECT COALESCE((SELECT MAX(id) FROM gift_code), 0) AS last_id, \
			 ARRAY(SELECT id FROM gift_code_group WHERE pending_codes > 0) AS generating",
		))
		.await?
		.map(|row| -> Result<(i32, Vec<i32>), DbErr> {
			Ok((row.try_get("", "last_id")?, row.try_get("", "generating")?))
		})
		.transpose()?
		.unwrap_or_default();
	if group
		.as_ref()
		.is_some_and(|group| generating.contains(&group.id))
	{
		return Err(EventError::StillGenerating);
	}
	let skipped = if filter.ungrouped {
		0
	} else {
		skipped_groups(&snapshot, &filter, now, &generating).await?
	};
	snapshot.commit().await?;
	let export_id = GiftCodeExport::insert(gift_code_export::ActiveModel {
		id: ActiveValue::NotSet,
		user_id: Set(match auth.0 {
			Caller::Player(player) => Some(player.id),
			Caller::Key { .. } => None,
		}),
		group_id: Set(group.as_ref().map(|group| group.id)),
		filters: Set(to_value(&filter)?),
		rows: Set(0),
		exported_at: ActiveValue::NotSet,
		completed_at: ActiveValue::NotSet,
	})
	.exec(&state.database)
	.await?
	.last_insert_id;

	let name = match &group {
		Some(group) => group
			.prefix
			.clone()
			.unwrap_or_else(|| format!("group-{}", group.id))
			.to_lowercase(),
		None => "all".to_owned(),
	};
	let filename = format!("gift-codes-{name}-{}.csv", now.format("%Y-%m-%d"));
	let cursor = Cursor {
		db: state.database.clone(),
		filter,
		now,
		after: 0,
		started: false,
		groups: HashMap::new(),
		export_id,
		last_id,
		generating,
	};

	Ok((
		[
			(header::CONTENT_TYPE, "text/csv; charset=utf-8".to_owned()),
			(
				header::CONTENT_DISPOSITION,
				format!("attachment; filename=\"{filename}\""),
			),
			(SKIPPED_HEADER, skipped.to_string()),
		],
		Body::from_stream(try_unfold(cursor, next_chunk)),
	)
		.into_response())
}

async fn snapshot(db: &DatabaseConnection) -> Result<DatabaseTransaction, DbErr> {
	db.begin_with_config(
		Some(IsolationLevel::RepeatableRead),
		Some(AccessMode::ReadOnly),
	)
	.await
}

async fn skipped_groups(
	db: &impl ConnectionTrait,
	filter: &CodeFilter,
	now: DateTimeWithTimeZone,
	generating: &[i32],
) -> Result<usize, DbErr> {
	let mut skipped = 0;
	for &group_id in generating {
		let in_group = gift_code::Column::GroupId.eq(group_id);
		let matches = matching(filter, now)
			.filter(in_group.clone())
			.select_only()
			.column(gift_code::Column::Id)
			.into_tuple::<i32>()
			.one(db)
			.await?
			.is_some();
		let empty = !matches
			&& GiftCode::find()
				.filter(in_group)
				.select_only()
				.column(gift_code::Column::Id)
				.into_tuple::<i32>()
				.one(db)
				.await?
				.is_none()
			&& matching_from(
				GiftCode::find().join(
					JoinType::RightJoin,
					gift_code::Relation::GiftCodeGroup.def(),
				),
				filter,
				now,
			)
			.filter(gift_code_group::Column::Id.eq(group_id))
			.filter(Expr::col((GiftCode, gift_code::Column::Id)).is_null())
			.select_only()
			.column(gift_code_group::Column::Id)
			.into_tuple::<i32>()
			.one(db)
			.await?
			.is_some();
		if matches || empty {
			skipped += 1;
		}
	}
	Ok(skipped)
}

fn exportable(cursor: &Cursor) -> Select<GiftCode> {
	matching(&cursor.filter, cursor.now)
		.filter(gift_code::Column::Id.lte(cursor.last_id))
		.filter(
			Condition::any()
				.add(gift_code::Column::GroupId.is_null())
				.add(gift_code::Column::GroupId.is_not_in(cursor.generating.clone())),
		)
}

async fn next_chunk(mut cursor: Cursor) -> Result<Option<(Bytes, Cursor)>, DbErr> {
	// One per chunk: held across the download, it would pin a connection for as
	// long as the client takes.
	let snapshot = snapshot(&cursor.db).await?;
	let codes = exportable(&cursor)
		.filter(gift_code::Column::Id.gt(cursor.after))
		.order_by_asc(gift_code::Column::Id)
		.limit(EXPORT_CHUNK)
		.all(&snapshot)
		.await?;
	let Some(last) = codes.last() else {
		snapshot.commit().await?;
		if cursor.started {
			GiftCodeExport::update_many()
				.col_expr(
					gift_code_export::Column::CompletedAt,
					Expr::value(Utc::now().fixed_offset()),
				)
				.filter(gift_code_export::Column::Id.eq(cursor.export_id))
				.exec(&cursor.db)
				.await?;
			return Ok(None);
		}
		cursor.started = true;
		return Ok(Some((Bytes::from_static(HEADER.as_bytes()), cursor)));
	};
	let last = last.id;
	let stamped = Utc::now().fixed_offset();

	let missing: Vec<&gift_code::Model> = codes
		.iter()
		.filter(|code| {
			code.group_id
				.is_some_and(|id| !cursor.groups.contains_key(&id))
		})
		.collect();
	cursor
		.groups
		.extend(groups_of(&snapshot, missing.into_iter()).await?);

	let chunk: Vec<i32> = codes.iter().map(|code| code.id).collect();
	let first_redemptions: HashMap<i32, (gift_code_redemption::Model, Option<user::Model>)> =
		GiftCodeRedemption::find()
			.filter(gift_code_redemption::Column::GiftCodeId.is_in(chunk.clone()))
			.distinct_on([gift_code_redemption::Column::GiftCodeId])
			.order_by_asc(gift_code_redemption::Column::GiftCodeId)
			.order_by_asc(gift_code_redemption::Column::RedeemedAt)
			.find_also_related(User)
			.all(&snapshot)
			.await?
			.into_iter()
			.map(|(redemption, player)| (redemption.gift_code_id, (redemption, player)))
			.collect();
	snapshot.commit().await?;

	let mut csv = String::new();
	if !cursor.started {
		csv.push_str(HEADER);
		cursor.started = true;
	}
	for code in &codes {
		let group = code.group_id.and_then(|id| cursor.groups.get(&id));
		let settings = Settings::of(code, group);
		let first = first_redemptions.get(&code.id);
		let player = first.and_then(|(_, player)| player.as_ref());
		let stamp =
			|at: Option<DateTimeWithTimeZone>| at.map(|at| at.to_rfc3339()).unwrap_or_default();
		let cells = [
			code.code.clone(),
			settings.name.clone(),
			group.map(|group| group.name.clone()).unwrap_or_default(),
			group
				.and_then(|group| group.recipient.clone())
				.unwrap_or_default(),
			settings
				.status(code.redemptions, cursor.now)
				.label()
				.to_owned(),
			code.redemptions.to_string(),
			settings
				.max_redemptions
				.map(|max| max.to_string())
				.unwrap_or_default(),
			player
				.and_then(|player| player.username.clone())
				.unwrap_or_default(),
			player
				.map(|player| player.minecraft_uuid.to_string())
				.unwrap_or_default(),
			stamp(first.map(|(redemption, _)| redemption.redeemed_at)),
			stamp(settings.starts_at),
			stamp(settings.ends_at),
			stamp(code.first_exported_at.or(Some(stamped))),
			code.created_at.to_rfc3339(),
		];
		let line = cells
			.iter()
			.enumerate()
			.map(|(index, cell)| {
				if index == 0 {
					csv_quoted(cell)
				} else {
					csv_cell(cell)
				}
			})
			.collect::<Vec<_>>()
			.join(",");
		let _ = write!(csv, "{line}\r\n");
	}
	GiftCode::update_many()
		.col_expr(gift_code::Column::FirstExportedAt, Expr::value(stamped))
		.filter(gift_code::Column::Id.is_in(chunk))
		.filter(gift_code::Column::FirstExportedAt.is_null())
		.exec(&cursor.db)
		.await?;
	GiftCodeExport::update_many()
		.col_expr(
			gift_code_export::Column::Rows,
			Expr::col(gift_code_export::Column::Rows)
				.add(i64::try_from(codes.len()).unwrap_or(i64::MAX)),
		)
		.filter(gift_code_export::Column::Id.eq(cursor.export_id))
		.exec(&cursor.db)
		.await?;
	cursor.after = last;

	Ok(Some((Bytes::from(csv), cursor)))
}

fn csv_cell(value: &str) -> String {
	if value.starts_with(['=', '+', '-', '@', '\t', '\r']) {
		csv_quoted(&format!("'{value}"))
	} else {
		csv_quoted(value)
	}
}

fn csv_quoted(value: &str) -> String {
	if value.contains([',', '"', '\r', '\n']) {
		format!("\"{}\"", value.replace('"', "\"\""))
	} else {
		value.to_owned()
	}
}
