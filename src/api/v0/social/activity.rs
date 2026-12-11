use std::{
	collections::{BTreeMap, HashMap, HashSet},
	net::IpAddr,
	time::{Duration, Instant},
};

use chrono::{DateTime, DurationRound, FixedOffset, TimeDelta, Utc};
use entities::{game_sessions, player_last_seen, player_profiles, prelude::*, user};
use sea_orm::{
	ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder,
	QuerySelect,
};
use tracing::warn;
use uuid::Uuid;

use crate::api::{
	ApiState,
	state::{Activity, ActivityKind, ConnectionId, EndedActivity},
	text_filter,
	v0::social::presence::{PresenceCause, presence_changed},
};

const MAX_HOST_LEN: usize = 253;
const MAX_DETAIL_CHARS: usize = 40;

pub(crate) async fn last_seen_of(
	db: &impl ConnectionTrait,
	user_ids: Vec<i32>,
) -> Result<HashMap<i32, DateTime<FixedOffset>>, DbErr> {
	if user_ids.is_empty() {
		return Ok(HashMap::new());
	}
	let hidden = PlayerProfiles::find()
		.filter(player_profiles::Column::UserId.is_in(user_ids.clone()))
		.filter(player_profiles::Column::ShowRecentActivity.eq(false))
		.select_only()
		.column(player_profiles::Column::UserId)
		.into_tuple::<i32>()
		.all(db)
		.await?
		.into_iter()
		.collect::<HashSet<_>>();
	Ok(PlayerLastSeen::find()
		.filter(player_last_seen::Column::UserId.is_in(user_ids))
		.all(db)
		.await?
		.into_iter()
		.filter(|row| !hidden.contains(&row.user_id))
		.map(|row| {
			let at = row.last_seen_at;
			(
				row.user_id,
				at.duration_trunc(TimeDelta::minutes(1)).unwrap_or(at),
			)
		})
		.collect())
}

pub(crate) async fn shows_activity(
	db: &impl ConnectionTrait,
	user_id: i32,
) -> Result<bool, DbErr> {
	Ok(PlayerProfiles::find_by_id(user_id)
		.one(db)
		.await?
		.is_none_or(|profile| profile.show_recent_activity))
}

fn host_of(server: &str) -> Option<String> {
	let server = server.trim();
	if server.is_empty() || server.len() > MAX_HOST_LEN + 8 {
		return None;
	}
	let host = if let Some(rest) = server.strip_prefix('[') {
		rest.split(']').next()?
	} else if server.matches(':').count() == 1 {
		server.split(':').next()?
	} else {
		server
	};
	let host = host.trim_end_matches('.').to_ascii_lowercase();
	(!host.is_empty() && host.len() <= MAX_HOST_LEN).then_some(host)
}

fn is_private(ip: IpAddr) -> bool {
	match ip {
		IpAddr::V4(ip) => {
			let [first, second, ..] = ip.octets();
			ip.is_private()
				|| ip.is_loopback()
				|| ip.is_link_local()
				|| ip.is_unspecified()
				|| ip.is_broadcast()
				|| ip.is_documentation()
				|| (first == 100 && (second & 0xC0) == 64)
		}
		IpAddr::V6(ip) => {
			ip.is_loopback()
				|| ip.is_unspecified()
				|| ip.is_unique_local()
				|| ip.is_unicast_link_local()
				|| ip
					.to_ipv4_mapped()
					.is_some_and(|mapped| is_private(IpAddr::V4(mapped)))
		}
	}
}

fn public_host(server: &str) -> Option<String> {
	let host = host_of(server)?;
	if let Ok(ip) = host.parse::<IpAddr>() {
		return (!is_private(ip)).then_some(host);
	}
	(host.contains('.') && !host.ends_with(".local") && !host.ends_with(".lan"))
		.then_some(host)
}

fn network_name<'a>(
	networks: &'a BTreeMap<String, String>,
	host: &str,
) -> Option<&'a str> {
	networks
		.iter()
		.filter(|(domain, _)| {
			host == domain.as_str()
				|| host
					.strip_suffix(domain.as_str())
					.is_some_and(|prefix| prefix.ends_with('.'))
		})
		.max_by_key(|(domain, _)| domain.len())
		.map(|(_, name)| name.as_str())
}

fn label(kind: ActivityKind, name: Option<&str>) -> String {
	match kind {
		ActivityKind::Menu => "In the menus".to_owned(),
		ActivityKind::Singleplayer => "In Singleplayer".to_owned(),
		ActivityKind::Hosted | ActivityKind::Lan => "In a world".to_owned(),
		ActivityKind::Multiplayer => name.map_or_else(
			|| "In multiplayer".to_owned(),
			|name| format!("Playing {name}"),
		),
	}
}

fn clean_detail(state: &ApiState, detail: Option<&str>) -> Option<String> {
	let detail = detail?.trim();
	(!detail.is_empty()
		&& detail.chars().count() <= MAX_DETAIL_CHARS
		&& !detail.chars().any(char::is_control)
		&& text_filter::check(&state.settings.get().text_filter, detail).is_ok())
	.then(|| detail.to_owned())
}

async fn hosted_until(
	db: &impl ConnectionTrait,
	user_id: i32,
) -> Result<Option<DateTime<Utc>>, DbErr> {
	Ok(GameSessions::find()
		.filter(game_sessions::Column::HostId.eq(user_id))
		.filter(game_sessions::Column::ExpiresAt.gt(Utc::now()))
		.order_by_desc(game_sessions::Column::ExpiresAt)
		.one(db)
		.await?
		.map(|session| session.expires_at.with_timezone(&Utc)))
}

