use std::{
	collections::HashMap,
	fmt,
	net::Ipv4Addr,
	sync::Mutex,
	time::{Duration, Instant}
};

use aes_gcm::{Aes128Gcm, KeyInit, Nonce, aead::Aead};
use base64::{
	Engine as _,
	alphabet,
	engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig}
};
use chrono::{TimeDelta, Utc};
use entities::{
	prelude::*,
	sea_orm_active_enums::SupportLinkApprovalStatus,
	support_alerts,
	support_link_approvals,
	support_push_subscriptions,
	support_tickets
};
use hmac::{Hmac, Mac};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode, errors::Error as JwtError};
use reqwest::{
	Client,
	ClientBuilder,
	Error as RequestError,
	StatusCode,
	Url,
	header::{AUTHORIZATION, CONTENT_ENCODING, CONTENT_TYPE},
	redirect::Policy
};
use rustls::crypto::ring::kx_group::SECP256R1;
use schemars::JsonSchema;
use sea_orm::{
	ActiveValue::Set,
	ColumnTrait,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	QueryFilter,
	QuerySelect,
	sea_query::{Expr, OnConflict}
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_value, json, to_vec};
use sha2::Sha256;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use uuid::Uuid;

use crate::{
	api::{
		ApiState,
		permissions::{has, perm, roles_of, union},
		support::{
			alerts,
			feed,
			persona,
			staff::access::{Ownership, SupportStaff, ownership_of}
		}
	},
	commands::ServeArgs
};

const B64URL: GeneralPurpose = GeneralPurpose::new(
	&alphabet::URL_SAFE,
	GeneralPurposeConfig::new()
		.with_encode_padding(false)
		.with_decode_padding_mode(DecodePaddingMode::Indifferent)
);
const PKCS8_PREFIX: [u8; 36] = [
	0x30, 0x81, 0x87, 0x02, 0x01, 0x00, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce,
	0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x04,
	0x6d, 0x30, 0x6b, 0x02, 0x01, 0x01, 0x04, 0x20
];
const PKCS8_PUBLIC: [u8; 5] = [0xa1, 0x44, 0x03, 0x42, 0x00];
const POINT_LEN: usize = 65;
const SCALAR_LEN: usize = 32;
const AUTH_LEN: usize = 16;
const RECORD_SIZE: u32 = 4096;
const HEADER_LEN: usize = 16 + 4 + 1 + POINT_LEN;
const TAG_LEN: usize = 16;
const TTL_SECS: &str = "86400";
const JWT_HOURS: i64 = 12;
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_ENDPOINT: usize = 2048;
pub(super) const FOLD: Duration = Duration::from_secs(5 * 60);
const LINK_APPROVAL_KIND: &str = "link_approval";
pub(super) const STAFF_BITS: u64 =
	perm::VIEW_SUPPORT | perm::MANAGE_SUPPORT | perm::SUPPORT_DEV;
const PUSH_BITS: u64 = STAFF_BITS | perm::MANAGE_ISSUES;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(in crate::api) enum PushKind {
	NewTicket,
	OwnerReply,
	Assigned,
	Mention,
	Escalation,
	ReleaseWarning,
	Overdue,
	DeliveryFailed,
	Alert,
	TestBuildResult,
	IssueAlert,
	AdminAlert
}

impl PushKind {
	fn needs_manage(self) -> bool {
		matches!(
			self,
			Self::NewTicket
				| Self::Assigned
				| Self::ReleaseWarning
				| Self::Overdue
				| Self::DeliveryFailed
		)
	}

	fn text(self, number: i64) -> String {
		match self {
			Self::NewTicket => format!("Ticket #{number} is up for grabs."),
			Self::OwnerReply => format!("New reply on ticket #{number}."),
			Self::Assigned => format!("Ticket #{number} was assigned to you."),
			Self::Mention => format!("You were mentioned on ticket #{number}."),
			Self::Escalation => format!("Ticket #{number} was escalated to you."),
			Self::ReleaseWarning =>
				format!("Ticket #{number} goes back up for grabs in 6 h."),
			Self::Overdue => format!("Ticket #{number} is still waiting for an owner."),
			Self::DeliveryFailed =>
				format!("A reply on ticket #{number} couldn't be delivered on Discord."),
			Self::Alert => "Something in the support feed needs a look.".to_owned(),
			Self::TestBuildResult =>
				format!("A player answered about the test build on ticket #{number}."),
			Self::IssueAlert => "An issue you can see needs a look.".to_owned(),
			Self::AdminAlert => "An admin action needs a look.".to_owned()
		}
	}
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct PushAction {
	action: &'static str,
	title: &'static str,
	method: &'static str,
	path: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	body: Option<Value>,
	done: String,
	#[serde(skip)]
	admin_only: bool
}

impl PushAction {
	fn claim(ticket: &support_tickets::Model) -> Self {
		Self {
			action: "claim",
			title: "Claim",
			method: "POST",
			path: format!("/admin/support/tickets/{}/claim", ticket.id),
			body: None,
			done: format!("Claimed #{}", ticket.number),
			admin_only: false
		}
	}

	fn decide(approval_id: Uuid, approve: bool) -> Self {
		Self {
			action: if approve { "approve" } else { "deny" },
			title: if approve { "Approve" } else { "Deny" },
			method: "PUT",
			path: format!("/admin/support/link-approvals/{approval_id}"),
			body: Some(json!({ "decision": if approve { "approve" } else { "deny" } })),
			done: if approve { "Approved" } else { "Denied" }.to_owned(),
			admin_only: false
		}
	}

