use std::{
	collections::{HashMap, HashSet},
	sync::{LazyLock, RwLock}
};

use chrono::{DateTime, FixedOffset};
use entities::{
	prelude::*,
	sea_orm_active_enums::{
		SupportAttachmentKind,
		SupportAttachmentStorage,
		SupportAuthorKind,
		SupportChannel,
		SupportRequestKind,
		SupportRequestStatus,
		SupportResolution,
		SupportTestBuildOutcome,
		SupportTicketStatus
	},
	support_attachments,
	support_messages,
	support_requests,
	support_tickets
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	QueryFilter,
	QueryOrder,
	QuerySelect
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::{
	ApiState,
	support::player::SupportClient,
	v0::{
		account::{ClientKind, TokenAccess},
		websocket::{send_to_impersonations, structs::ClientBoundPacket}
	}
};

static LAUNCHERS: LazyLock<RwLock<HashMap<Uuid, HashSet<Uuid>>>> =
	LazyLock::new(|| RwLock::new(HashMap::new()));

fn has_launcher(owner: &Uuid) -> bool {
	LAUNCHERS
		.read()
		.is_ok_and(|launchers| launchers.contains_key(owner))
}

fn is_launcher(owner: &Uuid, connection_id: &Uuid) -> bool {
	LAUNCHERS.read().is_ok_and(|launchers| {
		launchers
			.get(owner)
			.is_some_and(|owned| owned.contains(connection_id))
	})
}

fn add_launcher(owner: Uuid, connection_id: Uuid) {
	if let Ok(mut launchers) = LAUNCHERS.write() {
		launchers.entry(owner).or_default().insert(connection_id);
	}
}

fn remove_launcher(owner: &Uuid, connection_id: &Uuid) {
	if !is_launcher(owner, connection_id) {
		return;
	}
	if let Ok(mut launchers) = LAUNCHERS.write()
		&& let Some(owned) = launchers.get_mut(owner)
	{
		owned.remove(connection_id);
		if owned.is_empty() {
			launchers.remove(owner);
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
	Any,
	Client(SupportClient)
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PlayerAttachment {
	pub id: Uuid,
	pub kind: SupportAttachmentKind,
	pub file_name: String,
	pub content_type: String,
	pub size_bytes: i64,
	pub gone: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub url: Option<String>
}

impl From<&support_attachments::Model> for PlayerAttachment {
	fn from(value: &support_attachments::Model) -> Self {
		let viewable = value.gone_at.is_none()
			&& value.storage == SupportAttachmentStorage::Stored
			&& value.s3_key.is_some()
			&& value.content_type.starts_with("image/");
		Self {
			id: value.id,
			kind: value.kind,
			file_name: value.file_name.clone(),
			content_type: value.content_type.clone(),
			size_bytes: value.size_bytes,
			gone: value.gone_at.is_some(),
			url: viewable.then(|| format!("/v1/support/attachments/{}/content", value.id))
		}
	}
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PlayerArticle {
	pub id: Uuid,
	pub title: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub category: Option<String>,
	pub url: String
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SupportPacketMessage {
	pub id: i64,
	pub ticket_id: Uuid,
	pub author_kind: SupportAuthorKind,
	pub author_name: Option<String>,
	pub channel: SupportChannel,
	pub content: Option<String>,
	pub deleted: bool,
	pub edited_at: Option<DateTime<FixedOffset>>,
	pub attachments: Vec<PlayerAttachment>,
	pub idempotency_key: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub merged_into_id: Option<Uuid>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub article: Option<PlayerArticle>,
	pub offers_fix: bool,
	pub created_at: DateTime<FixedOffset>
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SupportPacketTestBuild {
	pub id: Uuid,
	pub label: String,
	pub project: String,
	pub project_id: Uuid,
	pub file_name: String,
	pub sha256: String,
	pub size_bytes: i64,
	pub bad: bool,
	pub bad_reason: Option<String>,
	pub released_at: Option<DateTime<FixedOffset>>,
	pub expires_at: DateTime<FixedOffset>,
	pub page_url: Option<String>,
	pub uploaded_by_name: Option<String>,
	pub target_version: Option<String>,
	pub outcome: Option<SupportTestBuildOutcome>,
	pub asks_outcome: bool,
	pub sent_at: Option<DateTime<FixedOffset>>,
	pub created_at: DateTime<FixedOffset>
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SupportPacketRequest {
	pub id: Uuid,
	pub ticket_id: Uuid,
	pub kind: SupportRequestKind,
	pub status: SupportRequestStatus,
	pub attachment_id: Option<Uuid>,
	pub spark_url: Option<String>,
	pub message_id: Option<i64>,
	pub created_at: DateTime<FixedOffset>,
	pub fulfilled_at: Option<DateTime<FixedOffset>>
}

impl From<&support_requests::Model> for SupportPacketRequest {
	fn from(value: &support_requests::Model) -> Self {
		Self {
			id: value.id,
			ticket_id: value.ticket_id,
			kind: value.kind,
			status: value.status,
			attachment_id: value.attachment_id,
			spark_url: value.spark_url.clone(),
			message_id: value.message_id,
			created_at: value.created_at,
			fulfilled_at: value.fulfilled_at
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LinkNoticeKind {
	Linked,
	Unlinked
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SupportPacketNotice {
	pub kind: LinkNoticeKind,
	pub discord_name: String,
	pub text: String,
	pub discord_avatar: Option<String>,
	pub at: DateTime<FixedOffset>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub not_me_url: Option<String>
}

pub(super) fn ticket_updated(
	ticket: &support_tickets::Model,
	unread: u64
) -> ClientBoundPacket {
	ClientBoundPacket::SupportTicketUpdated {
		ticket_id: ticket.id,
		status: ticket.status,
		resolution: ticket.resolution,
		unread,
		escalated_at: ticket.escalated_at
	}
}

pub(super) async fn to_player(
	state: &ApiState,
	owner: Uuid,
	make: impl FnMut() -> ClientBoundPacket
) {
	send(state, owner, Target::Any, make).await;
}

pub(super) async fn to_client(
	state: &ApiState,
	owner: Uuid,
	client: SupportClient,
	make: impl FnMut() -> ClientBoundPacket
) -> bool {
	send(state, owner, Target::Client(client), make).await
}

async fn send(
	state: &ApiState,
	owner: Uuid,
	target: Target,
	mut make: impl FnMut() -> ClientBoundPacket
) -> bool {
	if target == Target::Client(SupportClient::Launcher) && !has_launcher(&owner) {
		return false;
	}
	let connection_ids = state
		.realtime
		.connections_by_owner
		.read()
		.await
		.get(&owner)
		.map(|connections| connections.iter().copied().collect::<Vec<_>>())
		.unwrap_or_default();
	let connections = state.realtime.connections.read().await;
	let mut delivered = false;
	for connection_id in connection_ids {
		let Some(connection) = connections.get(&connection_id) else {
			continue;
		};
		let wanted = match target {
			Target::Any => true,
			Target::Client(SupportClient::Game) => connection.kind == ClientKind::Game,
			Target::Client(SupportClient::Launcher) =>
				is_launcher(&owner, &connection_id),
		};
		if wanted && connection.access == TokenAccess::Player {
			delivered |= connection.tx.send(make()).is_ok();
		}
	}
	drop(connections);
	if target == Target::Any {
		send_to_impersonations(&state.realtime, owner, make).await;
	}
	delivered
}

pub(super) async fn client_connected(state: &ApiState, owner: Uuid) -> bool {
	let connection_ids = state
		.realtime
		.connections_by_owner
		.read()
		.await
		.get(&owner)
		.map(|connections| connections.iter().copied().collect::<Vec<_>>())
		.unwrap_or_default();
	let connections = state.realtime.connections.read().await;
	connection_ids.iter().any(|connection_id| {
		connections.get(connection_id).is_some_and(|connection| {
			connection.access == TokenAccess::Player
				&& (connection.kind == ClientKind::Game
					|| is_launcher(&owner, connection_id))
		})
	})
}

pub(super) fn status_unsolved(status: SupportTicketStatus) -> bool {
	matches!(
		status,
		SupportTicketStatus::Open
			| SupportTicketStatus::Pending
			| SupportTicketStatus::OnHold
	)
}

pub(super) fn resolution_label(
	resolution: Option<SupportResolution>
) -> Option<&'static str> {
	match resolution? {
		SupportResolution::BugFiled => Some("bug filed"),
		SupportResolution::NoReply => Some("no reply"),
		SupportResolution::KnownIssue => Some("known issue"),
		SupportResolution::Duplicate => Some("merged"),
		_ => None
	}
}

pub(in crate::api) struct OpenedConnection {
	pub(in crate::api) owner: Uuid,
	pub(in crate::api) connection_id: Uuid,
	pub(in crate::api) kind: ClientKind,
	pub(in crate::api) access: TokenAccess,
	pub(in crate::api) declared_launcher: bool,
	pub(in crate::api) first_game_connection: bool
}

pub(in crate::api) async fn on_connection_opened(
	state: &ApiState,
	opened: OpenedConnection
) {
	let owner = opened.owner;
	if opened.access != TokenAccess::Player {
		return;
	}
	if opened.declared_launcher && opened.kind == ClientKind::Other {
		add_launcher(owner, opened.connection_id);
		let connected = state.realtime.in_game(&owner).await;
		to_client(state, owner, SupportClient::Launcher, || {
			ClientBoundPacket::SupportGameConnected { connected }
		})
		.await;
	} else if opened.kind == ClientKind::Game && opened.first_game_connection {
		to_client(state, owner, SupportClient::Launcher, || {
			ClientBoundPacket::SupportGameConnected { connected: true }
		})
		.await;
	}
}

pub(in crate::api) async fn on_connection_closed(
	state: &ApiState,
	connection_id: Uuid,
	owner: Uuid,
	game_ended: bool
) {
	remove_launcher(&owner, &connection_id);
	if game_ended && has_launcher(&owner) && !state.realtime.in_game(&owner).await {
		to_client(state, owner, SupportClient::Launcher, || {
			ClientBoundPacket::SupportGameConnected { connected: false }
		})
		.await;
	}
}

pub(super) async fn latest_reply_id(
	db: &impl ConnectionTrait,
	ticket_id: Uuid
) -> Result<Option<i64>, DbErr> {
	SupportMessages::find()
		.select_only()
		.column(support_messages::Column::Id)
		.filter(support_messages::Column::TicketId.eq(ticket_id))
		.filter(support_messages::Column::Internal.eq(false))
		.filter(support_messages::Column::DeletedAt.is_null())
		.filter(support_messages::Column::AuthorKind.is_in([
			SupportAuthorKind::Staff,
			SupportAuthorKind::Agent,
			SupportAuthorKind::Auto
		]))
		.order_by_desc(support_messages::Column::Id)
		.into_tuple::<i64>()
		.one(db)
		.await
}

#[cfg(test)]
mod tests {
	use uuid::Uuid;

	use super::{add_launcher, has_launcher, is_launcher, remove_launcher};

	#[test]
	fn an_owner_has_a_launcher_until_the_last_one_closes() {
		let [owner, other, first, second] = [(); 4].map(|()| Uuid::now_v7());
		add_launcher(owner, first);
		add_launcher(owner, second);
		assert!(is_launcher(&owner, &first));
		assert!(!is_launcher(&other, &first));
		remove_launcher(&owner, &first);
		remove_launcher(&owner, &first);
		assert!(!is_launcher(&owner, &first));
		assert!(has_launcher(&owner));
		remove_launcher(&owner, &second);
		assert!(!has_launcher(&owner));
	}
}
