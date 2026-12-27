//! HTTP error responses.
//!
//! Every error is a protobuf `shelter.v1.Error` body, with its code repeated
//! in the `shelter-error-code` header (see `docs/protocol/specification.md`
//! §4.5).

use std::sync::atomic::{AtomicU64, Ordering};

use prost::Message as _;
use shelter_proto::http::CONTENT_TYPE_PROTOBUF;
use shelter_proto::http::ERROR_CODE_HEADER;
use shelter_proto::http::error_code;
use shelter_proto::pack::PackError;
use shelter_proto::pb;
use shelter_proto::walk::WalkError;
use treat::axum::http::StatusCode;
use treat::axum::http::header;
use treat::axum::response::IntoResponse;
use treat::axum::response::Response;
use treat::{ErrorCode, FailureStatus};

use crate::server::api::MessageName;
use crate::server::repo::job::{Cancelled, JobError, MERGES_BUSY};
use crate::server::repo::merges::TOO_COMPLEX;
use crate::server::visitors;

/// The server errors of all Treat calls since the start, but not those of [`visitors::BUSY`], and
/// each [`Busy`](crate::server::repo::job::Busy).
#[cfg(not(test))]
static SERVER_ERRORS: AtomicU64 = AtomicU64::new(0);

// Each test has a thread of its own, so the failures of one don't reach another.
#[cfg(test)]
thread_local!(static SERVER_ERRORS: &'static AtomicU64 = Box::leak(Box::default()));

fn error_count() -> &'static AtomicU64 {
    #[cfg(not(test))]
    return &SERVER_ERRORS;
    #[cfg(test)]
    SERVER_ERRORS.with(|count| *count)
}

/// Changes [`server_errors`] for a failure that a read may show without failing itself.
pub fn count_server_error() {
    error_count().fetch_add(1, Ordering::Relaxed);
}

/// A count that changes when a Treat call fails with a server error, such as a read that took too
/// long. A page that rendered meanwhile may show it ([`crate::server::page_cache`]). A visitor who
/// had to wait too long marks their own page instead, as many may at once.
pub fn server_errors() -> u64 {
    error_count().load(Ordering::Relaxed)
}

#[derive(Clone, Debug, thiserror::Error)]
#[error("{status} ({code}): {message}")]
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

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, error_code::FORBIDDEN, message)
    }

    pub fn project_not_found(path: impl std::fmt::Display) -> Self {
        Self::not_found(
            error_code::PROJECT_NOT_FOUND,
            format!("project {path} not found"),
        )
    }

    pub fn too_large(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            error_code::TOO_LARGE,
            message,
        )
    }

    pub fn internal(err: impl std::fmt::Display) -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            err.to_string(),
        )
    }
}

impl From<Cancelled> for ApiError {
    fn from(_: Cancelled) -> Self {
        JobError::TimedOut.into()
    }
}

impl From<sea_orm::DbErr> for ApiError {
    fn from(err: sea_orm::DbErr) -> Self {
        Self::internal(format!("database error: {err}"))
    }
}

/// The Treat error of an API error, for Treat calls. A server error logs its message and keeps it
/// internal. Treat reads 422 as form issues, so a 422 API error fails with 400.
impl treat::IntoError for ApiError {
    fn into_error(self) -> treat::Error {
        let error = if self.status.is_server_error() {
            if self.code != visitors::BUSY {
                count_server_error();
            }
            tracing::error!(code = self.code, "{}", self.message);
            treat::Error::internal(self.message)
        } else {
            treat::Error::public(self.message)
        };
        let status =
            FailureStatus::try_from(self.status.as_u16()).unwrap_or(FailureStatus::BAD_REQUEST);
        let error = error.with_status(status);
        match TREAT_CODES.iter().find(|(code, _)| *code == self.code) {
            Some((_, code)) => error.with_code(*code),
            None => error,
        }
    }
}

impl From<ApiError> for treat::form::ActionError {
    fn from(err: ApiError) -> Self {
        Self::Error(treat::IntoError::into_error(err))
    }
}