	fn reconfirm(incident_id: &str) -> Self {
		Self {
			action: "reconfirm",
			title: "Re-confirm",
			method: "POST",
			path: format!("/admin/support/incidents/{incident_id}/overflow/confirm"),
			body: None,
			done: "Re-confirmed".to_owned(),
			admin_only: true
		}
	}
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(in crate::api) struct NewTicketPush {
	pub(in crate::api) enabled: bool,
	pub(in crate::api) projects: Vec<Uuid>
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub(in crate::api) struct NotifyPrefs {
	pub(in crate::api) new_ticket: NewTicketPush,
	pub(in crate::api) owner_reply: bool,
	pub(in crate::api) assigned: bool,
	pub(in crate::api) mention: bool,
	pub(in crate::api) escalation: bool,
	pub(in crate::api) release_warning: bool,
	pub(in crate::api) overdue: bool,
	pub(in crate::api) delivery_failed: bool,
	pub(in crate::api) alert: bool,
	pub(in crate::api) test_build_result: bool,
	pub(in crate::api) issue_alert: bool,
	pub(in crate::api) admin_alert: bool
}

impl Default for NotifyPrefs {
	fn default() -> Self {
		Self {
			new_ticket: NewTicketPush::default(),
			owner_reply: true,
			assigned: true,
			mention: true,
			escalation: true,
			release_warning: true,
			overdue: true,
			delivery_failed: true,
			alert: true,
			test_build_result: true,
			issue_alert: true,
			admin_alert: true
		}
	}
}

impl NotifyPrefs {
	pub(in crate::api) fn from_stored(value: &Value) -> Self {
		from_value(value.clone()).unwrap_or_default()
	}

	pub(in crate::api) fn allows(&self, kind: PushKind, projects: &[Uuid]) -> bool {
		match kind {
			PushKind::NewTicket =>
				self.new_ticket.enabled
					&& (self.new_ticket.projects.is_empty()
						|| projects
							.iter()
							.any(|project| self.new_ticket.projects.contains(project))),
			PushKind::OwnerReply => self.owner_reply,
			PushKind::Assigned => self.assigned,
			PushKind::Mention => self.mention,
			PushKind::Escalation => self.escalation,
			PushKind::ReleaseWarning => self.release_warning,
			PushKind::Overdue => self.overdue,
			PushKind::DeliveryFailed => self.delivery_failed,
			PushKind::Alert => self.alert,
			PushKind::TestBuildResult => self.test_build_result,
			PushKind::IssueAlert => self.issue_alert,
			PushKind::AdminAlert => self.admin_alert
		}
	}
}

#[derive(Debug, Clone, Serialize)]
struct Message {
	kind: PushKind,
	title: String,
	body: String,
	ticket_id: Option<Uuid>,
	number: Option<i64>,
	alert_id: Option<Uuid>,
	alert_kind: Option<String>,
	audit_id: Option<i64>,
	url: Option<String>,
	folded: u32,
	#[serde(skip_serializing_if = "Option::is_none")]
	link_approval_id: Option<Uuid>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	actions: Vec<PushAction>,
	#[serde(skip_serializing_if = "Option::is_none")]
	badge: Option<u64>
}

impl Message {
	fn ticket(kind: PushKind, ticket: &support_tickets::Model, body: String) -> Self {
		let actions = match kind {
			PushKind::NewTicket | PushKind::Overdue
				if ownership_of(ticket) != Ownership::Agent =>
				vec![PushAction::claim(ticket)],
			_ => Vec::new()
		};
		Self {
			kind,
			title: format!("Ticket #{}", ticket.number),
			body,
			ticket_id: Some(ticket.id),
			number: Some(ticket.number),
			alert_id: None,
			alert_kind: None,
			audit_id: None,
			url: None,
			folded: 0,
			link_approval_id: None,
			actions,
			badge: None
		}
	}

	fn alert(alert: &support_alerts::Model) -> Self {
		let actions = match alert.data.get("incident_id").and_then(Value::as_str) {
			Some(incident_id) if alert.kind == alerts::OVERFLOW_RECONFIRM =>
				vec![PushAction::reconfirm(incident_id)],
			_ => Vec::new()
		};
		Self {
			kind: PushKind::Alert,
			title: "Support alert".to_owned(),
			body: alerts::describe(alert),
			ticket_id: None,
			number: None,
			alert_id: Some(alert.id),
			alert_kind: Some(alert.kind.clone()),
			audit_id: None,
			url: None,
			folded: 0,
			link_approval_id: None,
			actions,
			badge: None
		}
	}

	fn link_approval(
		ticket: &support_tickets::Model,
		approval: &support_link_approvals::Model,
		minutes: i64
	) -> Self {
		Self {
			kind: PushKind::Alert,
			title: format!("Ticket #{}", ticket.number),
			body: format!(
				"{} wants to send a link to {}. If nobody approves it in {minutes} min, \
				 the reply goes out without it.",
				persona::name(ticket),
				approval.host
			),
			ticket_id: Some(ticket.id),
			number: Some(ticket.number),
			alert_id: None,
			alert_kind: Some(LINK_APPROVAL_KIND.to_owned()),
			audit_id: None,
			url: None,
			folded: 0,
			link_approval_id: Some(approval.id),
			actions: vec![
				PushAction::decide(approval.id, true),
				PushAction::decide(approval.id, false),
			],
			badge: None
		}
	}

	fn admin_alert(alert: &support_alerts::Model) -> Self {
		Self {
			kind: PushKind::AdminAlert,
			title: "Admin alert".to_owned(),
			audit_id: alert.data.get("audit_id").and_then(Value::as_i64),
			..Self::alert(alert)
		}
	}
}

#[derive(Debug, Clone)]
pub(super) enum Audience {
	User(i32),
	Users(Vec<i32>),
	Subscribers
}

#[derive(Debug)]
pub(super) enum Job {
	Ticket {
		audience: Audience,
		kind: PushKind,
		ticket: Box<support_tickets::Model>,
		body: Option<String>
	},
	Alert(Box<support_alerts::Model>),
	LinkApprovals {
		ticket: Box<support_tickets::Model>,
		approval_ids: Vec<Uuid>
	},
	Notice {
		kind: PushKind,
		user_id: i32,
		title: String,
		body: String,
		url: String
	},
	Flush {
		user_id: i32,
		ticket_id: Uuid
	}
}

struct Vapid {
	public_key: String,
	key: EncodingKey,
	subject: String
}

#[derive(Serialize)]
struct VapidClaims<'a> {
	aud: &'a str,
	exp: i64,
	sub: &'a str
}

#[derive(thiserror::Error, Debug)]
pub(super) enum PushError {
	#[error("the subscription keys are invalid")]
	BadKeys,
	#[error("the push message is too long")]
	TooLong,
	#[error("the endpoint isn't a usable URL")]
	BadEndpoint,
	#[error("unable to sign the VAPID token: {0}")]
	Sign(#[from] JwtError),
	#[error("unable to reach the push service: {0}")]
	Request(#[from] RequestError)
}

enum Sent {
	Delivered,
	Gone,
	Refused(StatusCode)
}

pub(in crate::api) struct WebPush {
	vapid: Option<Vapid>,
	client: Client,
	jobs: UnboundedSender<Job>,
	receiver: Mutex<Option<UnboundedReceiver<Job>>>
}

impl fmt::Debug for WebPush {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("WebPush")
			.field("configured", &self.vapid.is_some())
			.finish_non_exhaustive()
	}
}

impl WebPush {
	pub(in crate::api) fn from_args(args: &ServeArgs) -> Self {
		let public = args.support_vapid_public_key.trim();
		let private = args.support_vapid_private_key.expose().trim();
		let subject = args.support_vapid_subject.trim();
		let vapid = if public.is_empty() && private.is_empty() {
			None
		} else {
			match vapid(public, private, subject) {
				Ok(vapid) => Some(vapid),
				Err(problem) => {
					tracing::error!(problem, "Web Push for support staff is off");
					None
				}
			}
		};
		let (jobs, receiver) = unbounded_channel();
		Self {
			vapid,
			client: ClientBuilder::new()
				.https_only(true)
				.redirect(Policy::none())
				.timeout(SEND_TIMEOUT)
				.build()
				.expect("Unable to build the Web Push client"),
			jobs,
			receiver: Mutex::new(Some(receiver))
		}
	}

