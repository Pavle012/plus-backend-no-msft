use std::net::IpAddr;

use aide::{
	OperationInput,
	axum::{ApiRouter, routing::post_with},
	transform::TransformOperation,
};
use axum::{
	Json,
	extract::{FromRequestParts, Path, State},
	http::request::Parts,
	response::Response,
};
use axum_client_ip::ClientIp;
use chrono::Utc;
use entities::{parties, party_members, prelude::*, user};
use jsonwebtoken::{Algorithm, Header, encode};
use schemars::JsonSchema;
use sea_orm::{ActiveModelTrait, DbErr, EntityTrait, Set};
use serde::{Deserialize, Serialize};
use tracing::warn;
use uuid::Uuid;

use super::{
	PartyError,
	models::{Party, VoicePass, VoiceProviderId, VoiceToken},
	roster::{party_view_in_sync, require_party, room_name},
};
use crate::api::{
	ApiState,
	eos::{EosClient, EosError},
	v0::account::AuthenticatedPlayer,
};

const PASS_AUDIENCE: &str = "polyplus-party-voice";
const PASS_TTL: chrono::Duration = chrono::Duration::minutes(10);
const VERIFICATION_TTL: chrono::Duration = chrono::Duration::hours(24);

pub(super) struct CallerIp(Option<IpAddr>);

impl OperationInput for CallerIp {
	fn operation_input(
		_ctx: &mut aide::generate::GenContext,
		_operation: &mut aide::openapi::Operation,
	) {
	}
}

impl FromRequestParts<ApiState> for CallerIp {
	type Rejection = Response;

	async fn from_request_parts(
		parts: &mut Parts,
		state: &ApiState,
	) -> Result<Self, Self::Rejection> {
		Ok(Self(
			ClientIp::from_request_parts(parts, state)
				.await
				.map(|ClientIp(ip)| ip)
				.ok(),
		))
	}
}

#[derive(Serialize)]
struct PassClaims {
	iss: String,
	aud: &'static str,
	sub: String,
	puid: String,
	party: String,
	iat: i64,
	exp: i64,
}

#[derive(Deserialize, JsonSchema)]
struct ProviderPath {
	provider: VoiceProviderId,
}

#[derive(Deserialize, JsonSchema)]
struct CredentialsRequest {
	room: String,
}

#[derive(Serialize, JsonSchema)]
#[serde(tag = "provider", rename_all = "snake_case")]
enum VoiceCredentials {
	EosRtc(VoiceToken),
	EosP2p(VoicePass),
}

fn credentials_doc(op: TransformOperation) -> TransformOperation {
	op.id("createVoiceCredentials")
		.summary("Get credentials for a voice room")
		.description(
			"Returns what the client needs to join `room` with `provider`. Only \
			 `party:<id>` rooms exist for now, and `provider` has to match the party's \
			 `voice_provider`. `eos_rtc` returns an EOS participant token and \
			 `eos_p2p` returns a signed pass, tagged by `provider`. Returns 409 \
			 `wrong_provider` when the party picked another provider and 409 \
			 `cant_join_voice` when the caller shares no provider with the members in \
			 voice. Limited to 10 per minute per provider.",
		)
		.tag("voice")
}

fn token_doc(op: TransformOperation) -> TransformOperation {
	op.id("createPartyVoiceToken")
		.summary("Get a token for your party's EOS voice room")
		.description(
			"Asks Epic Online Services for a participant token for the caller's party \
			 voice room. Only works while the party's voice transport is `rtc`. \
			 Kept for clients without the `voice_provider` feature, newer clients use \
			 `/v1/voice/eos_rtc/credentials`. \
			 Returns 503 `voice_unavailable` when voice is not configured on the \
			 backend or Epic fails, and the client should fall back to peer-to-peer \
			 voice. Limited to 10 per minute.",
		)
		.tag("party")
}

fn party_pass_doc(op: TransformOperation) -> TransformOperation {
	op.id("createPartyPass")
		.summary("Get a signed pass that proves party membership")
		.description(
			"Returns an RS256 JWT, signed with the key published at \
			 `/.well-known/jwks.json`, that proves the caller's EOS ProductUserId \
			 belongs to a member of their party. Any member can get one, whatever the \
			 party's voice provider, so it also covers scene sharing. It expires after \
			 10 minutes. Limited to 10 per minute.",
		)
		.tag("party")
}

