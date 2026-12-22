use std::time::Duration;

use aide::OperationIo;
use axum::{
	Json,
	http::{HeaderValue, StatusCode, header},
	response::{IntoResponse, Response}
};
use serde_json::{Value, json};

use crate::{api::settings::SettingsError, utils::encryption::CipherError};

#[derive(thiserror::Error, Debug, OperationIo)]
pub(in crate::api) enum SupportError {
	#[error("Support isn't available right now. Try again later.")]
	Unavailable,
	#[error("Not found")]
	NotFound,
	#[error("{0}")]
	Invalid(String),
	#[error("{0}")]
	Forbidden(&'static str),
	#[error("{message}")]
	Conflict { code: &'static str, message: String },
	#[error("{message}")]
	Gone { code: &'static str, message: String },
	#[error("{message}")]
	Refused {
		code: &'static str,
		message: String,
		retry_after: Option<Duration>
	},
	#[error("{message}")]
	Unprocessable { code: &'static str, message: String },
	#[error("Discord is unreachable right now. Try again in a minute.")]
	BotOffline,
	#[error("The agent is paused. The ticket goes to a person.")]
	AgentPaused,
	#[error("Screening is unavailable, so this ticket can't be read right now.")]
	ScreeningUnavailable,
	#[error("{0}")]
	BadGateway(String),
	#[error("The bot couldn't post it: {0}")]
	DiscordFailed(String),
	#[error(
		"Discord refused the post. Check the bot's access and permissions in that \
		 channel."
	)]
	DiscordRefused,
	#[error("Unable to query database: {0}")]
	Database(#[from] sea_orm::DbErr),
	#[error("Unable to read stored content: {0}")]
	Cipher(#[from] CipherError),
	#[error("Unable to reach storage: {0}")]
	Storage(#[from] s3::error::S3Error),
	#[error("Unable to reach a provider: {0}")]
	Provider(#[from] reqwest::Error),
	#[error("{0}")]
	Internal(String)
}

impl SupportError {
	pub(in crate::api) fn conflict(
		code: &'static str,
		message: impl Into<String>
	) -> Self {
		Self::Conflict {
			code,
			message: message.into()
		}
	}

	pub(in crate::api) fn gone(code: &'static str, message: impl Into<String>) -> Self {
		Self::Gone {
			code,
			message: message.into()
		}
	}

	pub(in crate::api) fn refused(
		code: &'static str,
		message: impl Into<String>,
		retry_after: Option<Duration>
	) -> Self {
		Self::Refused {
			code,
			message: message.into(),
			retry_after
		}
	}

	pub(in crate::api) fn unprocessable(
		code: &'static str,
		message: impl Into<String>
	) -> Self {
		Self::Unprocessable {
			code,
			message: message.into()
		}
	}

	pub(in crate::api) fn invalid(message: impl Into<String>) -> Self {
		Self::Invalid(message.into())
	}

	pub(in crate::api) fn internal(message: impl Into<String>) -> Self {
		Self::Internal(message.into())
	}

	pub(in crate::api) fn status(&self) -> StatusCode {
		match self {
			Self::Unavailable
			| Self::BotOffline
			| Self::AgentPaused
			| Self::ScreeningUnavailable => StatusCode::SERVICE_UNAVAILABLE,
			Self::NotFound => StatusCode::NOT_FOUND,
			Self::Invalid(_) => StatusCode::BAD_REQUEST,
			Self::Forbidden(_) => StatusCode::FORBIDDEN,
			Self::Conflict { .. } => StatusCode::CONFLICT,
			Self::Gone { .. } => StatusCode::GONE,
			Self::Refused { .. } => StatusCode::TOO_MANY_REQUESTS,
			Self::Unprocessable { .. } => StatusCode::UNPROCESSABLE_ENTITY,
			Self::BadGateway(_)
			| Self::DiscordFailed(_)
			| Self::DiscordRefused
			| Self::Provider(_) => StatusCode::BAD_GATEWAY,
			Self::Database(_)
			| Self::Cipher(_)
			| Self::Storage(_)
			| Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR
		}
	}

	pub(in crate::api) fn code(&self) -> &'static str {
		match self {
			Self::Unavailable => "unavailable",
			Self::NotFound => "not_found",
			Self::Invalid(_) => "invalid_request",
			Self::Forbidden(_) => "forbidden",
			Self::Conflict { code, .. }
			| Self::Gone { code, .. }
			| Self::Refused { code, .. }
			| Self::Unprocessable { code, .. } => code,
			Self::BotOffline => "bot_offline",
			Self::AgentPaused => "agent_paused",
			Self::ScreeningUnavailable => "screening_unavailable",
			Self::BadGateway(_) | Self::DiscordFailed(_) | Self::Provider(_) =>
				"discord_error",
			Self::DiscordRefused => "forbidden",
			Self::Database(_)
			| Self::Cipher(_)
			| Self::Storage(_)
			| Self::Internal(_) => "internal"
		}
	}

	pub(in crate::api) fn body(&self) -> Value {
		let status = self.status();
		let message = if status.is_server_error()
			&& !matches!(
				self,
				Self::Unavailable
					| Self::BotOffline
					| Self::AgentPaused
					| Self::ScreeningUnavailable
					| Self::DiscordFailed(_)
					| Self::DiscordRefused
			) {
			crate::api::INTERNAL_MESSAGE.to_string()
		} else {
			self.to_string()
		};
		let mut body = json!({ "error": self.code(), "message": message });
		if let Self::Refused {
			retry_after: Some(wait),
			..
		} = self
		{
			body["retry_after"] = wait.as_secs().max(1).into();
		}
		body
	}
}

impl IntoResponse for SupportError {
	fn into_response(self) -> Response {
		let status = self.status();
		if status.is_server_error()
			&& !matches!(
				self,
				Self::Unavailable
					| Self::BotOffline
					| Self::AgentPaused
					| Self::ScreeningUnavailable
					| Self::DiscordFailed(_)
					| Self::DiscordRefused
			) {
			tracing::error!(%status, error = %self, "support request failed");
		}
		let mut response = (status, Json(self.body())).into_response();
		if let Self::Refused {
			retry_after: Some(wait),
			..
		} = self && let Ok(value) =
			HeaderValue::from_str(&wait.as_secs().max(1).to_string())
		{
			response.headers_mut().insert(header::RETRY_AFTER, value);
		}
		response
	}
}

impl From<SettingsError> for SupportError {
	fn from(error: SettingsError) -> Self {
		match error {
			SettingsError::Invalid(message) => Self::Invalid(message),
			SettingsError::Io(error) => Self::Internal(error.to_string())
		}
	}
}

pub(in crate::api) type SupportResult<T> = Result<T, SupportError>;
