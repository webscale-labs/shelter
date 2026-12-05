//! HTTP error responses.
//!
//! Every error is a protobuf `shelter.v1.Error` body, with its code repeated
//! in the `shelter-error-code` header (see `docs/protocol/specification.md`
//! §4.5).

use prost::Message as _;
use shelter_proto::http::CONTENT_TYPE_PROTOBUF;
use shelter_proto::http::ERROR_CODE_HEADER;
use shelter_proto::pack::PackError;
use shelter_proto::pb;
use shelter_proto::walk::WalkError;
use treat::axum::http::StatusCode;
use treat::axum::http::header;
use treat::axum::response::IntoResponse;
use treat::axum::response::Response;

use crate::server::api::MessageName;

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    /// Structured details for the JSON REST API (e.g. a merge's conflicted paths); the protobuf
    /// error body has no room for them.
    pub details: Option<serde_json::Value>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            details: None,
        }
    }

    /// The error with structured `details`.
    pub fn with_details(mut self, details: serde_json::Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn bad_request(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }

    pub fn not_found(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, code, message)
    }

    pub fn conflict(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, code, message)
    }

    pub fn too_large(message: impl Into<String>) -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, "too_large", message)
    }

    pub fn internal(err: impl std::fmt::Display) -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            err.to_string(),
        )
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({}): {}", self.status, self.code, self.message)
    }
}

impl std::error::Error for ApiError {}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if self.status.is_server_error() {
            tracing::error!(code = self.code, "{}", self.message);
        }
        let body = pb::Error {
            code: self.code.to_owned(),
            message: self.message,
        };
        let mut response = (
            self.status,
            [
                (header::CONTENT_TYPE, CONTENT_TYPE_PROTOBUF),
                (
                    header::HeaderName::from_static(ERROR_CODE_HEADER),
                    self.code,
                ),
            ],
            body.encode_to_vec(),
        )
            .into_response();
        response
            .extensions_mut()
            .insert(MessageName::of::<pb::Error>());
        response
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(err: anyhow::Error) -> Self {
        Self::internal(format!("{err:#}"))
    }
}

impl From<treat::assets::sqlx::Error> for ApiError {
    fn from(err: treat::assets::sqlx::Error) -> Self {
        Self::internal(format!("database error: {err}"))
    }
}

impl From<treat::assets::AssetError> for ApiError {
    fn from(err: treat::assets::AssetError) -> Self {
        Self::internal(format!("storage error: {err}"))
    }
}

impl From<PackError> for ApiError {
    fn from(err: PackError) -> Self {
        Self::bad_request("bad_pack", err.to_string())
    }
}

impl From<prost::DecodeError> for ApiError {
    fn from(err: prost::DecodeError) -> Self {
        Self::bad_request("bad_message", format!("failed to decode request: {err}"))
    }
}

impl From<WalkError> for ApiError {
    fn from(err: WalkError) -> Self {
        match err {
            WalkError::NotFound { .. } => Self::bad_request("missing_object", err.to_string()),
            WalkError::Malformed { .. } => Self::bad_request("bad_object", err.to_string()),
            WalkError::Other(_) => Self::internal(err),
        }
    }
}

pub type ApiResult<T> = Result<T, ApiError>;