/// The kebab-case Treat code of each API error code a Treat call keeps. Another code reaches
/// the client without a code.
const TREAT_CODES: &[(&str, ErrorCode)] = &[
    ("ambiguous_revision", ErrorCode::new("ambiguous-revision")),
    ("archive_too_large", ErrorCode::new("archive-too-large")),
    ("bad_body", ErrorCode::new("bad-body")),
    ("bad_change_id", ErrorCode::new("bad-change-id")),
    ("bad_commit_id", ErrorCode::new("bad-commit-id")),
    ("bad_cut", ErrorCode::new("bad-cut")),
    ("bad_groups", ErrorCode::new("bad-groups")),
    ("bad_key", ErrorCode::new("bad-key")),
    ("bad_limit", ErrorCode::new("bad-limit")),
    ("bad_line", ErrorCode::new("bad-line")),
    ("bad_message", ErrorCode::new("bad-message")),
    ("bad_notes", ErrorCode::new("bad-notes")),
    ("bad_parameter", ErrorCode::new("bad-parameter")),
    ("bad_path", ErrorCode::new("bad-path")),
    ("bad_project_path", ErrorCode::new("bad-project-path")),
    ("bad_release_commit", ErrorCode::new("bad-release-commit")),
    ("bad_revset", ErrorCode::new("bad-revset")),
    ("bad_source", ErrorCode::new("bad-source")),
    ("bad_state", ErrorCode::new("bad-state")),
    ("bad_tag", ErrorCode::new("bad-tag")),
    ("bad_title", ErrorCode::new("bad-title")),
    ("bookmark_conflicted", ErrorCode::new("bookmark-conflicted")),
    ("bookmark_in_use", ErrorCode::new("bookmark-in-use")),
    ("bookmark_not_found", ErrorCode::new("bookmark-not-found")),
    (
        error_code::BOOKMARK_PINNED,
        ErrorCode::new("bookmark-pinned"),
    ),
    ("change_not_found", ErrorCode::new("change-not-found")),
    ("ci_busy", ErrorCode::new("ci-busy")),
    ("ci_disabled", ErrorCode::new("ci-disabled")),
    ("comment_limit", ErrorCode::new("comment-limit")),
    ("comment_not_found", ErrorCode::new("comment-not-found")),
    ("concurrent_push", ErrorCode::new("concurrent-push")),
    ("conflict_too_large", ErrorCode::new("conflict-too-large")),
    ("conflicted_ref", ErrorCode::new("conflicted-ref")),
    ("confirm_unreviewed", ErrorCode::new("confirm-unreviewed")),
    ("cut_not_found", ErrorCode::new("cut-not-found")),
    ("divergent_change", ErrorCode::new("divergent-change")),
    ("empty_proposal", ErrorCode::new("empty-proposal")),
    ("empty_review", ErrorCode::new("empty-review")),
    ("file_conflicted", ErrorCode::new("file-conflicted")),
    ("file_not_changed", ErrorCode::new("file-not-changed")),
    ("file_not_found", ErrorCode::new("file-not-found")),
    ("file_not_text", ErrorCode::new("file-not-text")),
    ("file_too_large", ErrorCode::new("file-too-large")),
    (error_code::FORBIDDEN, ErrorCode::new("forbidden")),
    ("group_not_found", ErrorCode::new("group-not-found")),
    ("internal", ErrorCode::new("internal")),
    ("is_directory", ErrorCode::new("is-directory")),
    ("issue_not_found", ErrorCode::new("issue-not-found")),
    (error_code::KEY_EXISTS, ErrorCode::new("key-exists")),
    ("merge_conflict", ErrorCode::new("merge-conflict")),
    (MERGES_BUSY, ErrorCode::new("merges-busy")),
    ("no_changes", ErrorCode::new("no-changes")),
    ("no_flake", ErrorCode::new("no-flake")),
    ("not_allowed", ErrorCode::new("not-allowed")),
    ("not_found", ErrorCode::new("not-found")),
    ("not_mergeable", ErrorCode::new("not-mergeable")),
    ("object_not_found", ErrorCode::new("object-not-found")),
    ("operation_not_found", ErrorCode::new("operation-not-found")),
    ("parsers_busy", ErrorCode::new("parsers-busy")),
    ("other_bookmark", ErrorCode::new("other-bookmark")),
    ("path_not_conflicted", ErrorCode::new("path-not-conflicted")),
    ("path_not_found", ErrorCode::new("path-not-found")),
    (error_code::PATH_TOO_LONG, ErrorCode::new("path-too-long")),
    (
        error_code::PROJECT_NOT_FOUND,
        ErrorCode::new("project-not-found"),
    ),
    ("proposal_closed", ErrorCode::new("proposal-closed")),
    ("proposal_exists", ErrorCode::new("proposal-exists")),
    ("proposal_merged", ErrorCode::new("proposal-merged")),
    ("proposal_not_found", ErrorCode::new("proposal-not-found")),
    ("reauth_required", ErrorCode::new("reauth-required")),
    ("release_conflicted", ErrorCode::new("release-conflicted")),
    ("release_exists", ErrorCode::new("release-exists")),
    ("release_published", ErrorCode::new("release-published")),
    ("report_not_found", ErrorCode::new("report-not-found")),
    ("revision_not_found", ErrorCode::new("revision-not-found")),
    ("signature_required", ErrorCode::new("signature-required")),
    ("source_missing", ErrorCode::new("source-missing")),
    ("stack_unavailable", ErrorCode::new("stack-unavailable")),
    ("stale_state", ErrorCode::new("stale-state")),
    ("tag_exists", ErrorCode::new("tag-exists")),
    ("target_missing", ErrorCode::new("target-missing")),
    ("thread_limit", ErrorCode::new("thread-limit")),
    ("thread_not_found", ErrorCode::new("thread-not-found")),
    ("timeout", ErrorCode::new("timeout")),
    (TOO_COMPLEX, ErrorCode::new("too-complex")),
    ("too_many_keys", ErrorCode::new("too-many-keys")),
    (
        error_code::TOO_MANY_PARENTS,
        ErrorCode::new("too-many-parents"),
    ),
    ("too_many_revisions", ErrorCode::new("too-many-revisions")),
    (error_code::TOO_MANY_SIDES, ErrorCode::new("too-many-sides")),
    (error_code::TREE_TOO_DEEP, ErrorCode::new("tree-too-deep")),
    (
        error_code::TRUNK_PUSH_FORBIDDEN,
        ErrorCode::new("trunk-push-forbidden"),
    ),
    (error_code::TRUNK_RULE, ErrorCode::new("trunk-rule")),
    ("unauthorized", ErrorCode::new("unauthorized")),
    ("unknown_commit", ErrorCode::new("unknown-commit")),
    ("unparsable_file", ErrorCode::new("unparsable-file")),
    (
        error_code::UNSIGNED_COMMITS,
        ErrorCode::new("unsigned-commits"),
    ),
    (visitors::BUSY, ErrorCode::new("visitors-busy")),
    ("wiki_not_found", ErrorCode::new("wiki-not-found")),
];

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
        if [
            visitors::BUSY,
            MERGES_BUSY,
            error_code::UPLOADS_BUSY,
            error_code::PROJECTS_BUSY,
            error_code::PACKS_CHECKING,
        ]
        .contains(&self.code)
        {
            let headers = response.headers_mut();
            headers.insert(header::RETRY_AFTER, visitors::RETRY_AFTER);
        }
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