	pub(in crate::api) fn configured(&self) -> bool { self.vapid.is_some() }

	pub(in crate::api) fn public_key(&self) -> Option<&str> {
		self.vapid.as_ref().map(|vapid| vapid.public_key.as_str())
	}

	pub(super) fn take_jobs(&self) -> Option<UnboundedReceiver<Job>> {
		self.receiver
			.lock()
			.ok()
			.and_then(|mut receiver| receiver.take())
	}

	pub(super) fn queue(&self, job: Job) {
		if self.vapid.is_some() {
			let _ = self.jobs.send(job);
		}
	}

	pub(super) fn ticket(
		&self,
		audience: Audience,
		kind: PushKind,
		ticket: &support_tickets::Model,
		body: Option<String>
	) {
		self.queue(Job::Ticket {
			audience,
			kind,
			ticket: Box::new(ticket.clone()),
			body
		});
	}

	pub(super) fn notice(&self, user_id: i32, title: &str, body: String, url: String) {
		self.notice_of(PushKind::Alert, user_id, title, body, url);
	}

	pub(in crate::api) fn notice_of(
		&self,
		kind: PushKind,
		user_id: i32,
		title: &str,
		body: String,
		url: String
	) {
		self.queue(Job::Notice {
			kind,
			user_id,
			title: title.to_owned(),
			body,
			url
		});
	}

	pub(super) fn link_approvals(
		&self,
		ticket: &support_tickets::Model,
		approval_ids: &[Uuid]
	) {
		if !approval_ids.is_empty() {
			self.queue(Job::LinkApprovals {
				ticket: Box::new(ticket.clone()),
				approval_ids: approval_ids.to_vec()
			});
		}
	}

	pub(super) fn alert(&self, alert: &support_alerts::Model) {
		if alert.resolved_at.is_none() && alerts::pushes(&alert.kind) {
			self.queue(Job::Alert(Box::new(alert.clone())));
		}
	}

