mod permissions;
mod admin_alerts;
mod admin_audit;
mod api_tokens;
mod buyer;
mod client_features;
mod docs;
mod eos;
mod impersonation;
mod lockouts;
mod mcp;
mod message_privacy;
mod metrics;
mod oauth;
mod rate_limit;
mod settings;
mod state;
mod support;
mod text_filter;
mod v0;
mod v1;

pub(crate) use self::{
	message_privacy::COLUMNS as SOCIAL_ENCRYPTED_COLUMNS,
	support::ENCRYPTED_COLUMNS as SUPPORT_ENCRYPTED_COLUMNS,
};

use std::{io, net::SocketAddr, process::exit, time::Duration};

use aide::{
	axum::ApiRouter,
	openapi::{
		ApiKeyLocation, Contact, License, OpenApi, SchemaObject, SecurityScheme, Server,
	},
	transform::TransformOpenApi,
};
use axum::{
	Extension,
	extract::Request,
	http::{HeaderName, Method, StatusCode, header},
	response::{IntoResponse, Response},
	serve::ListenerExt as _,
};
use schemars::{JsonSchema, schema_for};
use futures::future::try_join_all;
use tokio::{
	net::{TcpListener, TcpSocket},
	signal::unix::{SignalKind, signal},
	sync::watch,
	time::timeout,
};
use tower_http::{
	CompressionLevel,
	compression::{
		CompressionLayer, DefaultPredicate, Predicate as _, predicate::SizeAbove,
	},
	cors::CorsLayer,
	timeout::TimeoutLayer,
	trace::TraceLayer,
};

use crate::{
	api::{
		docs::{DocPage, DocVersion},
		rate_limit::RateLimitState,
		state::ApiState,
		support::{SupportBridgeAck, SupportBridgeEvent},
		v0::websocket::structs::{ClientBoundPacket, ServerBoundPacket},
	},
	commands::ServeArgs,
};

pub(crate) const INTERNAL_MESSAGE: &str = "Internal server error";
/// Brotli's own default is 11, its slowest level.
const COMPRESSION_QUALITY: i32 = 4;
/// Longest a request may run before plus answers 503 and drops its work.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Below this, compressing costs more than it saves.
const MIN_COMPRESSED_BYTES: u16 = 1024;
/// Clients all come back at once after a restart.
const LISTEN_BACKLOG: u32 = 4096;
/// How long open requests, then unsaved state, may hold up a shutdown.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(3);
const SAVE_GRACE: Duration = Duration::from_secs(10);

/// Turns an error into a response, logging rather than exposing the error
/// message whenever the status is a server error.
pub(crate) fn error_response<E: std::error::Error>(
	status: StatusCode,
	error: E,
) -> Response {
	if status.is_server_error() {
		tracing::error!(%status, error = %error, "request failed");
		(status, INTERNAL_MESSAGE).into_response()
	} else {
		(status, error.to_string()).into_response()
	}
}

/// For admin-only endpoints, which are trusted with the real message.
pub(crate) fn admin_error_response<E: std::error::Error>(
	status: StatusCode,
	error: E,
) -> Response {
	if status.is_server_error() {
		tracing::error!(%status, error = %error, "request failed");
	}
	(status, error.to_string()).into_response()
}

fn init_openapi_spec<'a>(
	spec: TransformOpenApi<'a>,
	version: DocVersion,
) -> TransformOpenApi<'a> {
	spec.version(&version.document_version())
		.title(&version.title())
		.summary("An API used as the backend of the Poly+ mod")
		.description(&format!(
			"This API provides all the backend services necessary for enabling the \
			 functionalities of the Poly+ mod, such as storing and serving cosmetic \
			 information.\n\nThis document only covers the {} endpoints; the other \
			 versions are documented separately.",
			version.label()
		))
		.license(License {
			name: "GNU Affero General Public License v3.0".to_string(),
			url: Some("https://www.gnu.org/licenses/agpl-3.0.html".to_string()),
			..Default::default()
		})
		.tos("https://polyfrost.org/legal/terms/")
		.contact(Contact {
			url: Some("https://polyfrost.org/contact/".to_string()),
			email: Some("contact@atmofrost.org".to_string()),
			..Default::default()
		})
		.server(Server {
			url: "https://plus.polyfrost.org".to_string(),
			description: Some("The production Poly+ backend".to_string()),
			..Default::default()
		})
		.server(Server {
			url: "https://plus-staging.polyfrost.org".to_string(),
			description: Some("The staging Poly+ backend".to_string()),
			..Default::default()
		})
		.server(Server {
			url: "http://localhost:8080".to_string(),
			description: Some("A development backend server".to_string()),
			..Default::default()
		})
		.security_scheme(
			v0::account::OPENAPI_SECURITY_NAME,
			SecurityScheme::Http {
				scheme: "bearer".to_string(),
				bearer_format: Some("paseto".to_string()),
				description: None,
				extensions: Default::default(),
			},
		)
		.security_scheme(
			api_tokens::OPENAPI_SECURITY_NAME,
			SecurityScheme::ApiKey {
				location: ApiKeyLocation::Header,
				name: api_tokens::TOKEN_HEADER.to_string(),
				description: Some(
					"An external service's token. It lifts the rate limit on the \
					 paths it is scoped to, and authenticates the service on \
					 endpoints guarded by the permissions it was issued with."
						.to_string(),
				),
				extensions: Default::default(),
			},
		)
}