fn pass_doc(op: TransformOperation) -> TransformOperation {
	op.id("createPartyVoicePass")
		.summary("Get a signed pass that proves party membership")
		.description(
			"The same as `POST /v1/party/pass`, under its older path. Limited to 10 \
			 per minute, shared with `/v1/party/pass`.",
		)
		.tag("party")
}

pub(super) fn router() -> ApiRouter<ApiState> {
	ApiRouter::new()
		.api_route(
			"/party/voice/token",
			post_with(self::token, self::token_doc),
		)
		.api_route("/party/pass", post_with(self::pass, self::party_pass_doc))
		.api_route("/party/voice/pass", post_with(self::pass, self::pass_doc))
		.api_route(
			"/voice/{provider}/credentials",
			post_with(self::credentials, self::credentials_doc),
		)
}

fn can_join_voice(view: &Party, player: Uuid) -> bool {
	view.members
		.iter()
		.any(|member| member.player == player && member.can_join_voice)
}

async fn lookup_and_store(
	state: &ApiState,
	eos: &EosClient,
	user: &user::Model,
) -> Result<Option<String>, LookupError> {
	let verified = eos
		.product_user_id(&state.client, &user.minecraft_uuid.to_string())
		.await?;

	let mut active: user::ActiveModel = user.clone().into();
	match &verified {
		Some(puid) => {
			if user
				.eos_product_user_id
				.as_ref()
				.is_some_and(|claimed| claimed != puid)
			{
				warn!(
					player = %user.minecraft_uuid,
					"Claimed EOS ProductUserId differs from Epic's, storing Epic's"
				);
			}
			active.eos_product_user_id = Set(Some(puid.clone()));
			active.eos_product_user_id_verified_at = Set(Some(Utc::now().into()));
		}
		None => active.eos_product_user_id_verified_at = Set(None),
	}
	if active.is_changed() {
		active.update(&state.database).await?;
	}

	Ok(verified)
}