	async fn post(
		&self,
		subscription: &support_push_subscriptions::Model,
		payload: &[u8]
	) -> Result<Sent, PushError> {
		let Some(vapid) = &self.vapid else {
			return Ok(Sent::Refused(StatusCode::SERVICE_UNAVAILABLE));
		};
		let url = endpoint_url(&subscription.endpoint).ok_or(PushError::BadEndpoint)?;
		let audience = url.origin().ascii_serialization();
		let token = encode(
			&Header::new(Algorithm::ES256),
			&VapidClaims {
				aud: &audience,
				exp: (Utc::now() + TimeDelta::hours(JWT_HOURS)).timestamp(),
				sub: &vapid.subject
			},
			&vapid.key
		)?;
		let ua_public = B64URL
			.decode(subscription.p256dh.as_bytes())
			.map_err(|_| PushError::BadKeys)?;
		let auth = B64URL
			.decode(subscription.auth.as_bytes())
			.map_err(|_| PushError::BadKeys)?;
		let body = encrypt(&ua_public, &auth, payload)?;
		let response = self
			.client
			.post(url)
			.header("TTL", TTL_SECS)
			.header("Urgency", "normal")
			.header(CONTENT_ENCODING, "aes128gcm")
			.header(CONTENT_TYPE, "application/octet-stream")
			.header(
				AUTHORIZATION,
				format!("vapid t={token}, k={}", vapid.public_key)
			)
			.body(body)
			.send()
			.await?;
		let status = response.status();
		Ok(if status.is_success() {
			Sent::Delivered
		} else if matches!(status, StatusCode::NOT_FOUND | StatusCode::GONE) {
			Sent::Gone
		} else {
			Sent::Refused(status)
		})
	}
}

pub(in crate::api) fn notify(
	state: &ApiState,
	user_id: i32,
	kind: PushKind,
	ticket: &support_tickets::Model
) {
	state
		.support_runtime
		.push()
		.ticket(Audience::User(user_id), kind, ticket, None);
}

fn vapid(public: &str, private: &str, subject: &str) -> Result<Vapid, &'static str> {
	let public_point = B64URL
		.decode(public)
		.map_err(|_| "SUPPORT_VAPID_PUBLIC_KEY must be base64url")?;
	if !valid_point(&public_point) {
		return Err("SUPPORT_VAPID_PUBLIC_KEY must be an uncompressed P-256 public key");
	}
	let scalar = B64URL
		.decode(private)
		.map_err(|_| "SUPPORT_VAPID_PRIVATE_KEY must be base64url")?;
	if scalar.len() != SCALAR_LEN {
		return Err("SUPPORT_VAPID_PRIVATE_KEY must be a 32-byte P-256 private key");
	}
	if !(subject.starts_with("mailto:") || subject.starts_with("https://")) {
		return Err("SUPPORT_VAPID_SUBJECT must be a mailto: or https: URL");
	}
	let mut der = Vec::with_capacity(PKCS8_PREFIX.len() + SCALAR_LEN + 5 + POINT_LEN);
	der.extend_from_slice(&PKCS8_PREFIX);
	der.extend_from_slice(&scalar);
	der.extend_from_slice(&PKCS8_PUBLIC);
	der.extend_from_slice(&public_point);
	let key = EncodingKey::from_ec_der(&der);
	encode(
		&Header::new(Algorithm::ES256),
		&VapidClaims {
			aud: "https://example.com",
			exp: Utc::now().timestamp(),
			sub: subject
		},
		&key
	)
	.map_err(|_| "the SUPPORT_VAPID_* keys don't form a P-256 key pair")?;
	Ok(Vapid {
		public_key: B64URL.encode(&public_point),
		key,
		subject: subject.to_owned()
	})
}

fn valid_point(point: &[u8]) -> bool {
	point.len() == POINT_LEN && point.first() == Some(&4)
}

pub(super) fn endpoint_url(endpoint: &str) -> Option<Url> {
	if endpoint.len() > MAX_ENDPOINT {
		return None;
	}
	let url = Url::parse(endpoint).ok()?;
	if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
		return None;
	}
	let host = url.host_str()?.to_ascii_lowercase();
	let public = host.contains('.')
		&& !host.starts_with('[')
		&& host.parse::<Ipv4Addr>().is_err()
		&& ![".localhost", ".internal", ".local"]
			.iter()
			.any(|suffix| host.ends_with(suffix));
	public.then_some(url)
}

pub(super) fn valid_keys(p256dh: &str, auth: &str) -> bool {
	let point = B64URL.decode(p256dh.as_bytes()).unwrap_or_default();
	let secret = B64URL.decode(auth.as_bytes()).unwrap_or_default();
	valid_point(&point) && secret.len() == AUTH_LEN
}

fn hmac(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
	let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key)
		.expect("hmac accepts keys of any length");
	for part in parts {
		mac.update(part);
	}
	mac.finalize().into_bytes().into()
}

fn encrypt(ua_public: &[u8], auth: &[u8], payload: &[u8]) -> Result<Vec<u8>, PushError> {
	if !valid_point(ua_public) || auth.len() != AUTH_LEN {
		return Err(PushError::BadKeys);
	}
	let exchange = SECP256R1
		.start_and_complete(ua_public)
		.map_err(|_| PushError::BadKeys)?;
	let salt: [u8; 16] = rand::random();
	seal(
		ua_public,
		auth,
		&exchange.pub_key,
		exchange.secret.secret_bytes(),
		&salt,
		payload
	)
}

fn seal(
	ua_public: &[u8],
	auth: &[u8],
	as_public: &[u8],
	shared: &[u8],
	salt: &[u8; 16],
	payload: &[u8]
) -> Result<Vec<u8>, PushError> {
	let record = usize::try_from(RECORD_SIZE).map_err(|_| PushError::TooLong)?;
	if payload.len() + 1 + TAG_LEN > record || as_public.len() != POINT_LEN {
		return Err(PushError::TooLong);
	}
	let (cek, nonce) = keys(ua_public, auth, as_public, shared, salt);
	let cipher = Aes128Gcm::new_from_slice(&cek).map_err(|_| PushError::BadKeys)?;
	let mut plain = Vec::with_capacity(payload.len() + 1);
	plain.extend_from_slice(payload);
	plain.push(2);
	let sealed = cipher
		.encrypt(Nonce::from_slice(&nonce), plain.as_slice())
		.map_err(|_| PushError::BadKeys)?;
	let mut body = Vec::with_capacity(HEADER_LEN + sealed.len());
	body.extend_from_slice(salt);
	body.extend_from_slice(&RECORD_SIZE.to_be_bytes());
	body.push(POINT_LEN as u8);
	body.extend_from_slice(as_public);
	body.extend_from_slice(&sealed);
	Ok(body)
}

fn keys(
	ua_public: &[u8],
	auth: &[u8],
	as_public: &[u8],
	shared: &[u8],
	salt: &[u8]
) -> ([u8; 16], [u8; 12]) {
	let prk_key = hmac(auth, &[shared]);
	let ikm = hmac(&prk_key, &[b"WebPush: info\0", ua_public, as_public, &[1]]);
	let prk = hmac(salt, &[&ikm]);
	let cek = hmac(&prk, &[b"Content-Encoding: aes128gcm\0", &[1]]);
	let nonce = hmac(&prk, &[b"Content-Encoding: nonce\0", &[1]]);
	let mut cek_bytes = [0; 16];
	cek_bytes.copy_from_slice(&cek[..16]);
	let mut nonce_bytes = [0; 12];
	nonce_bytes.copy_from_slice(&nonce[..12]);
	(cek_bytes, nonce_bytes)
}

