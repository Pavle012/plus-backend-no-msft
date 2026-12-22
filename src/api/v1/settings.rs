//! Lets administrators change server settings without a restart.

use aide::axum::{ApiRouter, routing::get_with};
use axum::{
	Json,
	extract::{Query, State},
};
use serde_json::{Value, json};

use crate::api::{
	ApiState,
	permissions::{Caller, Require, perm},
	settings::{Settings, SettingsError},
	support::{
		history::{self, ReasonQuery},
		pointer, tracker
	},
};

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new().api_route(
		"/admin/settings",
		get_with(self::get, |op| {
			op.id("getServerSettings")
				.summary("Get the server settings")
				.tag("settings")
		})
		.patch_with(self::update, |op| {
			op.id("updateServerSettings")
				.summary("Change server settings")
				.description(
					"Takes a JSON merge patch of the settings, so only the fields sent \
					 change, and returns the settings now in force. `reason` (at most \
					 500 characters) is stored on the support settings history rows the \
					 change writes.",
				)
				.tag("settings")
		}),
	)
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
async fn get(
	State(state): State<ApiState>,
	_auth: Require<{ perm::ADMINISTRATOR }>,
) -> Json<Settings> {
	Json(Settings::clone(&state.settings.get()))
}

#[tracing::instrument(level = "debug", skip(state))]
async fn update(
	State(state): State<ApiState>,
	Require(staff, _): Require<{ perm::ADMINISTRATOR }>,
	Query(query): Query<ReasonQuery>,
	Json(patch): Json<Value>,
) -> Result<Json<Settings>, SettingsError> {
	let reason = query.cleaned()?;
	let (before, settings) = state.settings.update(patch)?;
	pointer::notify_config(&state, &before, &settings);
	tracker::settings_changed(&state, &before, &settings);
	tracing::info!(by = %staff, ?settings, "Changed server settings");
	let actor = match &staff {
		Caller::Player(player) => Some(player.id),
		Caller::Key { .. } => None,
	};
	let via = if actor.is_some() { "panel" } else { "api" };
	let data = history::with_reason(json!({ "via": via }), reason);
	history::record_or_log(&state, &before, &settings, actor, data).await;
	Ok(Json(Settings::clone(&settings)))
}
