use aide::transform::TransformOperation;
use axum::{
	Json,
	extract::{Path, State},
	http::StatusCode,
};
use uuid::Uuid;

use super::{AdminPlayerError, ViewPlayers, find_player};
use crate::api::{
	ApiState,
	v1::subscriptions::{SubscriptionView, of_player},
};

pub(super) fn doc(op: TransformOperation) -> TransformOperation {
	op.id("adminPlayerSubscriptions")
		.summary("List a player's subscriptions")
		.description(
			"The player's subscriptions, newest first, as PayNow last reported \
			 them, with whether each renews. Requires `VIEW_PLAYERS`.",
		)
		.tag("players")
		.response_with::<{ StatusCode::NOT_FOUND.as_u16() }, String, _>(|res| {
			res.description("No player with that UUID has signed in")
		})
}

#[tracing::instrument(level = "debug", skip(state, _auth))]
pub(super) async fn endpoint(
	State(state): State<ApiState>,
	_auth: ViewPlayers,
	Path(uuid): Path<Uuid>,
) -> Result<Json<Vec<SubscriptionView>>, AdminPlayerError> {
	let player = find_player(&state.database, uuid).await?;
	Ok(Json(of_player(&state.database, player.id).await?))
}