pub(super) async fn drop_subscriptions(
	db: &impl ConnectionTrait,
	user_id: i32
) -> Result<(), DbErr> {
	SupportPushSubscriptions::delete_many()
		.filter(support_push_subscriptions::Column::UserId.eq(user_id))
		.exec(db)
		.await?;
	Ok(())
}

pub(super) async fn subscribers(db: &impl ConnectionTrait) -> Result<Vec<i32>, DbErr> {
	SupportPushSubscriptions::find()
		.select_only()
		.column(support_push_subscriptions::Column::UserId)
		.distinct()
		.into_tuple()
		.all(db)
		.await
}

pub(super) async fn still_staff(
	db: &impl ConnectionTrait,
	user_id: i32
) -> Result<Option<SupportStaff>, DbErr> {
	staff_with(db, user_id, STAFF_BITS).await
}

async fn staff_with(
	db: &impl ConnectionTrait,
	user_id: i32,
	any: u64
) -> Result<Option<SupportStaff>, DbErr> {
	let Some(user) = User::find_by_id(user_id).one(db).await? else {
		return Ok(None);
	};
	if user.blacklisted {
		return Ok(None);
	}
	let bits = union(&roles_of(db, user_id).await?);
	if !has(bits, perm::ADMINISTRATOR) && bits & any == 0 {
		return Ok(None);
	}
	Ok(Some(SupportStaff { user, bits }))
}

fn issues_only(staff: &SupportStaff) -> bool {
	!staff.holds(perm::ADMINISTRATOR) && staff.bits & STAFF_BITS == 0
}

pub(super) async fn prune(db: &impl ConnectionTrait) -> Result<(), DbErr> {
	for user_id in subscribers(db).await? {
		if staff_with(db, user_id, PUSH_BITS).await?.is_none() {
			drop_subscriptions(db, user_id).await?;
		}
	}
	Ok(())
}

async fn prefs(db: &impl ConnectionTrait, user_id: i32) -> Result<NotifyPrefs, DbErr> {
	Ok(SupportStaffStatus::find_by_id(user_id)
		.one(db)
		.await?
		.map(|status| NotifyPrefs::from_stored(&status.notify))
		.unwrap_or_default())
}

async fn may_receive(
	db: &impl ConnectionTrait,
	user_id: i32,
	kind: PushKind,
	ticket: Option<&support_tickets::Model>
) -> Result<bool, DbErr> {
	let subscribed = SupportPushSubscriptions::find()
		.filter(support_push_subscriptions::Column::UserId.eq(user_id))
		.one(db)
		.await?
		.is_some();
	if !subscribed {
		return Ok(false);
	}
	let Some(staff) = staff_with(db, user_id, PUSH_BITS).await? else {
		drop_subscriptions(db, user_id).await?;
		return Ok(false);
	};
	if issues_only(&staff) && kind != PushKind::IssueAlert {
		return Ok(false);
	}
	if kind.needs_manage() && !staff.holds(perm::MANAGE_SUPPORT) {
		return Ok(false);
	}
	if kind == PushKind::Alert && !staff.full_view() {
		return Ok(false);
	}
	if kind == PushKind::AdminAlert && !staff.holds(perm::ADMINISTRATOR) {
		return Ok(false);
	}
	if let Some(ticket) = ticket
		&& staff.ticket_access(db, ticket).await?.is_none()
	{
		return Ok(false);
	}
	let projects = ticket
		.map(|ticket| ticket.project_ids.as_slice())
		.unwrap_or(&[]);
	Ok(prefs(db, user_id).await?.allows(kind, projects))
}

struct Fold {
	sent_at: Instant,
	waiting: Option<(PushKind, Box<support_tickets::Model>, Message)>,
	folded: u32
}

#[derive(Default)]
pub(super) struct Pusher {
	folds: HashMap<(i32, Uuid), Fold>,
	alerts: HashMap<Uuid, Instant>,
	objects: HashMap<(i32, String), Instant>
}

impl Pusher {
	pub(super) async fn handle(&mut self, state: &ApiState, job: Job) {
		if let Err(error) = self.run(state, job).await {
			tracing::warn!(%error, "unable to send a support push");
		}
	}

	pub(super) fn tidy(&mut self) {
		self.folds
			.retain(|_, fold| fold.waiting.is_some() || fold.sent_at.elapsed() < FOLD);
		self.alerts
			.retain(|_, seen| seen.elapsed() < Duration::from_secs(24 * 60 * 60));
		self.objects.retain(|_, sent| sent.elapsed() < FOLD);
	}