async fn load_hosted_until(state: &ApiState, user_id: i32) -> Option<DateTime<Utc>> {
	match hosted_until(&state.database, user_id).await {
		Ok(until) => until,
		Err(error) => {
			warn!("Unable to look up hosted sessions: {error}");
			None
		}
	}
}

pub(crate) struct ActivityUpdate<'a> {
	pub(crate) kind: Option<ActivityKind>,
	pub(crate) server: Option<&'a str>,
	pub(crate) detail: Option<&'a str>,
}

pub(crate) async fn set_activity(
	state: &ApiState,
	player: &user::Model,
	connection: ConnectionId,
	update: ActivityUpdate<'_>,
	limited: bool,
) {
	let ActivityUpdate {
		kind,
		server,
		detail,
	} = update;
	let host = server
		.filter(|_| kind == Some(ActivityKind::Multiplayer))
		.and_then(public_host);
	let name = host.as_deref().and_then(|host| {
		network_name(&state.settings.get().social.activity_networks, host)
			.map(str::to_owned)
	});
	let server_key = name.clone().or(host);
	let detail = clean_detail(state, detail);
	let hosted = if kind == Some(ActivityKind::Hosted) {
		Some(load_hosted_until(state, player.id).await)
	} else {
		None
	};

	let now = Utc::now();
	let window = Duration::from_secs(state.settings.get().social.online_debounce_secs);
	let resumed = state
		.realtime
		.friend_presence
		.lock()
		.ended_activities
		.remove(&player.minecraft_uuid)
		.filter(|ended| {
			Some(ended.kind) == kind
				&& ended.host == server_key
				&& ended.ended_at.elapsed() < window
		})
		.map(|ended| ended.started_at);
	let changed = state
		.realtime
		.player_runtime
		.write()
		.await
		.get_mut(&player.minecraft_uuid)
		.is_some_and(|runtime| {
			let activity = kind.map(|kind| {
				let started_at = runtime
					.activity
					.as_ref()
					.filter(|current| {
						current.kind == kind && runtime.activity_host == server_key
					})
					.map(|current| current.started_at)
					.or(resumed)
					.unwrap_or(now);
				Activity {
					kind,
					label: label(kind, name.as_deref()),
					name: name.clone(),
					detail: detail.clone(),
					started_at,
					joinable: false,
				}
			});
			let mut changed = runtime.activity != activity;
			if let Some(hosted) = hosted {
				changed |= runtime.hosted_until != hosted;
				runtime.hosted_until = hosted;
			}
			runtime.activity = activity;
			runtime.activity_host = server_key.clone();
			runtime.activity_connection = Some(connection);
			changed
		});
	if changed && !limited {
		presence_changed(state, player.minecraft_uuid, PresenceCause::Override).await;
	}
}

pub(crate) async fn refresh_hosted(state: &ApiState, host: &user::Model) {
	let hosted = load_hosted_until(state, host.id).await;
	let changed = state
		.realtime
		.player_runtime
		.write()
		.await
		.get_mut(&host.minecraft_uuid)
		.is_some_and(|runtime| {
			let changed = runtime.hosted_until != hosted
				&& runtime
					.activity
					.as_ref()
					.is_some_and(|activity| activity.kind == ActivityKind::Hosted);
			runtime.hosted_until = hosted;
			changed
		});
	if changed {
		presence_changed(state, host.minecraft_uuid, PresenceCause::Override).await;
	}
}

pub(crate) async fn connection_closed(
	state: &ApiState,
	owner: Uuid,
	connection: ConnectionId,
) {
	let ended = state
		.realtime
		.player_runtime
		.write()
		.await
		.get_mut(&owner)
		.filter(|runtime| runtime.activity_connection == Some(connection))
		.and_then(|runtime| {
			runtime.activity_connection = None;
			let host = runtime.activity_host.take();
			let activity = runtime.activity.take()?;
			Some(EndedActivity {
				kind: activity.kind,
				host,
				started_at: activity.started_at,
				ended_at: Instant::now(),
			})
		});
	if let Some(ended) = ended {
		remember_ended(state, owner, Some(ended));
		presence_changed(state, owner, PresenceCause::Override).await;
	}
}

pub(crate) async fn owner_disconnected(state: &ApiState, owner: Uuid) {
	let ended = state
		.realtime
		.player_runtime
		.read()
		.await
		.get(&owner)
		.filter(|runtime| !runtime.live)
		.and_then(|runtime| {
			let activity = runtime.activity.as_ref()?;
			Some(EndedActivity {
				kind: activity.kind,
				host: runtime.activity_host.clone(),
				started_at: activity.started_at,
				ended_at: Instant::now(),
			})
		});
	remember_ended(state, owner, ended);
}

fn remember_ended(state: &ApiState, owner: Uuid, ended: Option<EndedActivity>) {
	let window = Duration::from_secs(state.settings.get().social.online_debounce_secs);
	let mut presence = state.realtime.friend_presence.lock();
	presence
		.ended_activities
		.retain(|_, ended| ended.ended_at.elapsed() < window);
	if let Some(ended) = ended {
		presence.ended_activities.insert(owner, ended);
	}
}

pub(crate) async fn set_visible(state: &ApiState, owner: Uuid, show_activity: bool) {
	let changed = state
		.realtime
		.player_runtime
		.write()
		.await
		.get_mut(&owner)
		.is_some_and(|runtime| {
			let changed = runtime.show_activity != show_activity;
			runtime.show_activity = show_activity;
			changed
		});
	if changed {
		presence_changed(state, owner, PresenceCause::Override).await;
	}
}