pub(crate) async fn start(args: ServeArgs) {
	if !message_privacy::storage_allowed(&args) {
		exit(1);
	}
	let state = ApiState::new(&args).await;
	if let Some(addr) = args.metrics_addr {
		metrics::spawn(addr, state.clone());
	}
	v0::sessions::spawn_session_sweeper(state.clone());
	v0::bonuses::spawn_window_refresh(state.clone());
	v1::spawn_expiry_sweeper(state.clone());
	v1::resume_gift_code_generation(state.database.clone());
	v1::spawn_gift_code_revoke_sweeper(state.clone());
	v1::spawn_sync_sweeper(state.clone());
	v1::party::spawn_invite_sweeper(state.clone());
	v1::party::spawn_offline_sweep(state.clone());
	support::spawn_queue_sweeper(state.clone());
	support::spawn_upload_sweeper(state.clone());
	support::spawn_support_sweepers(state.clone());
	support::spawn_alert_watcher(state.clone());
	support::spawn_feed_worker(state.clone());
	support::spawn_kb_sync(state.clone());
	support::spawn_release_checks(state.clone());
	support::spawn_incident_worker(state.clone());
	support::spawn_test_build_sender(state.clone());
	support::spawn_outcome_asker(state.clone());
	support::spawn_wait_estimator(state.clone());
	support::spawn_issue_sync(state.clone());
	oauth::spawn_sweeper(state.clone());
	support::spawn_tracker(state.clone());
	v0::groups::messages::spawn_deleted_content_sweeper(state.clone());
	v0::social::encounters::spawn_encounter_tracker(state.clone());
	v0::social::custom_status::spawn_custom_status_sweeper(state.clone());

	let mut openapi_v0 = OpenApi::default();
	let v0 = v0::setup_router()
		.await
		.with_state(state.clone())
		.finish_api_with(&mut openapi_v0, |spec| init_openapi_spec(spec, docs::V0));

	let mut openapi_v1 = OpenApi::default();
	let v1 = ApiRouter::new()
		.nest(
			"/v1",
			v1::setup_router()
				.await
				.merge(support::router())
				.merge(oauth::staff_router()),
		)
		.merge(support::public_router())
		.merge(mcp::docs())
		.with_state(state.clone())
		.finish_api_with(&mut openapi_v1, |spec| init_openapi_spec(spec, docs::V1));

	// Manually add documentation for websockets because aide doesn't detect them
	for openapi in [&mut openapi_v0, &mut openapi_v1] {
		let components = openapi.components.get_or_insert_default();
		components.schemas.insert(
			ClientBoundPacket::schema_name().into_owned(),
			SchemaObject {
				json_schema: schema_for!(ClientBoundPacket),
				example: None,
				external_docs: None,
			},
		);
		components.schemas.insert(
			ServerBoundPacket::schema_name().into_owned(),
			SchemaObject {
				json_schema: schema_for!(ServerBoundPacket),
				example: None,
				external_docs: None,
			},
		);
	}

	let components = openapi_v1.components.get_or_insert_default();
	for (name, json_schema) in [
		(SupportBridgeEvent::schema_name(), schema_for!(SupportBridgeEvent)),
		(SupportBridgeAck::schema_name(), schema_for!(SupportBridgeAck)),
	] {
		components.schemas.insert(
			name.into_owned(),
			SchemaObject {
				json_schema,
				example: None,
				external_docs: None,
			},
		);
	}

	v1::index_actions(&[&openapi_v0, &openapi_v1]);
	let mcp = mcp::router(
		state.clone(),
		v0.clone().merge(v1.clone()),
		&[&openapi_v0, &openapi_v1]
	);

	// Final router object
	let mut app = v0.merge(v1).merge(mcp);

	// Add visual doc pages
	for (version, openapi) in [(docs::V0, &openapi_v0), (docs::V1, &openapi_v1)] {
		app = app.route(&version.spec_url(), docs::spec_route(openapi));

		for &page in DocPage::ALL {
			app = app.route(&version.page_url(page), docs::page_route(version, page));
		}
	}

	drop((openapi_v0, openapi_v1));

	let app = app
		.layer(axum::middleware::from_fn_with_state(
			state.clone(),
			admin_audit::layer,
		))
		.layer(axum::middleware::from_fn_with_state(
			RateLimitState {
				limits: state.request_limits.clone(),
				tokens: state.api_tokens.clone(),
			},
			rate_limit::limit_by_address,
		))
		.layer(Extension(args.client_ip_source))
		.layer(axum::middleware::from_fn(metrics::track_in_flight))
		// nginx waits on plus for up to a day, so without this a request that
		// queues for the database outlives the client that sent it, holding its
		// socket and memory. 503 tells game clients to back off.
		.layer(TimeoutLayer::with_status_code(
			StatusCode::SERVICE_UNAVAILABLE,
			REQUEST_TIMEOUT,
		))
		.layer(TraceLayer::new_for_http().make_span_with(|request: &Request| {
			tracing::debug_span!(
				"request",
				method = %request.method(),
				uri = %request.uri().path(),
				version = ?request.version()
			)
		})
		.on_failure(()))
		.layer(
			CompressionLayer::new()
				.quality(CompressionLevel::Precise(COMPRESSION_QUALITY))
				.compress_when(
					DefaultPredicate::new().and(SizeAbove::new(MIN_COMPRESSED_BYTES)),
				),
		)
		.layer(
			CorsLayer::new()
				.allow_origin(args.cors_origins)
				.allow_methods([
					Method::GET,
					Method::POST,
					Method::PUT,
					Method::PATCH,
					Method::DELETE,
				])
				.allow_headers([
					header::AUTHORIZATION,
					header::CONTENT_TYPE,
					HeaderName::from_static(v0::groups::ACT_AS_HEADER),
					HeaderName::from_static(support::CLIENT_HEADER),
				])
				.expose_headers([
					header::CONTENT_DISPOSITION,
					v1::GIFT_CODES_SKIPPED_HEADER,
				])
				// The dashboard's session cookie.
				.allow_credentials(true),
		);

	let mut listeners = Vec::new();
	for addr in &args.bind_addr {
		match listen(*addr) {
			Ok(listener) => {
				listeners.push(listener);
				tracing::info!(%addr, "binded to address");
			}
			Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
				tracing::warn!(%addr, %err, "skipping bind address, already in use");
			}
			Err(err) => panic!("Unable to bind on {addr}: {err}"),
		}
	}
	assert!(!listeners.is_empty(), "No socket addresses could be bound");

	// With connect info, or `ClientIpSource::ConnectInfo` (the default)
	// rejects every request instead of resolving an address.
	let make_service = app.into_make_service_with_connect_info::<SocketAddr>();
	let (stop, _) = watch::channel(false);
	let servers = try_join_all(listeners.into_iter().map(|listener| {
		let mut stopped = stop.subscribe();
		let server = axum::serve(
			listener.tap_io(|socket| {
				let _ = socket.set_nodelay(true);
			}),
			make_service.clone(),
		)
		.with_graceful_shutdown(async move {
			let _ = stopped.wait_for(|stopped| *stopped).await;
		});
		tokio::spawn(async move { server.await })
	}));
	tokio::pin!(servers);

	let mut terminated =
		signal(SignalKind::terminate()).expect("Unable to listen for SIGTERM");
	tokio::select! {
		served = &mut servers => {
			panic!("A server stopped on its own: {served:?}");
		}
		_ = terminated.recv() => {}
	}

	tracing::info!("Shutting down");
	stop.send_replace(true);
	if timeout(SHUTDOWN_GRACE, servers).await.is_err() {
		tracing::info!("Some requests were still open at shutdown");
	}
	if timeout(SAVE_GRACE, state.save_pending()).await.is_err() {
		tracing::warn!("Some player state was not saved before shutdown");
	}
}

fn listen(addr: SocketAddr) -> io::Result<TcpListener> {
	let socket = if addr.is_ipv4() {
		TcpSocket::new_v4()?
	} else {
		TcpSocket::new_v6()?
	};
	socket.set_reuseaddr(true)?;
	socket.bind(addr)?;
	socket.listen(LISTEN_BACKLOG)
}