	async fn run(&mut self, state: &ApiState, job: Job) -> Result<(), DbErr> {
		let db = &state.database;
		match job {
			Job::Ticket {
				audience,
				kind,
				ticket,
				body
			} => {
				let users = match audience {
					Audience::User(user_id) => vec![user_id],
					Audience::Users(users) => users,
					Audience::Subscribers => subscribers(db).await?
				};
				let body = body.unwrap_or_else(|| kind.text(ticket.number));
				for user_id in users {
					if may_receive(db, user_id, kind, Some(ticket.as_ref())).await? {
						let message = Message::ticket(kind, &ticket, body.clone());
						self.fold(state, user_id, kind, &ticket, message);
					}
				}
			}
			Job::Alert(alert) => {
				if self.alerts.insert(alert.id, Instant::now()).is_some() {
					return Ok(());
				}
				if alert.kind == alerts::ADMIN_ALERT {
					return self.admin_alert(state, &alert).await;
				}
				let message = Message::alert(&alert);
				let appeal = !alerts::about_appeals(db, [(alert.id, &alert.data)])
					.await?
					.is_empty();
				for user_id in subscribers(db).await? {
					if may_receive(db, user_id, PushKind::Alert, None).await?
						&& (!appeal
							|| still_staff(db, user_id)
								.await?
								.is_some_and(|staff| staff.sees_appeals()))
					{
						deliver(state, user_id, message.clone());
					}
				}
			}
			Job::LinkApprovals {
				ticket,
				approval_ids
			} => {
				let now = Utc::now().fixed_offset();
				let approvals = SupportLinkApprovals::find()
					.filter(support_link_approvals::Column::Id.is_in(approval_ids))
					.filter(
						support_link_approvals::Column::Status
							.eq(SupportLinkApprovalStatus::Open)
					)
					.filter(support_link_approvals::Column::ExpiresAt.gt(now))
					.all(db)
					.await?;
				if approvals.is_empty() {
					return Ok(());
				}
				let mut users = Vec::new();
				for user_id in subscribers(db).await? {
					if may_receive(db, user_id, PushKind::Alert, Some(ticket.as_ref()))
						.await? && still_staff(db, user_id)
						.await?
						.is_some_and(|staff| staff.holds(perm::MANAGE_SUPPORT))
					{
						users.push(user_id);
					}
				}
				for approval in &approvals {
					let minutes = (approval.expires_at - now).num_minutes().max(1);
					let message = Message::link_approval(&ticket, approval, minutes);
					for user_id in &users {
						deliver(state, *user_id, message.clone());
					}
				}
			}
			Job::Notice {
				kind,
				user_id,
				title,
				body,
				url
			} =>
				if may_receive(db, user_id, kind, None).await? {
					deliver(state, user_id, Message {
						kind,
						title,
						body,
						ticket_id: None,
						number: None,
						alert_id: None,
						alert_kind: None,
						audit_id: None,
						url: Some(url),
						folded: 0,
						link_approval_id: None,
						actions: Vec::new(),
						badge: None
					});
				},
			Job::Flush { user_id, ticket_id } => {
				let Some(fold) = self.folds.get_mut(&(user_id, ticket_id)) else {
					return Ok(());
				};
				let Some((kind, ticket, mut message)) = fold.waiting.take() else {
					return Ok(());
				};
				let folded = fold.folded;
				fold.folded = 0;
				fold.sent_at = Instant::now();
				if !may_receive(db, user_id, kind, Some(ticket.as_ref())).await? {
					return Ok(());
				}
				if folded > 1 {
					message.body =
						format!("{folded} new updates on ticket #{}.", ticket.number);
					message.folded = folded;
				}
				deliver(state, user_id, message);
			}
		}
		Ok(())
	}

	async fn admin_alert(
		&mut self,
		state: &ApiState,
		alert: &support_alerts::Model
	) -> Result<(), DbErr> {
		let db = &state.database;
		let actor = alerts::actor_of(&alert.data);
		let object = alert
			.data
			.get("object")
			.and_then(Value::as_str)
			.unwrap_or(alerts::ADMIN_ALERT)
			.to_owned();
		let message = Message::admin_alert(alert);
		for user_id in subscribers(db).await? {
			if Some(user_id) == actor
				|| !may_receive(db, user_id, PushKind::AdminAlert, None).await?
			{
				continue;
			}
			let key = (user_id, object.clone());
			if self.objects.get(&key).is_some_and(|sent| sent.elapsed() < FOLD) {
				continue;
			}
			self.objects.insert(key, Instant::now());
			deliver(state, user_id, message.clone());
		}
		Ok(())
	}

	fn fold(
		&mut self,
		state: &ApiState,
		user_id: i32,
		kind: PushKind,
		ticket: &support_tickets::Model,
		message: Message
	) {
		let key = (user_id, ticket.id);
		match self.folds.get_mut(&key) {
			Some(fold) if fold.sent_at.elapsed() < FOLD => {
				fold.folded += 1;
				let first = fold.waiting.is_none();
				fold.waiting = Some((kind, Box::new(ticket.clone()), message));
				if first {
					let wait = FOLD.saturating_sub(fold.sent_at.elapsed());
					let jobs = state.support_runtime.push().jobs.clone();
					let ticket_id = ticket.id;
					tokio::spawn(async move {
						tokio::time::sleep(wait).await;
						let _ = jobs.send(Job::Flush { user_id, ticket_id });
					});
				}
			}
			_ => {
				self.folds.insert(key, Fold {
					sent_at: Instant::now(),
					waiting: None,
					folded: 0
				});
				deliver(state, user_id, message);
			}
		}
	}
}

fn deliver(state: &ApiState, user_id: i32, message: Message) {
	let state = state.clone();
	tokio::spawn(async move {
		if let Err(error) = send_all(&state, user_id, &message).await {
			tracing::warn!(%error, "unable to send a support push");
		}
	});
}

async fn send_all(
	state: &ApiState,
	user_id: i32,
	message: &Message
) -> Result<(), DbErr> {
	let db = &state.database;
	let push = state.support_runtime.push();
	let mut message = message.clone();
	match staff_with(db, user_id, PUSH_BITS).await? {
		Some(staff) => {
			let admin = staff.holds(perm::ADMINISTRATOR);
			message.actions.retain(|action| admin || !action.admin_only);
			message.badge = feed::badge_count(db, &staff).await?;
		}
		None => return Ok(())
	}
	let Ok(payload) = to_vec(&message) else {
		return Ok(());
	};
	let subscriptions = SupportPushSubscriptions::find()
		.filter(support_push_subscriptions::Column::UserId.eq(user_id))
		.all(db)
		.await?;
	for subscription in subscriptions {
		match push.post(&subscription, &payload).await {
			Ok(Sent::Delivered) => {
				SupportPushSubscriptions::update_many()
					.col_expr(
						support_push_subscriptions::Column::LastUsedAt,
						Expr::value(Utc::now().fixed_offset())
					)
					.filter(support_push_subscriptions::Column::Id.eq(subscription.id))
					.exec(db)
					.await?;
			}
			Ok(Sent::Gone) | Err(PushError::BadKeys | PushError::BadEndpoint) => {
				SupportPushSubscriptions::delete_by_id(subscription.id)
					.exec(db)
					.await?;
			}
			Ok(Sent::Refused(status)) => {
				tracing::warn!(%status, "a push service refused a support push");
			}
			Err(error) => {
				tracing::warn!(%error, "unable to send a support push");
			}
		}
	}
	Ok(())
}

