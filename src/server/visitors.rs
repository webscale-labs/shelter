//! What visitors without an account may make the server do: which revisions they may name
//! ([`check_rev`]), and how much at once ([`admit`]). Their limits are apart from those of everyone
//! else, so a crawler slows down only other visitors.

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use treat::axum::body::{Body, HttpBody as _};
use treat::axum::http::{HeaderValue, StatusCode, header};
use treat::axum::response::Response;

use crate::AppState;
use crate::server::access;
use crate::server::api::{IMMUTABLE_PRIVATE, IMMUTABLE_SHARED};
use crate::server::auth::Visitor;
use crate::server::error::{ApiError, ApiResult};
use crate::server::storage::ProjectPath;
use crate::server::typeid::UserId;

/// How long a visitor's request waits for others to end.
const WAIT: Duration = Duration::from_secs(2);

/// The code of a refusal by the limit, which answers with [`RETRY_AFTER`].
pub const BUSY: &str = "visitors_busy";

/// The `Retry-After` of [`BUSY`], in seconds.
pub const RETRY_AFTER: HeaderValue = HeaderValue::from_static("10");

/// Takes a permit of `limit` for a visitor; `503 visitors_busy` when none is free soon. A `user`
/// needs none.
pub async fn admit(
    limit: &Arc<Semaphore>,
    user: Option<&UserId>,
) -> ApiResult<Option<OwnedSemaphorePermit>> {
    if user.is_some() {
        return Ok(None);
    }
    match tokio::time::timeout(WAIT, limit.clone().acquire_owned()).await {
        Ok(Ok(permit)) => Ok(Some(permit)),
        Ok(Err(_)) | Err(_) => Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            BUSY,
            "too many visitors are reading at once; sign in, or try again soon",
        )),
    }
}

/// `path` as the path of a project that `visitor` may read ([`access::project_path`]), with the
/// permit of a page's read, to hold while it runs.
pub async fn page_read(
    state: &AppState,
    visitor: &Visitor,
    path: &str,
) -> ApiResult<(ProjectPath, Option<OwnedSemaphorePermit>)> {
    let path = access::project_path(state, visitor.id(), path).await?;
    let permit = admit(&state.registry.caches().visitor_reads, visitor.id())
        .await
        .inspect_err(|_| visitor.fail_page())?;
    Ok((path, permit))
}

/// Refuses a visitor any `rev` but the trunk, a bookmark, a tag, a change, or a commit. Other
/// revsets can search the whole history, and have no end of spellings.
pub fn check_rev(user: Option<&UserId>, rev: Option<&str>) -> ApiResult<()> {
    let Some(rev) = rev.filter(|_| user.is_none()) else {
        return Ok(());
    };
    let commit = rev
        .strip_prefix("commit_id(")
        .and_then(|rest| rest.strip_suffix(')'));
    let name = commit.unwrap_or(rev);
    let plain = !name.is_empty()
        && !name.contains("..")
        // At the end, jj reads these as the parents and the children, again for each one.
        && !name.ends_with(['-', '+'])
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '@' | '+'));
    if plain || rev == "trunk()" {
        Ok(())
    } else {
        Err(access::sign_in_required())
    }
}

/// [`check_rev`] for a page. A user may name the `rev` that a visitor may not, so a refusal keeps the
/// page from both.
pub fn page_rev(visitor: &Visitor, rev: Option<&str>) -> ApiResult<()> {
    check_rev(visitor.id(), rev).inspect_err(|_| visitor.fail_page())
}

/// `response`, which keeps `permit` until its body is sent or dropped. Only a visitor has a permit,
/// so what never changes is of a public project then, and shared caches may keep it.
pub fn hold(response: Response, permit: Option<OwnedSemaphorePermit>) -> Response {
    let Some(permit) = permit else {
        return response;
    };
    let (mut parts, body) = response.into_parts();
    if let Some(value) = parts.headers.get_mut(header::CACHE_CONTROL)
        && value == IMMUTABLE_PRIVATE
    {
        *value = HeaderValue::from_static(IMMUTABLE_SHARED);
    }
    // A stream has no length of its own.
    if let Some(length) = body.size_hint().exact() {
        parts
            .headers
            .entry(header::CONTENT_LENGTH)
            .or_insert(length.into());
    }
    let body = body.into_data_stream().map(move |chunk| {
        let _held = &permit;
        chunk
    });
    Response::from_parts(parts, Body::from_stream(body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visitors_name_one_commit_and_search_for_none() {
        let id = "0123456789abcdef0123456789abcdef01234567";
        let commit = format!("commit_id({id})");
        for rev in [
            "trunk()",
            "main",
            "feature/x",
            "v1.0.0",
            "release-1.2",
            id,
            &commit,
        ] {
            assert!(check_rev(None, Some(rev)).is_ok(), "{rev}");
        }
        for rev in [
            "",
            "all()",
            "::main",
            "a..b",
            "a|b",
            "latest(all())",
            "description(x)",
            "commit_id(all())",
            "x & y",
            "~x",
            "main-",
            "main+",
            "main-+-",
            "commit_id(main-)",
        ] {
            assert!(check_rev(None, Some(rev)).is_err(), "{rev}");
            assert!(check_rev(Some(&UserId::new()), Some(rev)).is_ok(), "{rev}");
        }
        assert!(check_rev(None, None).is_ok());
    }
}
