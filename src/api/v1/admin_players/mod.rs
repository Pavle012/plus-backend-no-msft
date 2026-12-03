mod activity;
mod inventory;
mod links;
mod orders;
mod social;
mod subscriptions;
mod summary;

use aide::{
	OperationIo,
	axum::{
		ApiRouter,
		routing::{delete_with, get_with, put_with},
	},
};
use axum::{
	http::StatusCode,
	response::{IntoResponse, Response},
};
use entities::{
	prelude::*,
	transaction,
	user,
};
use sea_orm::{ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, QueryFilter};
use uuid::Uuid;

use super::{
	analytics::AnalyticsError,
	store::{PlayerRef, players_by_id},
};
use crate::database::PURCHASE_PROVIDERS;
use crate::api::{
	ApiState,
	admin_error_response,
	permissions::{Require, perm},
};

type ViewPlayers = Require<{ perm::VIEW_PLAYERS }>;
type ManagePlayers = Require<{ perm::MANAGE_PLAYERS }>;

#[derive(thiserror::Error, Debug, OperationIo)]
pub enum AdminPlayerError {
	#[error("No player with that UUID has signed in")]
	UnknownPlayer,
	#[error("{0}")]
	Missing(&'static str),
	#[error("{0}")]
	Invalid(&'static str),
	#[error("{0}")]
	Conflict(&'static str),
	#[error(transparent)]
	Period(#[from] AnalyticsError),
	#[error("Database error: {0}")]
	Database(#[from] DbErr),
}

impl IntoResponse for AdminPlayerError {
	fn into_response(self) -> Response {
		admin_error_response(
			match self {
				Self::UnknownPlayer | Self::Missing(_) => StatusCode::NOT_FOUND,
				Self::Period(_) | Self::Invalid(_) => StatusCode::BAD_REQUEST,
				Self::Conflict(_) => StatusCode::CONFLICT,
				Self::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
			},
			self,
		)
	}
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route("/admin/players/{uuid}", get_with(summary::endpoint, summary::doc))
		.api_route(
			"/admin/players/{uuid}/inventory",
			get_with(inventory::endpoint, inventory::doc),
		)
		.api_route("/admin/players/{uuid}/orders", get_with(orders::endpoint, orders::doc))
		.api_route("/admin/players/{uuid}/social", get_with(social::endpoint, social::doc))
		.api_route("/admin/players/{uuid}/groups", get_with(social::groups, social::groups_doc))
		.api_route(
			"/admin/players/{uuid}/groups/{group_id}",
			delete_with(social::leave_group, social::leave_group_doc),
		)
		.api_route(
			"/admin/players/{uuid}/friends/{other}",
			delete_with(social::unfriend, social::unfriend_doc),
		)
		.api_route(
			"/admin/players/{uuid}/blocks/{other}",
			delete_with(social::unblock, social::unblock_doc),
		)
		.api_route(
			"/admin/players/{uuid}/friend-requests/{id}",
			delete_with(social::cancel_request, social::cancel_request_doc),
		)
		.api_route("/admin/players/{uuid}/invites", put_with(social::set_invites, social::set_invites_doc))
		.api_route(
			"/admin/players/{uuid}/links/{provider}",
			put_with(links::link, links::link_doc).delete_with(links::unlink, links::unlink_doc),
		)
		.api_route(
			"/admin/players/{uuid}/subscriptions",
			get_with(subscriptions::endpoint, subscriptions::doc)
				.post_with(subscriptions::create, subscriptions::create_doc),
		)
		.api_route(
			"/admin/players/{uuid}/activity",
			get_with(activity::endpoint, activity::doc),
		)
}

async fn find_player(db: &impl ConnectionTrait, uuid: Uuid) -> Result<user::Model, AdminPlayerError> {
	User::find()
		.filter(user::Column::MinecraftUuid.eq(uuid))
		.one(db)
		.await?
		.ok_or(AdminPlayerError::UnknownPlayer)
}

/// Purchases the player received or paid for.
fn purchases_of(player_id: i32) -> Condition {
	Condition::all()
		.add(transaction::Column::Provider.is_in(PURCHASE_PROVIDERS))
		.add(
			Condition::any()
				.add(transaction::Column::PlayerId.eq(player_id))
				.add(transaction::Column::Buyer.eq(player_id)),
		)
}
