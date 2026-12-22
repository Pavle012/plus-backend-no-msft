use std::collections::HashMap;

use aide::transform::TransformOperation;
use axum::{Json, extract::State};
use entities::{prelude::*, support_staff_status, user};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	QueryFilter,
	Set,
	sea_query::OnConflict
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::api::{
	ApiState,
	support::{
		SupportError,
		SupportResult,
		contacts,
		staff::{access::StaffGate, notify::MeGate}
	}
};

const MAX_CHARS: usize = 32;
const BLOCKED: &[char] = &['@', '<', '>', '*', '~', '`', '|', '\\', '[', ']', '#'];
const INVISIBLE: &[char] = &[
	'\u{00ad}', '\u{200b}', '\u{200c}', '\u{200d}', '\u{200e}', '\u{200f}', '\u{2028}',
	'\u{2029}', '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}', '\u{202e}', '\u{2060}',
	'\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}', '\u{feff}'
];

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct MyPublicName {
	account_name: String,
	public_name: Option<String>,
	shown_name: String
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct PutPublicName {
	public_name: Option<String>
}

pub(super) fn get_doc(op: TransformOperation) -> TransformOperation {
	op.id("getSupportMyPublicName")
		.summary("The name players see on your replies")
		.description(
			"`account_name` is your account's name. `public_name` is the name you \
			 picked for players, or null. `shown_name` is the one players see on \
			 Discord, in game and in the launcher: `public_name` when set, otherwise \
			 `account_name`. Requires `VIEW_SUPPORT`, `MANAGE_SUPPORT` or \
			 `SUPPORT_DEV`."
		)
		.tag("support")
}

pub(super) fn put_doc(op: TransformOperation) -> TransformOperation {
	op.id("putSupportMyPublicName")
		.summary("Set the name players see on your replies")
		.description(
			"`public_name` is trimmed and must be 1 to 32 characters, without @, <, >, \
			 *, ~, `, |, \\, [, ], #, line breaks or invisible characters. null \
			 clears it, so players see your account name again. It applies to replies \
			 sent from now on; Discord messages already sent keep the old name. `400` \
			 for a name that breaks these rules. Requires `VIEW_SUPPORT`, \
			 `MANAGE_SUPPORT` or `SUPPORT_DEV`."
		)
		.tag("support")
}

pub(in crate::api::support) fn check(name: &str) -> SupportResult<String> {
	let name = name.trim();
	let count = name.chars().count();
	if count == 0 || count > MAX_CHARS {
		return Err(SupportError::invalid(format!(
			"The name must be 1 to {MAX_CHARS} characters"
		)));
	}
	if name
		.chars()
		.any(|character| character.is_control() || INVISIBLE.contains(&character))
	{
		return Err(SupportError::invalid(
			"The name can't have line breaks or invisible characters"
		));
	}
	if name.chars().any(|character| BLOCKED.contains(&character)) {
		return Err(SupportError::invalid(
			"The name can't have @, <, >, *, ~, `, |, \\, [, ] or #"
		));
	}
	Ok(name.to_owned())
}

pub(in crate::api::support) async fn public_names(
	db: &impl ConnectionTrait,
	ids: impl IntoIterator<Item = i32>
) -> Result<HashMap<i32, String>, DbErr> {
	let mut ids: Vec<i32> = ids.into_iter().collect();
	ids.sort_unstable();
	ids.dedup();
	if ids.is_empty() {
		return Ok(HashMap::new());
	}
	Ok(SupportStaffStatus::find()
		.filter(support_staff_status::Column::UserId.is_in(ids))
		.filter(support_staff_status::Column::PublicName.is_not_null())
		.all(db)
		.await?
		.into_iter()
		.filter_map(|row| Some((row.user_id, row.public_name?)))
		.collect())
}

pub(in crate::api::support) async fn shown_name(
	db: &impl ConnectionTrait,
	user: &user::Model
) -> Result<String, DbErr> {
	Ok(public_names(db, [user.id])
		.await?
		.remove(&user.id)
		.unwrap_or_else(|| contacts::display_name(user)))
}

async fn mine(
	db: &impl ConnectionTrait,
	user: &user::Model
) -> Result<MyPublicName, DbErr> {
	let public_name = public_names(db, [user.id]).await?.remove(&user.id);
	let account_name = contacts::display_name(user);
	Ok(MyPublicName {
		shown_name: public_name.clone().unwrap_or_else(|| account_name.clone()),
		account_name,
		public_name
	})
}

pub(super) async fn get(
	State(state): State<ApiState>,
	StaffGate(staff): MeGate
) -> SupportResult<Json<MyPublicName>> {
	Ok(Json(mine(&state.database, &staff.user).await?))
}

pub(super) async fn put(
	State(state): State<ApiState>,
	StaffGate(staff): MeGate,
	Json(body): Json<PutPublicName>
) -> SupportResult<Json<MyPublicName>> {
	let public_name = body.public_name.as_deref().map(check).transpose()?;
	SupportStaffStatus::insert(support_staff_status::ActiveModel {
		user_id: Set(staff.user.id),
		notify: Set(json!({})),
		public_name: Set(public_name),
		..Default::default()
	})
	.on_conflict(
		OnConflict::column(support_staff_status::Column::UserId)
			.update_column(support_staff_status::Column::PublicName)
			.to_owned()
	)
	.exec_without_returning(&state.database)
	.await?;
	Ok(Json(mine(&state.database, &staff.user).await?))
}