pub(super) async fn subscribe(
	db: &impl ConnectionTrait,
	user_id: i32,
	endpoint: &str,
	p256dh: &str,
	auth: &str
) -> Result<(), DbErr> {
	let existing = SupportPushSubscriptions::find()
		.filter(support_push_subscriptions::Column::Endpoint.eq(endpoint))
		.one(db)
		.await?;
	match existing {
		Some(row) => {
			SupportPushSubscriptions::update_many()
				.col_expr(
					support_push_subscriptions::Column::UserId,
					Expr::value(user_id)
				)
				.col_expr(
					support_push_subscriptions::Column::P256dh,
					Expr::value(p256dh)
				)
				.col_expr(support_push_subscriptions::Column::Auth, Expr::value(auth))
				.filter(support_push_subscriptions::Column::Id.eq(row.id))
				.exec(db)
				.await?;
		}
		None => {
			SupportPushSubscriptions::insert(support_push_subscriptions::ActiveModel {
				id: Set(Uuid::now_v7()),
				user_id: Set(user_id),
				endpoint: Set(endpoint.to_owned()),
				p256dh: Set(p256dh.to_owned()),
				auth: Set(auth.to_owned()),
				created_at: Set(Utc::now().fixed_offset()),
				last_used_at: Set(None)
			})
			.on_conflict(
				OnConflict::column(support_push_subscriptions::Column::Endpoint)
					.update_columns([
						support_push_subscriptions::Column::UserId,
						support_push_subscriptions::Column::P256dh,
						support_push_subscriptions::Column::Auth
					])
					.to_owned()
			)
			.exec_without_returning(db)
			.await?;
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use std::error::Error;

	use aes_gcm::{Aes128Gcm, KeyInit, Nonce, aead::Aead};
	use base64::Engine as _;
	use chrono::Utc;
	use jsonwebtoken::{
		Algorithm,
		DecodingKey,
		Header,
		Validation,
		decode,
		encode,
		errors::Error as JwtError
	};
	use rustls::crypto::ring::kx_group::SECP256R1;
	use serde_json::{Value, json};
	use uuid::Uuid;

	use super::{
		B64URL,
		HEADER_LEN,
		NotifyPrefs,
		POINT_LEN,
		PushKind,
		VapidClaims,
		encrypt,
		endpoint_url,
		keys,
		seal,
		valid_keys,
		vapid
	};

	const RFC_8292_TOKEN: &str = "eyJ0eXAiOiJKV1QiLCJhbGciOiJFUzI1NiJ9.eyJhdWQiOiJodHRwczovL3B1c2guZXhhbXBsZS5uZXQiLCJleHAiOjE0NTM1MjM3NjgsInN1YiI6Im1haWx0bzpwdXNoQGV4YW1wbGUuY29tIn0.i3CYb7t4xfxCDquptFOepC9GAu_HLGkMlMuCGSK2rpiUfnK9ojFwDXb1JrErtmysazNjjvW2L9OkSSHzvoD1oA";
	const RFC_8292_KEY: &str = "BA1Hxzyi1RUM1b5wjxsn7nGxAszw2u61m164i3MrAIxHF6YK5h4SDYic-dRuU_RCPCfA5aq9ojSwk5Y2EmClBPs";
	const PUSH_AUDIENCE: &str = "https://push.example.net";

	fn verifying_key(public: &str) -> Result<DecodingKey, Box<dyn Error>> {
		let point = B64URL.decode(public)?;
		let x = point.get(1..33).ok_or("short public key")?;
		let y = point.get(33..65).ok_or("short public key")?;
		Ok(DecodingKey::from_ec_components(
			&B64URL.encode(x),
			&B64URL.encode(y)
		)?)
	}

	fn verify(token: &str, key: &DecodingKey) -> Result<Value, JwtError> {
		let mut validation = Validation::new(Algorithm::ES256);
		validation.validate_exp = false;
		validation.set_audience(&[PUSH_AUDIENCE]);
		validation.set_required_spec_claims(&["exp", "aud", "sub"]);
		Ok(decode::<Value>(token, key, &validation)?.claims)
	}

	#[test]
	fn the_rfc_8292_example_token_verifies() -> Result<(), Box<dyn Error>> {
		let key = verifying_key(RFC_8292_KEY)?;
		let claims = verify(RFC_8292_TOKEN, &key)?;
		assert_eq!(claims["sub"], "mailto:push@example.com");
		assert_eq!(claims["exp"], 1_453_523_768);
		let tampered = RFC_8292_TOKEN.replacen(
			".eyJhdWQiOiJodHRwczovL3B1c2gu",
			".eyJhdWQiOiJodHRwczovL3B1c2hu",
			1
		);
		assert_ne!(tampered, RFC_8292_TOKEN);
		assert!(verify(&tampered, &key).is_err());
		let other = verifying_key(
			"BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8"
		)?;
		assert!(verify(RFC_8292_TOKEN, &other).is_err());
		Ok(())
	}

	#[test]
	fn signed_vapid_tokens_verify_against_the_public_key() -> Result<(), Box<dyn Error>> {
		let public = "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8";
		let vapid = vapid(
			public,
			"yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw",
			"mailto:support@example.com"
		)?;
		assert_eq!(vapid.public_key, public);
		let token = encode(
			&Header::new(Algorithm::ES256),
			&VapidClaims {
				aud: PUSH_AUDIENCE,
				exp: Utc::now().timestamp() + 60,
				sub: &vapid.subject
			},
			&vapid.key
		)?;
		let claims = verify(&token, &verifying_key(&vapid.public_key)?)?;
		assert_eq!(claims["sub"], "mailto:support@example.com");
		assert!(verify(&token, &verifying_key(RFC_8292_KEY)?).is_err());
		Ok(())
	}

	#[test]
	fn an_encrypted_push_opens_with_the_browser_key() -> Result<(), Box<dyn Error>> {
		let browser = SECP256R1.start()?;
		let ua_public = browser.pub_key().to_vec();
		let auth = [9u8; 16];
		let body = encrypt(&ua_public, &auth, b"{\"kind\":\"alert\"}")?;
		let salt = body.get(..16).ok_or("short body")?;
		let record = body.get(16..20).ok_or("short body")?;
		assert_eq!(record, 4096u32.to_be_bytes());
		assert_eq!(body.get(20).copied(), Some(POINT_LEN as u8));
		let as_public = body.get(21..HEADER_LEN).ok_or("short body")?.to_vec();
		let sealed = body.get(HEADER_LEN..).ok_or("short body")?;
		let shared = browser.complete(&as_public)?;
		let (cek, nonce) =
			keys(&ua_public, &auth, &as_public, shared.secret_bytes(), salt);
		let cipher = Aes128Gcm::new_from_slice(&cek).map_err(|_| "bad key")?;
		let plain = cipher
			.decrypt(Nonce::from_slice(&nonce), sealed)
			.map_err(|_| "the push didn't decrypt")?;
		assert_eq!(plain, b"{\"kind\":\"alert\"}\x02");
		Ok(())
	}

	#[test]
	fn the_rfc_8291_example_seals_the_same() -> Result<(), Box<dyn Error>> {
		let ua_public = B64URL.decode(
			"BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4"
		)?;
		let as_public = B64URL.decode(
			"BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8"
		)?;
		let auth = B64URL.decode("BTBZMqHH6r4Tts7J_aSIgg")?;
		let shared = B64URL.decode("kyrL1jIIOHEzg3sM2ZWRHDRB62YACZhhSlknJ672kSs")?;
		let salt: [u8; 16] = B64URL
			.decode("DGv6ra1nlYgDCS1FRnbzlw")?
			.try_into()
			.map_err(|_| "bad salt")?;
		let (cek, nonce) = keys(&ua_public, &auth, &as_public, &shared, &salt);
		assert_eq!(B64URL.encode(cek), "oIhVW04MRdy2XN9CiKLxTg");
		assert_eq!(B64URL.encode(nonce), "4h_95klXJ5E_qnoN");
		let body = seal(
			&ua_public,
			&auth,
			&as_public,
			&shared,
			&salt,
			b"When I grow up, I want to be a watermelon"
		)?;
		assert_eq!(
			B64URL.encode(body),
			"DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN"
		);
		Ok(())
	}

	#[test]
	fn vapid_keys_must_be_a_matching_pair() {
		let public = "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8";
		let private = "yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw";
		let other = "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
		assert!(vapid(public, private, "mailto:support@example.com").is_ok());
		assert!(vapid(other, private, "mailto:support@example.com").is_err());
		assert!(vapid(public, private, "support@example.com").is_err());
		assert!(vapid(public, "short", "mailto:support@example.com").is_err());
	}

	#[test]
	fn bad_subscription_keys_are_refused() -> Result<(), Box<dyn Error>> {
		assert!(encrypt(&[4u8; 10], &[1u8; 16], b"x").is_err());
		let browser = SECP256R1.start()?;
		assert!(encrypt(browser.pub_key(), &[1u8; 8], b"x").is_err());
		assert!(!valid_keys("not base64!", "AAAAAAAAAAAAAAAAAAAAAA"));
		Ok(())
	}

	#[test]
	fn endpoints_must_be_public_https_hosts() {
		assert!(endpoint_url("https://fcm.googleapis.com/fcm/send/abc").is_some());
		assert!(
			endpoint_url("https://updates.push.services.mozilla.com/wpush/v2/x")
				.is_some()
		);
		assert!(endpoint_url("http://fcm.googleapis.com/fcm/send/abc").is_none());
		assert!(endpoint_url("https://127.0.0.1/push").is_none());
		assert!(endpoint_url("https://[::1]/push").is_none());
		assert!(endpoint_url("https://localhost/push").is_none());
		assert!(endpoint_url("https://metadata.internal/push").is_none());
		assert!(endpoint_url("https://user:pass@fcm.googleapis.com/x").is_none());
	}

	#[test]
	fn prefs_default_on_except_new_tickets() {
		let prefs = NotifyPrefs::from_stored(&json!({}));
		assert!(prefs.allows(PushKind::OwnerReply, &[]));
		assert!(!prefs.allows(PushKind::NewTicket, &[]));
		let project = Uuid::now_v7();
		let picked = NotifyPrefs::from_stored(&json!({
			"new_ticket": { "enabled": true, "projects": [project] },
			"overdue": false
		}));
		assert!(picked.allows(PushKind::NewTicket, &[project]));
		assert!(!picked.allows(PushKind::NewTicket, &[Uuid::now_v7()]));
		assert!(!picked.allows(PushKind::NewTicket, &[]));
		assert!(!picked.allows(PushKind::Overdue, &[]));
		let any = NotifyPrefs::from_stored(&json!({
			"new_ticket": { "enabled": true }
		}));
		assert!(any.allows(PushKind::NewTicket, &[]));
	}
}