impl From<std::io::Error> for ApiError {
    fn from(err: std::io::Error) -> Self {
        Self::internal(err)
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
            WalkError::NotFound { .. } | WalkError::Missing { .. } => {
                Self::bad_request(error_code::MISSING_OBJECT, err.to_string())
            }
            WalkError::TooDeep { .. } | WalkError::TooManyEntries { .. } => {
                Self::bad_request(error_code::TREE_TOO_DEEP, err.to_string())
            }
            WalkError::PathTooLong { .. } => {
                Self::bad_request(error_code::PATH_TOO_LONG, err.to_string())
            }
            WalkError::TooManyParents { .. } => {
                Self::bad_request(error_code::TOO_MANY_PARENTS, err.to_string())
            }
            WalkError::TooManySides { .. } | WalkError::TooManyLabels { .. } => {
                Self::bad_request(error_code::TOO_MANY_SIDES, err.to_string())
            }
            WalkError::Malformed { .. } => Self::bad_request("bad_object", err.to_string()),
            WalkError::Other(err) => match err.downcast::<Self>() {
                Ok(err) => *err,
                Err(err) => Self::internal(err),
            },
        }
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

#[cfg(test)]
mod tests {
    use treat::IntoError as _;
    use treat::axum::http::StatusCode;

    use super::ApiError;
    use super::TREAT_CODES;

    #[test]
    fn treat_errors_keep_their_codes_in_kebab_case() {
        let err = ApiError::bad_request("bad_revset", "invalid revset").into_error();
        assert_eq!(err.code().map(|code| code.as_str()), Some("bad-revset"));
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
        let err =
            ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "timeout", "timed out").into_error();
        assert_eq!(err.code().map(|code| code.as_str()), Some("timeout"));
        assert_eq!(err.status(), StatusCode::SERVICE_UNAVAILABLE);
        let err = ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "file_too_large",
            "too large",
        )
        .into_error();
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
        for (code, kebab) in TREAT_CODES {
            assert_eq!(code.replace('_', "-"), kebab.as_str());
        }
    }
}
