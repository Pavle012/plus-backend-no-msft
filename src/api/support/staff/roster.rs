use std::collections::HashMap;

use aide::transform::TransformOperation;
use axum::{Json, extract::State};
use chrono::{DateTime, FixedOffset, Utc};
use entities::{prelude::*, support_staff_status, user, user_role};
use schemars::JsonSchema;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use serde::Serialize;
use uuid::Uuid;

use crate::api::{
	ApiState,
	permissions::{flags, perm},
	support::{SupportResult, contacts, ownership, staff::access::StaffGate}
};

const SUPPORT_BITS: u64 = perm::ADMINISTRATOR
	| perm::VIEW_SUPPORT
	| perm::MANAGE_SUPPORT
	| perm::MANAGE_SUPPORT_RULES
	| perm::ASSIGN_SUPPORT
	| perm::SUPPORT_DEV;

pub(super) type RosterGate =
	StaffGate<{ perm::VIEW_SUPPORT | perm::MANAGE_SUPPORT | perm::MANAGE_SUPPORT_RULES }>;

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct StaffMember {
	id: i32,
	name: String,
	uuid: Uuid,
	permissions: u64,
	away: bool,
	away_until: Option<DateTime<FixedOffset>>,
	away_note: Option<String>,
	claims: u64
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Roster {
	items: Vec<StaffMember>
}

pub(super) fn list_doc(op: TransformOperation) -> TransformOperation {
	op.id("listSupportStaff")
		.summary("People who work support")
		.description(
			"Everyone whose roles hold a support permission or `ADMINISTRATOR`, by \
			 name, for the Assign picker and project maintainers. `uuid` is the \
			 Minecraft UUID, for the head. `permissions` keeps only `ADMINISTRATOR`, \
			 `VIEW_SUPPORT`, `MANAGE_SUPPORT`, `MANAGE_SUPPORT_RULES`, `ASSIGN_SUPPORT` \
			 and `SUPPORT_DEV`. `claims` counts claimed tickets waiting on that person. \
			 Blacklisted accounts are left out. Requires `VIEW_SUPPORT`, \
			 `MANAGE_SUPPORT` or `MANAGE_SUPPORT_RULES`."
		)
		.tag("support")
}

pub(super) async fn list(
	State(state): State<ApiState>,
	_staff: RosterGate
) -> SupportResult<Json<Roster>> {
	let db = &state.database;
	let roles: HashMap<i32, u64> = Role::find()
		.all(db)
		.await?
		.iter()
		.map(|role| (role.id, flags(role) & SUPPORT_BITS))
		.filter(|(_, bits)| *bits != 0)
		.collect();
	if roles.is_empty() {
		return Ok(Json(Roster { items: Vec::new() }));
	}
	let mut bits: HashMap<i32, u64> = HashMap::new();
	for member in UserRole::find()
		.filter(user_role::Column::RoleId.is_in(roles.keys().copied()))
		.all(db)
		.await?
	{
		*bits.entry(member.user_id).or_default() |=
			roles.get(&member.role_id).copied().unwrap_or(0);
	}
	let ids: Vec<i32> = bits.keys().copied().collect();
	let users = User::find()
		.filter(user::Column::Id.is_in(ids.clone()))
		.filter(user::Column::Blacklisted.eq(false))
		.all(db)
		.await?;
	let statuses: HashMap<i32, support_staff_status::Model> = SupportStaffStatus::find()
		.filter(support_staff_status::Column::UserId.is_in(ids.clone()))
		.all(db)
		.await?
		.into_iter()
		.map(|status| (status.user_id, status))
		.collect();
	let claims = ownership::waiting_claims_of(db, &ids).await?;
	let now = Utc::now();
	let mut items: Vec<StaffMember> = users
		.iter()
		.map(|user| {
			let status = statuses.get(&user.id);
			let away_until = status
				.and_then(|status| status.away_until)
				.filter(|until| *until > now);
			StaffMember {
				id: user.id,
				name: contacts::display_name(user),
				uuid: user.minecraft_uuid,
				permissions: bits.get(&user.id).copied().unwrap_or(0),
				away: away_until.is_some(),
				away_note: away_until
					.and(status.and_then(|status| status.away_note.clone())),
				away_until,
				claims: claims.get(&user.id).copied().unwrap_or(0)
			}
		})
		.collect();
	items.sort_by(|a, b| {
		a.name
			.to_lowercase()
			.cmp(&b.name.to_lowercase())
			.then(a.id.cmp(&b.id))
	});
	Ok(Json(Roster { items }))
}