#[derive(thiserror::Error, Debug)]
enum LookupError {
	#[error(transparent)]
	Eos(#[from] EosError),
	#[error(transparent)]
	Database(#[from] DbErr),
}

async fn verified_puid(
	state: &ApiState,
	user: &user::Model,
) -> Result<String, PartyError> {
	let previously_verified = user
		.eos_product_user_id_verified_at
		.and(user.eos_product_user_id.clone());
	let fresh = user
		.eos_product_user_id_verified_at
		.is_some_and(|at| Utc::now() - at.with_timezone(&Utc) < VERIFICATION_TTL);

	let Some(eos) = state.eos.as_ref().filter(|_| !fresh) else {
		return previously_verified.ok_or(PartyError::EosNotLinked);
	};

	match lookup_and_store(state, eos, user).await {
		Ok(Some(puid)) => Ok(puid),
		Ok(None) => Err(PartyError::EosNotLinked),
		Err(LookupError::Database(error)) => Err(error.into()),
		Err(LookupError::Eos(error)) => {
			warn!(player = %user.minecraft_uuid, "Unable to verify EOS ProductUserId: {error}");
			previously_verified.ok_or(PartyError::VoiceUnavailable)
		}
	}
}

pub(in crate::api) fn spawn_puid_verification(state: &ApiState, user_id: i32) {
	let Some(eos) = state.eos.clone() else {
		return;
	};
	let state = state.clone();

	tokio::spawn(async move {
		let user = match User::find_by_id(user_id).one(&state.database).await {
			Ok(Some(user)) => user,
			Ok(None) => return,
			Err(error) => {
				warn!("Unable to load player {user_id} to verify their PUID: {error}");
				return;
			}
		};

		match lookup_and_store(&state, &eos, &user).await {
			Ok(Some(_)) => {}
			Ok(None) => warn!(
				player = %user.minecraft_uuid,
				"Epic has no EOS ProductUserId for this player yet"
			),
			Err(error) => warn!(
				player = %user.minecraft_uuid,
				"Unable to verify EOS ProductUserId: {error}"
			),
		}
	});
}

#[tracing::instrument(level = "debug", skip(state))]
async fn token(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
	CallerIp(client_ip): CallerIp,
) -> Result<Json<VoiceToken>, PartyError> {
	let Some(eos) = state.eos.clone() else {
		return Err(PartyError::VoiceUnavailable);
	};
	if let Some(wait) = state.voice_token_limit.check(player.id).await {
		return Err(PartyError::RateLimited(wait));
	}

	let (party, membership) = require_party(&state, player.id).await?;
	let view = party_view_in_sync(&state, &party).await?;
	if view.voice_provider != VoiceProviderId::EosRtc {
		return Err(PartyError::TransportP2p);
	}
	if !can_join_voice(&view, player.minecraft_uuid) {
		return Err(PartyError::CantJoinVoice);
	}

	Ok(Json(
		issue_token(&state, &eos, &player, client_ip, &party, &membership).await?,
	))
}

async fn issue_token(
	state: &ApiState,
	eos: &EosClient,
	player: &user::Model,
	client_ip: Option<IpAddr>,
	party: &parties::Model,
	membership: &party_members::Model,
) -> Result<VoiceToken, PartyError> {
	let puid = verified_puid(state, player).await?;
	let room = room_name(party.id);
	let issued = eos
		.create_room_token(
			&state.client,
			&room,
			&puid,
			client_ip,
			membership.voice_hard_muted,
		)
		.await
		.map_err(|error| {
			warn!(player = %player.minecraft_uuid, "Unable to create EOS room token: {error}");
			PartyError::VoiceUnavailable
		})?;

	Ok(VoiceToken {
		room_name: room,
		client_base_url: issued.client_base_url,
		participant_token: issued.participant_token,
		issued_at: Utc::now(),
	})
}

#[tracing::instrument(level = "debug", skip(state))]
async fn pass(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
) -> Result<Json<VoicePass>, PartyError> {
	if let Some(wait) = state.voice_pass_limit.check(player.id).await {
		return Err(PartyError::RateLimited(wait));
	}
	let (party, _) = require_party(&state, player.id).await?;

	Ok(Json(issue_pass(&state, &player, &party).await?))
}

async fn issue_pass(
	state: &ApiState,
	player: &user::Model,
	party: &parties::Model,
) -> Result<VoicePass, PartyError> {
	let puid = verified_puid(state, player).await?;
	let issued_at = Utc::now();
	let expires_at = issued_at + PASS_TTL;

	let claims = PassClaims {
		iss: state.oidc_issuer.trim_end_matches('/').to_string(),
		aud: PASS_AUDIENCE,
		sub: player.minecraft_uuid.to_string(),
		puid,
		party: party.id.to_string(),
		iat: issued_at.timestamp(),
		exp: expires_at.timestamp(),
	};

	let mut header = Header::new(Algorithm::RS256);
	header.kid = Some(state.oidc_signing_key.kid.clone());
	let pass = encode(&header, &claims, &state.oidc_signing_key.encoding_key)?;

	Ok(VoicePass { pass, expires_at })
}

#[tracing::instrument(level = "debug", skip(state, request))]
async fn credentials(
	State(state): State<ApiState>,
	AuthenticatedPlayer(player): AuthenticatedPlayer,
	CallerIp(client_ip): CallerIp,
	Path(ProviderPath { provider }): Path<ProviderPath>,
	Json(request): Json<CredentialsRequest>,
) -> Result<Json<VoiceCredentials>, PartyError> {
	let limiter = match provider {
		VoiceProviderId::EosRtc => &state.voice_token_limit,
		VoiceProviderId::EosP2p | VoiceProviderId::Discord => &state.voice_pass_limit,
	};
	if let Some(wait) = limiter.check(player.id).await {
		return Err(PartyError::RateLimited(wait));
	}

	let (party, membership) = require_party(&state, player.id).await?;
	let room = request
		.room
		.strip_prefix("party:")
		.and_then(|id| Uuid::parse_str(id).ok());
	if room != Some(party.id) {
		return Err(PartyError::RoomNotFound);
	}

	let view = party_view_in_sync(&state, &party).await?;
	if view.voice_provider != provider {
		return Err(PartyError::WrongProvider);
	}
	if !can_join_voice(&view, player.minecraft_uuid) {
		return Err(PartyError::CantJoinVoice);
	}

	let credentials = match provider {
		VoiceProviderId::EosRtc => {
			let Some(eos) = state.eos.clone() else {
				return Err(PartyError::VoiceUnavailable);
			};
			VoiceCredentials::EosRtc(
				issue_token(&state, &eos, &player, client_ip, &party, &membership)
					.await?,
			)
		}
		VoiceProviderId::EosP2p => {
			VoiceCredentials::EosP2p(issue_pass(&state, &player, &party).await?)
		}
		VoiceProviderId::Discord => return Err(PartyError::WrongProvider),
	};
	Ok(Json(credentials))
}
