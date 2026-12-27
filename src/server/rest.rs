//! The JSON REST API under `/api/v1`, outside the Shelter protocol (which lives under
//! `/api/shelter/v1`, see [`crate::server::api`]). Native method files under
//! `src/routes/api/v1` hand their requests to these functions.
//!
//! Project resources follow the protocol's routing: the catch-all route
//! `/api/v1/projects/[...rest]` takes its first two path segments as the project path
//! (`owner/name`) and the rest as the resource. Segments are percent-decoded one by one, so a
//! revision with a `/` (a bookmark like `feature/x`) is one segment when its `/` is encoded as
//! `%2F`:
//!
//! | Resource | Response |
//! | --- | --- |
//! | `refs` | [`ProjectRefs`](crate::server::reads::ProjectRefs) |
//! | `revisions/{rev…}` | [`CommitView`](crate::server::reads::CommitView) of the one commit `rev` names; the rest of the path is the revision |
//! | `log?revset=R&offset=N&limit=N` | [`LogPage`](crate::server::reads::LogPage) |
//! | `commits/{commit id}` | [`CommitView`](crate::server::reads::CommitView) |
//! | `files/{rev}[/{path…}]` | [`PathView`](crate::server::reads::PathView): a directory's entries or a file |
//! | `raw/{rev}/{path…}` | the file's bytes |
//! | `diff/{rev…}` | [`DiffView`](crate::server::reads::DiffView) of the one commit `rev` names, against its parents |
//! | `compare/{from}/{to}` | [`DiffView`](crate::server::reads::DiffView) from `from`'s tree to `to`'s |
//! | `compare/{from}/{to}/changes` | [`CompareChanges`](crate::server::compare::CompareChanges): the changes of `from..to`, grouped by the merged proposal groups that landed them |
//! | `compare/{from}/{to}/closures` | [`OutputClosureDiff`](crate::server::nix_diff::OutputClosureDiff)s for packages built at both `from` and `to` |
//! | `conflicts/{rev}` | [`CommitConflicts`](crate::server::reads::CommitConflicts): the conflicted paths of the one commit `rev` names |
//! | `conflicts/{rev}/{path…}` | [`ConflictDetail`](crate::server::reads::ConflictDetail): the conflict at the path, as regions |
//! | `flake/{rev}` | [`FlakeView`](crate::server::reads::FlakeView) of the one commit `rev` names; `no_flake` (404) when it has neither `flake.nix` nor `flake.lock` |
//! | `proposals?state=open\|draft\|merged\|closed&author=U&source_ref=R&offset=N&limit=N` | [`ProposalPage`](crate::server::proposals::dto::ProposalPage), most recently updated first (at most 100 per page); `author=@me` is the caller |
//! | `proposals/{n}` | [`ProposalDetail`](crate::server::proposals::dto::ProposalDetail) of proposal `#n` (`proposal_not_found`, 404) |
//! | `proposals/{n}/links` | [`ProposalLinks`](crate::server::proposals::links::ProposalLinks): the links of proposal `#n` to other proposals, and theirs to it |
//! | `proposals/{n}/threads?revision=V` | [`DiffThreads`](crate::server::proposals::threads::DiffThreads): the diff threads positioned at revision `V` (default: the latest), with per-file counts |
//! | `proposals/{n}/reviews` | [`ProposalReviewView`](crate::server::proposals::reviews::ProposalReviewView)s of proposal `#n`, oldest first |
//! | `proposals/{n}/progress` | the caller's [`ProposalReviewProgress`](crate::server::proposals::reviews::ProposalReviewProgress): files viewed and changes reviewed that are still valid |
//! | `proposals/{n}/timeline` | [`ProposalTimeline`](crate::server::proposals::reviews::ProposalTimeline): the last comments, reviews, events, and revisions, oldest first; `?until=` takes the `earlier` of a page for the one before it |
//! | `proposals/{n}/evolution` | [`ProposalEvolution`](crate::server::proposals::evolution::ProposalEvolution): each change across the revisions |
//! | `proposals/{n}/interdiff?from=V&to=V&hide_rebase_only=true\|false` | [`ProposalInterdiff`](crate::server::proposals::evolution::ProposalInterdiff) (`to` defaults to the latest revision, `from` to the one before; `revision_not_found`, 404) |
//! | `releases?q=TEXT&offset=N&limit=N` | [`ReleaseList`](crate::server::releases::ReleaseList): published releases newest first (at most 100 per page), without `closureDiff`, and drafts for a maintainer |
//! | `releases/{tag}` | [`ReleaseView`](crate::server::releases::ReleaseView) (`release_not_found`, 404) |
//! | `releases/{tag}/{file}` | the bytes of a published release's file: its source archive, or the NAR of a pinned package |
//! | `collaborators` | [`CollaboratorSettings`](crate::server::collaborators::CollaboratorSettings): the owner, the collaborators, and the open invites, for a maintainer. Like the writes below it, it takes the guard `?project_id=HEX` (`project_id_mismatch`, 409) |
//! | `nix-cache`, `nix-cache/nix-cache-info` | the `nix-cache-info` of the project's Nix binary cache ([`nix_cache`](crate::server::nix_cache)) |
//! | `nix-cache/{hash}.narinfo` | the `.narinfo` of a NAR the cache holds (`narinfo_not_found`, 404) |
//! | `nix-cache/nar/{hash}.nar` | the NAR's bytes (`nar_not_found`, 404) |
//!
//! A project and its subprojects (`owner/name+wiki`) number their proposals together, but each
//! path answers for its own repository only. The `404 proposal_not_found` of a number that another
//! one of them has names that project in its message.
//!
//! A repeated query parameter takes its first value ([`api::param`]).
//!
//! Visitors without an account read the releases, the Nix cache, the refs, and single commits and
//! their files of a public project; anything else answers them `401 unauthorized`. Every other
//! request needs a caller ([`ApiCaller`](crate::server::auth::ApiCaller): a browser
//! session or a bearer token; reads also take an API token as the HTTP Basic password,
//! [`ReadCaller`](crate::server::auth::ReadCaller), for `netrc`), who is also the viewer of a
//! proposal's merge gates.
//!
//! Writes (`POST`, `PATCH`, `PUT`, `DELETE`) route like the reads. A `POST`, `PATCH`, or `PUT`
//! body is JSON of at most [`MAX_JSON_BODY`] bytes (`413 too_large`, else `400 bad_json`); an
//! empty body reads as `{}`. The project must exist (`404 project_not_found`). The proposal lifecycle
//! ([`service`](crate::server::proposals::service)) answers each with a
//! [`ProposalDetail`](crate::server::proposals::dto::ProposalDetail):
//!
//! | Write | Body | Effect |
//! | --- | --- | --- |
//! | `POST proposals` | [`CreateProposal`](crate::server::proposals::service::CreateProposal) | opens a proposal (`201`) |
//! | `PATCH proposals/{n}` | [`ProposalPatch`](crate::server::proposals::service::ProposalPatch) | edits the title, body, state (`draft`, `open` also reopening, `closed`), or the issues it closes |
//! | `PUT proposals/{n}/cuts/{change_id}` | `{ "replaces"?: change_id }` | adds a cut point, or moves the one at `replaces` |
//! | `DELETE proposals/{n}/cuts/{change_id}` | — | removes a cut point |
//! | `POST proposals/{n}/threads` | [`NewThread`](crate::server::proposals::threads::NewThread) | opens a diff thread (`201`, [`DiffThread`](crate::server::proposals::threads::DiffThread)) |
//! | `POST proposals/{n}/threads/{id}/comments` | [`NewComment`](crate::server::proposals::threads::NewComment) | replies (`201`, [`DiffComment`](crate::server::proposals::threads::DiffComment)) |
//! | `PATCH proposals/{n}/threads/{id}/comments/{comment_id}` | `{ "body" }` | edits the caller's comment ([`DiffComment`](crate::server::proposals::threads::DiffComment)) |
//! | `DELETE proposals/{n}/threads/{id}/comments/{comment_id}` | — | deletes the caller's comment ([`DeletedComment`](crate::server::proposals::threads::DeletedComment)) |
//! | `PUT`/`DELETE proposals/{n}/threads/{id}/resolved` | — | resolves or unresolves a thread ([`DiffThread`](crate::server::proposals::threads::DiffThread)) |
//!
//! The thread writes answer with the thread or comment instead of a `ProposalDetail` (see
//! [`threads`](crate::server::proposals::threads)).
//!
//! Link writes ([`links`](crate::server::proposals::links)) answer with the proposal's
//! [`ProposalLinks`](crate::server::proposals::links::ProposalLinks):
//!
//! | Write | Body | Effect |
//! | --- | --- | --- |
//! | `POST proposals/{n}/links` | [`AddProposalLink`](crate::server::proposals::links::AddProposalLink) (`{ "to": "owner/name#N", "kind": "depends_on" }`) | links proposal `#n` to another one (`201`) |
//! | `DELETE proposals/{n}/links/{owner}/{name}/{m}` | — | removes its link to proposal `#m` of the project `owner/name` |
//! | `DELETE proposals/{n}/links/hidden/{kind}` | — | removes its links of a kind to every proposal that the caller may not read |
//!
//! Review writes ([`reviews`](crate::server::proposals::reviews)) answer with their own types:
//!
//! | Write | Body | Effect |
//! | --- | --- | --- |
//! | `POST proposals/{n}/reviews` | [`SubmitReview`](crate::server::proposals::reviews::SubmitReview) | submits a review (`201`, a [`ProposalReviewView`](crate::server::proposals::reviews::ProposalReviewView)). A verdict names its `head_commit_id`, and a `scope` its `group_id` and `commit_ids` |
//! | `PUT proposals/{n}/files/viewed/{path…}` | — | marks the file viewed at its current content ([`ProposalReviewProgress`](crate::server::proposals::reviews::ProposalReviewProgress)) |
//! | `DELETE proposals/{n}/files/viewed/{path…}` | — | clears the mark |
//! | `PUT proposals/{n}/changes/{change_id}/reviewed` | — | marks the change reviewed at its current commit ([`ProposalReviewProgress`](crate::server::proposals::reviews::ProposalReviewProgress)) |
//! | `DELETE proposals/{n}/changes/{change_id}/reviewed` | — | clears the mark |
//!
//! `POST proposals/{n}/merge?dry_run=true|false` takes a
//! [`MergeRequest`](crate::server::proposals::merge::MergeRequest) (`head_commit_id`, required:
//! the proposal head the caller saw; `groups`, `strategy`, `message`, `delete_bookmark`,
//! `close_issues`) and answers a
//! [`MergeResult`](crate::server::proposals::merge::MergeResult); a dry run publishes nothing.
//! It fails with `409` `not_mergeable`, `merge_conflict`, `signature_required`,
//! `bookmark_in_use` or `bookmark_pinned` (it would delete or rewrite the project's default
//! bookmark, or one that a release pins), or `stale_state` (also when the head is no longer
//! `head_commit_id`) ([`merge`](crate::server::proposals::merge)).
//!
//! `POST proposals/{n}/merge-set?dry_run=true|false` merges a proposal after every unmerged one it
//! depends on ([`links`](crate::server::proposals::links)). A dry run takes no body and answers the
//! [`MergeSetPlan`](crate::server::proposals::links::MergeSetPlan). The merge takes a
//! [`MergeSetRequest`](crate::server::proposals::links::MergeSetRequest) with `path`, `number`, and
//! `head_commit_id` of each proposal in the order of that plan, and answers a
//! [`MergeSetResult`](crate::server::proposals::links::MergeSetResult), also when a merge failed
//! after others landed. A `409` means that nothing merged: `stale_state` when the plan changed,
//! `not_mergeable` when a proposal isn't ready (`details.proposals` is the plan's), or the error
//! of the first merge.
//!
//! Release writes ([`releases`](crate::server::releases)) need a maintainer (`403 forbidden`)
//! and a project that is no subproject (`400 no_releases`), and answer with a
//! [`ReleaseView`](crate::server::releases::ReleaseView):
//!
//! | Write | Body | Effect |
//! | --- | --- | --- |
//! | `POST releases` | [`ReleaseBody`](crate::server::releases::ReleaseBody) | saves a draft, or publishes with `publish` (`201`) |
//! | `PATCH releases/{tag}` | [`ReleasePatch`](crate::server::releases::ReleasePatch) | edits a draft, and publishes it with `publish`; with only `wiki`, sets the wiki version of a published release |
//! | `DELETE releases/{tag}` | — | deletes a draft (`204`) |
//!
//! The `wiki` of a release ([`WikiVersion`](crate::server::release_pins::WikiVersion)) is
//! `{ "kind": "tag" }` (the default), `{ "kind": "bookmark", "name": "v1" }`,
//! `{ "kind": "change", "name": "kxqpzsnm" }`, or `{ "kind": "none" }`. A version that can't be
//! pinned is `400 bad_wiki_version`, `404 wiki_not_found` or `wiki_version_not_found`, or `409`
//! `wiki_version_required` or `wiki_conflicted` ([`release_pins`](crate::server::release_pins)).
//!
//! A published release that shows a change keeps its commit (`wikiCommit`) when `wiki` names the
//! same change again, so writing back what was read changes nothing. To move it to another commit
//! of the change, name that commit: `{ "kind": "change", "name": "<commit ID>" }`.
//! `wikiUnreviewed` says that nobody may have reviewed `wikiCommit`: neither the wiki's trunk nor
//! merged proposals have all of its history.
//!
//! Collaborator writes ([`collaborators`](crate::server::collaborators)) need a project admin
//! (`403 forbidden`), except that everyone may leave, and a project that is no subproject
//! (`400 follows_parent`). They answer with the
//! [`Collaborator`](crate::server::collaborators::Collaborator):
//!
//! | Write | Body | Effect |
//! | --- | --- | --- |
//! | `POST collaborators` | `{ "username", "role" }` | invites a user (`201`; `404 unknown_user`, `409 is_owner` or `already_listed`) |
//! | `PATCH collaborators/{username}` | `{ "role" }` | changes the role of a collaborator or an open invite (`404 collaborator_not_found`) |
//! | `DELETE collaborators/{username}` | — | removes a collaborator, or cancels an open invite |
//! | `DELETE collaborators/@me` | — | the caller leaves (`204`; `404 not_a_collaborator`, `409 is_owner` for the owner) |
//!
//! Other writes answer `404 not_found`.
//!
//! Every error is a JSON body `{"code": "...", "message": "..."}` with its status, plus
//! `details` when the error has structured data (a merge's gate report or conflicted paths).

use std::pin::Pin;

use jj_lib::object_id::ObjectId as _;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use shelter_proto::rest::AUTHOR_CALLER;
use treat::axum::Json;
use treat::axum::body::{Body, Bytes};
use treat::axum::http::HeaderValue;
use treat::axum::http::Method;
use treat::axum::http::StatusCode;
use treat::axum::http::header;
use treat::axum::response::IntoResponse as _;
use treat::axum::response::Response;

use crate::AppState;
use crate::server::access;
use crate::server::api;
use crate::server::api::{IMMUTABLE_PRIVATE, QueryPairs, attachment, param};
use crate::server::ci_automation;
use crate::server::ci_bisect;
use crate::server::ci_cve;
use crate::server::ci_repro;
use crate::server::ci_runner_api::file_body;
use crate::server::collaborators;
use crate::server::compare;
use crate::server::entities::user;
use crate::server::enums::{ProposalLinkKind, ProposalState};
use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::fetch_hosts::{self, UpsertProjectFetchHost};
use crate::server::nix_cache;
use crate::server::proposals::dto::ProposalRepo;
use crate::server::proposals::evolution;
use crate::server::proposals::links;
use crate::server::proposals::links::{AddProposalLink, MergeSetRequest, Reference};
use crate::server::proposals::merge;
use crate::server::proposals::merge::MergeRequest;
use crate::server::proposals::pins::{self, UpdateProposalPinBody};
use crate::server::proposals::reviews;
use crate::server::proposals::reviews::SubmitReview;
use crate::server::proposals::service;
use crate::server::proposals::service::CreateProposal;
use crate::server::proposals::service::ProposalPatch;
use crate::server::proposals::service::{ProposalFilter, ProposalSort};
use crate::server::proposals::threads;
use crate::server::reads;
use crate::server::reads::DiffView;
use crate::server::releases;
use crate::server::releases::{MAX_RELEASES, ReleaseBody, ReleasePatch, ReleaseQuery};
use crate::server::repo::files;
use crate::server::repo::job::MERGES_BUSY;
use crate::server::repo::merges;
use crate::server::scip_index;
use crate::server::secrets::{self, UpsertProjectSecret};
use crate::server::storage::ProjectPath;
use crate::server::visitors;
use shelter_proto::http::error_code::{PACKS_CHECKING, UPLOADS_BUSY};

pub const MAX_JSON_BODY: u64 = 1 << 20;
/// Larger body limit for CI debug file uploads (4 MiB file base64-encoded + JSON wrapper).
pub const MAX_DEBUG_JSON_BODY: u64 = 6 << 20;

/// The JSON body of every REST error; `details` only when the error has them.
#[derive(Serialize)]
struct ErrorBody<'a> {
    code: &'a str,
    message: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    details: Option<&'a serde_json::Value>,
}

pub fn error_response(err: ApiError) -> Response {
    if err.status.is_server_error() {
        tracing::error!(code = err.code, "{}", err.message);
    }
    let body = ErrorBody {
        code: err.code,
        message: &err.message,
        details: err.details.as_ref(),
    };
    let mut response = (err.status, Json(body)).into_response();
    if [visitors::BUSY, MERGES_BUSY, UPLOADS_BUSY, PACKS_CHECKING].contains(&err.code) {
        let headers = response.headers_mut();
        headers.insert(header::RETRY_AFTER, visitors::RETRY_AFTER);
    }
    response
}

fn json<T: Serialize>(value: &T) -> Response {
    Json(value).into_response()
}

/// A `text/plain` response, for the Nix binary cache protocol's metadata reads.
fn plain(text: impl Into<String>) -> Response {
    let mut response = text.into().into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

/// `GET /api/v1/projects/{segments…}` supporting job-scoped `shld_` debug tokens and WebSocket
/// TTY upgrades strictly on `ci/jobs/{job_id}/...`.
pub async fn project_get_with_debug(
    state: &AppState,
    caller: Option<&crate::server::ci_debug::DebugCaller>,
    segments: &[String],
    query: &QueryPairs,
    headers: &treat::axum::http::HeaderMap,
    ws: Option<treat::axum::extract::ws::WebSocketUpgrade>,
) -> Response {
    let (path_segs, resource_segs) = split_resource(segments);
    let parts: Vec<&str> = resource_segs.iter().map(String::as_str).collect();
    if let ["ci", "jobs", job_id, tail @ ..] = parts.as_slice() {
        let answer = async {
            let resolved_caller: crate::server::ci_debug::DebugCaller = match caller {
                Some(c) => c.clone(),
                None => {
                    // Allow `?token=shld_...` only on WebSocket TTY upgrade requests where
                    // browsers cannot pass a custom Authorization header.
                    if ws.is_some()
                        && let Some(raw) = param(query, "token")
                    {
                        let ident = crate::server::ci_debug::verify_debug_token(state, raw).await?;
                        crate::server::ci_debug::DebugCaller::DebugToken(ident)
                    } else {
                        return Err(access::sign_in_required());
                    }
                }
            };
            let path = reads::project_path(&path_segs.join("/"))?;
            Box::pin(crate::server::ci_debug::handle_rest(
                state,
                &resolved_caller,
                &path,
                &Method::GET,
                job_id,
                tail,
                query,
                headers,
                ws,
                &[],
            ))
            .await
        };
        return answer.await.unwrap_or_else(error_response);
    }

    match caller {
        Some(crate::server::ci_debug::DebugCaller::DebugToken(_)) => error_response(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "debug_token_scope",
            "Job-scoped debug tokens are only accepted on their assigned CI job debug endpoints",
        )),
        Some(crate::server::ci_debug::DebugCaller::User(user, _)) => {
            project_get(state, Some(user), segments, query).await
        }
        None => project_get(state, None, segments, query).await,
    }
}

/// `POST /api/v1/projects/{segments…}` supporting `shld_` debug tokens strictly on `ci/jobs/{job_id}/...`.
pub async fn project_post_with_debug(
    state: &AppState,
    caller: &crate::server::ci_debug::DebugCaller,
    segments: &[String],
    query: &QueryPairs,
    headers: &treat::axum::http::HeaderMap,
    body: Body,
) -> Response {
    let (path_segs, resource_segs) = split_resource(segments);
    let parts: Vec<&str> = resource_segs.iter().map(String::as_str).collect();
    if let ["ci", "jobs", job_id, tail @ ..] = parts.as_slice() {
        return debug_write(
            state,
            caller,
            path_segs,
            Method::POST,
            job_id,
            tail,
            query,
            headers,
            body,
        )
        .await;
    }
    match caller {
        crate::server::ci_debug::DebugCaller::User(user, _) => {
            project_post(state, user, segments, query, body).await
        }
        crate::server::ci_debug::DebugCaller::DebugToken(_) => error_response(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "debug_token_scope",
            "Job-scoped debug tokens are only accepted on their assigned CI job debug endpoints",
        )),
    }
}

/// `PUT /api/v1/projects/{segments…}` supporting `shld_` debug tokens strictly on `ci/jobs/{job_id}/...`.
pub async fn project_put_with_debug(
    state: &AppState,
    caller: &crate::server::ci_debug::DebugCaller,
    segments: &[String],
    query: &QueryPairs,
    headers: &treat::axum::http::HeaderMap,
    body: Body,
) -> Response {
    let (path_segs, resource_segs) = split_resource(segments);
    let parts: Vec<&str> = resource_segs.iter().map(String::as_str).collect();
    if let ["ci", "jobs", job_id, tail @ ..] = parts.as_slice() {
        return debug_write(
            state,
            caller,
            path_segs,
            Method::PUT,
            job_id,
            tail,
            query,
            headers,
            body,
        )
        .await;
    }
    match caller {
        crate::server::ci_debug::DebugCaller::User(user, _) => {
            project_put(state, user, segments, body).await
        }
        crate::server::ci_debug::DebugCaller::DebugToken(_) => error_response(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "debug_token_scope",
            "Job-scoped debug tokens are only accepted on their assigned CI job debug endpoints",
        )),
    }
}

/// `DELETE /api/v1/projects/{segments…}` supporting `shld_` debug tokens strictly on `ci/jobs/{job_id}/...`.
pub async fn project_delete_with_debug(
    state: &AppState,
    caller: &crate::server::ci_debug::DebugCaller,
    segments: &[String],
    query: &QueryPairs,
    headers: &treat::axum::http::HeaderMap,
) -> Response {
    let (path_segs, resource_segs) = split_resource(segments);
    let parts: Vec<&str> = resource_segs.iter().map(String::as_str).collect();
    if let ["ci", "jobs", job_id, tail @ ..] = parts.as_slice() {
        return debug_write(
            state,
            caller,
            path_segs,
            Method::DELETE,
            job_id,
            tail,
            query,
            headers,
            Body::empty(),
        )
        .await;
    }
    match caller {
        crate::server::ci_debug::DebugCaller::User(user, _) => {
            project_delete(state, user, segments, query).await
        }
        crate::server::ci_debug::DebugCaller::DebugToken(_) => error_response(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "debug_token_scope",
            "Job-scoped debug tokens are only accepted on their assigned CI job debug endpoints",
        )),
    }
}

#[allow(clippy::too_many_arguments)]
async fn debug_write(
    state: &AppState,
    caller: &crate::server::ci_debug::DebugCaller,
    path_segs: &[String],
    method: Method,
    job_id: &str,
    tail: &[&str],
    query: &QueryPairs,
    headers: &treat::axum::http::HeaderMap,
    body: Body,
) -> Response {
    let answer = async {
        let bytes = api::read_body(body, MAX_DEBUG_JSON_BODY).await?;
        let path = reads::project_path(&path_segs.join("/"))?;
        Box::pin(crate::server::ci_debug::handle_rest(
            state, caller, &path, &method, job_id, tail, query, headers, None, &bytes,
        ))
        .await
    };
    answer.await.unwrap_or_else(error_response)
}

/// `GET /api/v1/projects/{segments…}` by `caller`, with the decoded path segments after
/// `/api/v1/projects/`. A visitor (`None`) reads public projects, within [`visitors`]' limits.
pub async fn project_get(
    state: &AppState,
    caller: Option<&user::Model>,
    segments: &[String],
    query: &QueryPairs,
) -> Response {
    let user = caller.map(|caller| &caller.id);
    let answer = async {
        let (path, resource) = split_resource(segments);
        let path = access::project_path(state, user, &path.join("/")).await?;
        let parts: Vec<&str> = resource.iter().map(String::as_str).collect();
        if caller.is_none() {
            check_visitor(&parts)?;
        }
        let limit = &state.registry.caches().visitor_transfers;
        let (read, permit) = match parts.as_slice() {
            // A stored file needs no work of the project's repository.
            ["nix-cache", ..] | ["releases", _, _] => (None, visitors::admit(limit, user).await?),
            _ => {
                let read = visitors::admit_read(state, user, &path).await?;
                (read, visitors::admit_now(limit, user)?)
            }
        };
        let answer = async {
            if caller.is_none() {
                check_public(state, &path, &parts).await?;
            }
            self::resource(state, caller, path, resource, &parts, query).await
        };
        let response = visitors::within(&read, answer).await?;
        drop(read);
        Ok(visitors::hold(state, response, user, permit))
    };
    answer.await.unwrap_or_else(error_response)
}

async fn resource(
    state: &AppState,
    caller: Option<&user::Model>,
    path: ProjectPath,
    resource: &[String],
    parts: &[&str],
    query: &QueryPairs,
) -> ApiResult<Response> {
    let user = || caller.ok_or_else(access::sign_in_required);
    match parts {
        ["proposals"] => {
            let filter = ProposalFilter {
                repo: Some(ProposalRepo::of(path.as_str())),
                state: param(query, "state").map(proposal_state).transpose()?,
                author: param(query, "author")
                    .map(|author| match author {
                        AUTHOR_CALLER => Ok(user()?.username.clone()),
                        author => Ok::<_, ApiError>(author.to_owned()),
                    })
                    .transpose()?,
                source_ref: param(query, "source_ref").map(str::to_owned),
                sort: ProposalSort::Recent,
                offset: number(query, "offset")?.map_or(0, |offset| offset as u64),
                limit: number(query, "limit")?.map(|limit| limit as u64),
                ..ProposalFilter::default()
            };
            let caller = user()?;
            Ok(json(
                &boxed(|| service::list(state, caller, &path, filter)).await?,
            ))
        }
        ["proposals", n] => {
            let number = proposal_number(n)?;
            let caller = user()?;
            Ok(json(
                &boxed(|| service::detail(state, caller, &path, number)).await?,
            ))
        }
        ["proposals", n, "links"] => {
            let number = proposal_number(n)?;
            Ok(json(&links::list(state, user()?, &path, number).await?))
        }
        ["proposals", n, "pins"] => {
            let number = proposal_number(n)?;
            Ok(json(
                &boxed(|| pins::list_pins(state, caller, &path, number)).await?,
            ))
        }
        ["proposals", n, "threads"] => {
            let revision = number(query, "revision")?.map(|version| version as i64);
            let number = proposal_number(n)?;
            Ok(json(
                &threads::list(state, user()?, &path, number, revision).await?,
            ))
        }
        ["proposals", n, "reviews"] => {
            let number = proposal_number(n)?;
            Ok(json(&reviews::list(state, &path, number).await?))
        }
        ["proposals", n, "progress"] => {
            let number = proposal_number(n)?;
            Ok(json(
                &reviews::progress(state, user()?, &path, number).await?,
            ))
        }
        ["proposals", n, "timeline"] => {
            let number = proposal_number(n)?;
            Ok(json(
                &reviews::timeline(state, user()?, &path, number, param(query, "until")).await?,
            ))
        }
        ["proposals", n, "evolution"] => {
            let (caller, number) = (user()?, proposal_number(n)?);
            Ok(json(
                &boxed(|| evolution::evolution(state, caller, &path, number)).await?,
            ))
        }
        ["proposals", n, "interdiff"] => {
            let number = proposal_number(n)?;
            let version = |name| -> ApiResult<Option<i32>> {
                Ok(self::number(query, name)?.map(|v| i32::try_from(v).unwrap_or(i32::MAX)))
            };
            let hide = flag(query, "hide_rebase_only")?;
            let (from, to) = (version("from")?, version("to")?);
            let interdiff =
                boxed(|| evolution::interdiff(state, &path, number, from, to, hide)).await?;
            Ok(json(&interdiff))
        }
        ["collaborators"] => {
            let guard = api::query_guard(query)?;
            let list = Box::pin(collaborators::list(state, user()?, path.as_str(), guard));
            Ok(json(&list.await?))
        }
        ["secrets"] => Ok(json(&secrets::list(state, user()?, &path).await?)),
        ["secrets", "audit"] => {
            let limit = number(query, "limit")?.map_or(50, |n| n as u64);
            Ok(json(
                &secrets::list_audit(state, user()?, &path, limit).await?,
            ))
        }
        ["fetch-hosts"] => Ok(json(
            &fetch_hosts::list_fetch_hosts_inner(state, user()?, path.as_str()).await?,
        )),
        ["input-grants"] => Ok(json(
            &fetch_hosts::list_input_grants_inner(state, user()?, path.as_str()).await?,
        )),
        ["trunk", "cves"] => Ok(json(
            &boxed(|| ci_cve::trunk_cves(state, caller.map(|user| &user.id), &path)).await?,
        )),
        ["ssh-ca"]
        | ["effects"]
        | ["ci-schedules"]
        | ["scratch-runs"]
        | ["scratch-runs", _]
        | ["reproducibility"]
        | ["reproducibility", _, "nars", _, _]
        | ["scip", _] => {
            let caller = user()?;
            Box::pin(project_get_nix_forge(state, caller, &path, parts, query)).await
        }
        ["releases"] => {
            let signed = |value: Option<usize>| value.map(|n| i64::try_from(n).unwrap_or(i64::MAX));
            let list = ReleaseQuery {
                search: param(query, "q").unwrap_or_default().to_owned(),
                offset: signed(number(query, "offset")?).unwrap_or(0),
                limit: signed(number(query, "limit")?).unwrap_or(MAX_RELEASES as i64),
                compare_first: false,
            };
            Ok(json(
                &boxed(|| releases::list(state, caller, &path, list)).await?,
            ))
        }
        ["nix-cache"] | ["nix-cache", "nix-cache-info"] => {
            Ok(plain(nix_cache::info(state, path.as_str()).await?))
        }
        ["nix-cache", "public-key"] => {
            Ok(plain(nix_cache::public_key(state, path.as_str()).await?))
        }
        ["nix-cache", file] => {
            let hash = file.strip_suffix(".narinfo").ok_or_else(|| {
                ApiError::not_found("narinfo_not_found", "no such NAR in this cache")
            })?;
            Ok(plain(
                boxed(|| nix_cache::narinfo(state, path.as_str(), hash)).await?,
            ))
        }
        ["nix-cache", "nar", file] => {
            let hash = file
                .strip_suffix(".nar")
                .ok_or_else(|| ApiError::not_found("nar_not_found", "no such NAR in this cache"))?;
            Ok(boxed(|| nix_cache::nar_response(state, path.as_str(), hash)).await?)
        }
        ["releases", tag] => Ok(json(
            &boxed(|| releases::detail(state, caller, &path, tag)).await?,
        )),
        ["releases", tag, file] => boxed(|| releases::download(state, &path, tag, file)).await,
        ["refs"] => Ok(json(&reads::refs(state, &path).await?)),
        ["log"] => {
            let revset = param(query, "revset");
            let offset = number(query, "offset")?.unwrap_or(0);
            let limit = number(query, "limit")?;
            Ok(json(
                &reads::log(state, &path, revset, offset, limit).await?,
            ))
        }
        ["revisions", rev @ ..] if !rev.is_empty() => {
            Ok(json(&reads::resolve(state, &path, &rev.join("/")).await?))
        }
        ["commits", id] => Ok(json(&reads::commit(state, &path, id).await?)),
        ["diff", rev @ ..] if !rev.is_empty() => Ok(json(&comparison(
            boxed(async || reads::diff(state, &path, &rev.join("/")).await).await?,
        )?)),
        ["conflicts", rev] => Ok(json(&reads::conflicts(state, &path, rev).await?)),
        ["conflicts", rev, file @ ..] => {
            let detail =
                boxed(async || reads::conflict(state, &path, rev, &file.join("/")).await).await?;
            Ok(json(&detail))
        }
        ["compare", from, to] => Ok(json(&comparison(
            boxed(|| reads::compare(state, &path, from, to)).await?,
        )?)),
        ["compare", from, to, "changes"] => Ok(json(
            &boxed(|| compare::changes(state, &path, from, to)).await?,
        )),
        ["compare", from, to, "closures"] => Ok(json(
            &ci_automation::compare_closures(state, &user()?.id, &path, from, to).await?,
        )),
        ["ci", "bisect"] => {
            let caller = user()?;
            let project_row = access::readable(&state.db, &caller.id, path.as_str()).await?;
            let runs = Box::pin(ci_bisect::list_bisect_runs_inner(
                state,
                caller,
                &project_row,
                20,
            ))
            .await?;
            Ok(json(&runs))
        }
        ["ci", "bisect", id] => {
            let caller = user()?;
            let run_id: i64 = id.parse().map_err(|_| {
                ApiError::bad_request("bad_bisect_id", "bisect id must be an integer")
            })?;
            let project_row = access::readable(&state.db, &caller.id, path.as_str()).await?;
            let run = Box::pin(ci_bisect::get_bisect_run_inner(
                state,
                caller,
                &project_row,
                run_id,
            ))
            .await?;
            Ok(json(&run))
        }
        ["flake", rev] => match reads::flake(state, &path, Some(*rev)).await? {
            Some(view) => Ok(json(&view)),
            None => Err(ApiError::not_found(
                "no_flake",
                format!("{rev} has neither flake.nix nor flake.lock"),
            )),
        },
        ["files", rev, file @ ..] => {
            let view = reads::browse(state, &path, Some(rev), &file.join("/")).await?;
            Ok(json(&view))
        }
        ["raw", rev, file @ ..] if !file.is_empty() => {
            let file_path = file.join("/");
            let raw = reads::raw(state, &path, rev, &file_path).await?;
            Ok(raw_response(rev, &file_path, raw))
        }
        _ => Err(unknown_resource(&Method::GET, resource)),
    }
}

/// Refuses a visitor without an account every resource that is slow or has no end of forms, by
/// the rules of the pages ([`visitors`]).
fn check_visitor(parts: &[&str]) -> ApiResult<()> {
    match parts {
        ["refs"] | ["commits", _] | ["nix-cache", ..] | ["releases", ..] => Ok(()),
        ["revisions" | "diff", rev @ ..] => visitors::check_rev(None, Some(&rev.join("/"))),
        ["files" | "raw" | "flake", rev, ..] => visitors::check_rev(None, Some(rev)),
        _ => Err(access::sign_in_required()),
    }
}

/// Refuses a visitor a resource of a commit that isn't public, as if there were none.
async fn check_public(state: &AppState, path: &ProjectPath, parts: &[&str]) -> ApiResult<()> {
    let rev = match parts {
        ["commits", id] => return visitors::check_commit(state, None, path, id).await,
        ["revisions" | "diff", rev @ ..] => rev.join("/"),
        ["files" | "raw" | "flake", rev, ..] => (*rev).to_owned(),
        _ => return Ok(()),
    };
    visitors::check_reads(state, None, path, Some(&rev)).await
}

/// `diff`, or `422 too_complex` if the server doesn't compute it.
fn comparison(diff: DiffView) -> ApiResult<DiffView> {
    if diff.too_complex {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            merges::TOO_COMPLEX,
            "too complex to compare here; `jj diff` in a clone shows it",
        ));
    }
    Ok(diff)
}

/// The REST writes (`POST`, `PATCH`, `PUT`, `DELETE`) by `caller`, which the method files of
/// `src/routes/api/v1/projects/[...rest]` call; a `PUT` takes no query parameters.
pub async fn project_post(
    state: &AppState,
    caller: &user::Model,
    segments: &[String],
    query: &QueryPairs,
    body: Body,
) -> Response {
    write(state, caller, Method::POST, segments, query, Some(body))
        .await
        .unwrap_or_else(error_response)
}

pub async fn project_patch(
    state: &AppState,
    caller: &user::Model,
    segments: &[String],
    query: &QueryPairs,
    body: Body,
) -> Response {
    write(state, caller, Method::PATCH, segments, query, Some(body))
        .await
        .unwrap_or_else(error_response)
}

pub async fn project_put(
    state: &AppState,
    caller: &user::Model,
    segments: &[String],
    body: Body,
) -> Response {
    write(
        state,
        caller,
        Method::PUT,
        segments,
        &QueryPairs::new(),
        Some(body),
    )
    .await
    .unwrap_or_else(error_response)
}

pub async fn project_delete(
    state: &AppState,
    caller: &user::Model,
    segments: &[String],
    query: &QueryPairs,
) -> Response {
    write(state, caller, Method::DELETE, segments, query, None)
        .await
        .unwrap_or_else(error_response)
}

/// A write by `caller` to the project resource that `segments` name. It checks the project path,
/// reads the body (none for `DELETE`), and finds the project before it dispatches on the
/// resource, which decodes the body.
async fn write(
    state: &AppState,
    caller: &user::Model,
    method: Method,
    segments: &[String],
    query: &QueryPairs,
    body: Option<Body>,
) -> ApiResult<Response> {
    let (path, resource) = split_resource(segments);
    let path = reads::project_path(&path.join("/"))?;
    let body = match body {
        Some(body) => api::read_body(body, MAX_JSON_BODY).await?,
        None => Bytes::new(),
    };
    // Malformed JSON is `bad_json` whatever the resource; each resource decodes its own type.
    if !body.is_empty() {
        serde_json::from_slice::<serde::de::IgnoredAny>(&body).map_err(|err| {
            ApiError::bad_request("bad_json", format!("invalid JSON body: {err}"))
        })?;
    }
    let project = access::readable(&state.db, &caller.id, path.as_str()).await?;
    tracing::info!(
        user = %caller.id,
        project = %project.id,
        %method,
        resource = resource.join("/"),
        "REST write"
    );
    // Boxed, as the futures of all writes together would take much of a thread's stack.
    let response = Box::pin(apply(
        state,
        caller,
        &path,
        (&method, resource),
        &body,
        query,
    ))
    .await?;
    // The open pages of the project render again, and so do those kept for visitors.
    state.live.touch(path.as_str()).await;
    Ok(response)
}

/// Starts a large future on the heap. Built in place, a debug build keeps copies of it in the frame of
/// [`resource`] or [`apply`], whose arms together would then take a quarter of a thread's stack.
#[inline(never)]
fn boxed<F: Future>(start: impl FnOnce() -> F) -> Pin<Box<F>> {
    Box::pin(start())
}

/// The write `method` of the resource `resource` of the project at `path`, which `caller` may read.
async fn apply(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    (method, resource): (&Method, &[String]),
    body: &Bytes,
    query: &QueryPairs,
) -> ApiResult<Response> {
    let parts: Vec<&str> = resource.iter().map(String::as_str).collect();
    match (method, parts.as_slice()) {
        (&Method::POST, ["releases"]) => {
            let body: ReleaseBody = from_json(body)?;
            let view = boxed(|| releases::create(state, caller, path, body)).await?;
            Ok((StatusCode::CREATED, Json(view)).into_response())
        }
        (&Method::PATCH, ["releases", tag]) => {
            let patch: ReleasePatch = from_json(body)?;
            Ok(json(
                &boxed(|| releases::update(state, caller, path, tag, patch)).await?,
            ))
        }
        (&Method::DELETE, ["releases", tag]) => {
            releases::delete(state, caller, path, tag).await?;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        (_, ["collaborators", person @ ..]) => {
            collaborators::rest_write(state, caller, path, method, person, body, query)
                .await?
                .ok_or_else(|| unknown_resource(method, resource))
        }
        (
            _,
            ["secrets", ..] | ["fetch-hosts", ..] | ["input-grants", ..] | ["scratch-runs", ..],
        ) => {
            Box::pin(project_write_nix_forge(
                state,
                caller,
                path,
                method,
                parts.as_slice(),
                body,
            ))
            .await
        }
        (&Method::POST, ["proposals"]) => {
            let input: CreateProposal = from_json(body)?;
            let detail = boxed(|| service::create(state, caller, path, input)).await?;
            Ok((StatusCode::CREATED, Json(detail)).into_response())
        }
        (&Method::PATCH, ["proposals", n]) => {
            let patch: ProposalPatch = from_json(body)?;
            let number = proposal_number(n)?;
            Ok(json(
                &boxed(|| service::update(state, caller, path, number, patch)).await?,
            ))
        }
        (&Method::PUT, ["proposals", n, "cuts", change]) => {
            let body: CutBody = from_json(body)?;
            let number = proposal_number(n)?;
            let replaces = body.replaces.as_deref();
            let detail = service::set_cut(state, caller, path, number, change, replaces).await?;
            Ok(json(&detail))
        }
        (&Method::DELETE, ["proposals", n, "cuts", change]) => {
            let number = proposal_number(n)?;
            Ok(json(
                &service::remove_cut(state, caller, path, number, change).await?,
            ))
        }
        (&Method::POST, ["proposals", n, "links"]) => {
            let input: AddProposalLink = from_json(body)?;
            let number = proposal_number(n)?;
            let links = links::add(state, caller, path, number, input).await?;
            Ok((StatusCode::CREATED, Json(links)).into_response())
        }
        (&Method::POST, ["proposals", n, "pins", "update"]) => {
            let input: UpdateProposalPinBody = from_json(body)?;
            let number = proposal_number(n)?;
            let result =
                Box::pin(pins::update_pin(state, caller, path, number, &input.input)).await?;
            Ok(json(&result))
        }
        (&Method::DELETE, ["proposals", n, "links", "hidden", kind]) => {
            let number = proposal_number(n)?;
            let kind = kind.parse::<ProposalLinkKind>().map_err(|_| {
                ApiError::bad_request("bad_link_kind", format!("{kind:?} is no kind of link"))
            })?;
            Ok(json(
                &links::remove_hidden(state, caller, path, number, kind).await?,
            ))
        }
        (&Method::DELETE, ["proposals", n, "links", owner, name, linked]) => {
            let number = proposal_number(n)?;
            let to = Reference {
                path: reads::project_path(&format!("{owner}/{name}"))?,
                number: proposal_number(linked)?,
            };
            Ok(json(
                &links::remove(state, caller, path, number, &to).await?,
            ))
        }
        (&Method::POST, ["proposals", n, "merge"]) => {
            let request: MergeRequest = from_json(body)?;
            let number = proposal_number(n)?;
            let result = if flag(query, "dry_run")? {
                boxed(|| merge::preview(state, caller, path, number, request)).await?
            } else {
                boxed(|| merge::merge(state, caller, path, number, request)).await?
            };
            Ok(json(&result))
        }
        (&Method::POST, ["proposals", n, "merge-set"]) => {
            let number = proposal_number(n)?;
            if flag(query, "dry_run")? {
                return Ok(json(
                    &boxed(|| links::plan(state, caller, path, number)).await?,
                ));
            }
            let request: MergeSetRequest = from_json(body)?;
            Ok(json(
                &boxed(|| links::merge_set(state, caller, path, number, request.proposals)).await?,
            ))
        }
        (&Method::POST, ["proposals", n, "threads"]) => {
            let input: threads::NewThread = from_json(body)?;
            let number = proposal_number(n)?;
            let thread = threads::create(state, caller, path, number, input).await?;
            Ok((StatusCode::CREATED, Json(thread)).into_response())
        }
        (&Method::POST, ["proposals", n, "threads", thread, "comments"]) => {
            let input: threads::NewComment = from_json(body)?;
            let number = proposal_number(n)?;
            let comment = threads::reply(state, caller, path, number, thread, input).await?;
            Ok((StatusCode::CREATED, Json(comment)).into_response())
        }
        (&Method::PATCH, ["proposals", n, "threads", thread, "comments", comment]) => {
            let input: threads::CommentEdit = from_json(body)?;
            let number = proposal_number(n)?;
            Ok(json(
                &threads::edit_comment(state, caller, path, number, thread, comment, input).await?,
            ))
        }
        (&Method::DELETE, ["proposals", n, "threads", thread, "comments", comment]) => {
            let number = proposal_number(n)?;
            Ok(json(
                &threads::delete_comment(state, caller, path, number, thread, comment).await?,
            ))
        }
        (&Method::PUT | &Method::DELETE, ["proposals", n, "threads", thread, "resolved"]) => {
            let number = proposal_number(n)?;
            let resolved = method == Method::PUT;
            Ok(json(
                &threads::set_resolved(state, caller, path, number, thread, resolved).await?,
            ))
        }
        (&Method::POST, ["proposals", n, "reviews"]) => {
            let input: SubmitReview = from_json(body)?;
            let number = proposal_number(n)?;
            let review = reviews::submit(state, caller, path, number, input).await?;
            Ok((StatusCode::CREATED, Json(review)).into_response())
        }
        (&Method::PUT | &Method::DELETE, ["proposals", n, "files", "viewed", file @ ..])
            if !file.is_empty() =>
        {
            let number = proposal_number(n)?;
            let mark = method == Method::PUT;
            let file = file.join("/");
            let progress =
                reviews::set_file_viewed(state, caller, path, number, &file, mark).await?;
            Ok(json(&progress))
        }
        (&Method::PUT | &Method::DELETE, ["proposals", n, "changes", change, "reviewed"]) => {
            let number = proposal_number(n)?;
            let mark = method == Method::PUT;
            let progress =
                reviews::set_change_reviewed(state, caller, path, number, change, mark).await?;
            Ok(json(&progress))
        }
        (&Method::POST, ["ci", "bisect"]) => {
            let body: ci_bisect::StartBisectBody = from_json(body)?;
            let run = Box::pin(ci_bisect::start_bisect_inner(
                state,
                caller,
                path,
                body.into(),
            ))
            .await?;
            Ok((StatusCode::CREATED, Json(run)).into_response())
        }
        (&Method::DELETE, ["ci", "bisect", id]) => {
            let run_id: i64 = id.parse().map_err(|_| {
                ApiError::bad_request("bad_bisect_id", "bisect id must be an integer")
            })?;
            let project_row = access::readable(&state.db, &caller.id, path.as_str()).await?;
            let run = Box::pin(ci_bisect::cancel_bisect_run_inner(
                state,
                caller,
                &project_row,
                run_id,
            ))
            .await?;
            Ok(json(&run))
        }
        (&Method::POST, ["flake", "eval"]) => {
            let req: crate::server::nix_eval::EvalAttrRestBody = from_json(body)?;
            let project_row = access::readable(&state.db, &caller.id, path.as_str()).await?;
            let res = Box::pin(crate::server::nix_eval::inspect_flake_attr_inner(
                state,
                &caller.id,
                &project_row.id,
                path,
                req.rev.as_deref(),
                &req.attr_path,
            ))
            .await?;
            Ok(json(&res))
        }
        _ => Err(unknown_resource(method, resource)),
    }
}

/// The body of `PUT proposals/{n}/cuts/{change_id}`.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct CutBody {
    /// The cut point to move to `change_id`.
    replaces: Option<String>,
}

/// The query parameter `name` as a boolean (`true`/`false`, `1`/`0`); absent is false.
fn flag(query: &QueryPairs, name: &str) -> ApiResult<bool> {
    match param(query, name) {
        None | Some("false" | "0") => Ok(false),
        Some("true" | "1") => Ok(true),
        Some(value) => Err(ApiError::bad_request(
            "bad_parameter",
            format!("{name} must be true or false, not {value:?}"),
        )),
    }
}

/// Decodes a JSON body; an empty body reads as `{}`.
pub fn from_json<T: DeserializeOwned>(body: &[u8]) -> ApiResult<T> {
    let body = if body.is_empty() { b"{}" } else { body };
    serde_json::from_slice(body)
        .map_err(|err| ApiError::bad_request("bad_json", format!("invalid request body: {err}")))
}

/// The number of a proposal in a path; anything else names no proposal.
fn proposal_number(text: &str) -> ApiResult<i32> {
    text.parse::<i32>()
        .ok()
        .filter(|number| *number > 0)
        .ok_or_else(|| ApiError::not_found("proposal_not_found", format!("no proposal #{text}")))
}

fn proposal_state(text: &str) -> ApiResult<ProposalState> {
    text.parse().map_err(|_| {
        ApiError::bad_request(
            "bad_parameter",
            format!("state must be draft, open, merged, or closed, not {text:?}"),
        )
    })
}

/// The project path (the first two segments) and the resource.
fn split_resource(segments: &[String]) -> (&[String], &[String]) {
    segments.split_at(segments.len().min(2))
}

/// The `404 not_found` of a resource that `method` does not serve.
fn unknown_resource(method: &Method, resource: &[String]) -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "not_found",
        format!("unknown project resource {method} {:?}", resource.join("/")),
    )
}

/// The response of a raw file. Content that a browser would run (HTML, script) is never sent
/// with its own type: only images and plain text are, and everything else is a download. The
/// sandbox CSP keeps an SVG's scripts from running. A large file is sent as it is read.
///
/// Only a revision that can name nothing but the commit it resolved to (its full ID, or
/// `commit_id(<full ID>)`) is cached as immutable: a bookmark may have a name like a commit ID.
/// A shared cache may keep only an immutable one of a visitor ([`visitors::hold`]).
fn raw_response(rev: &str, file_path: &str, raw: reads::RawFile) -> Response {
    let name = file_path.rsplit('/').next().unwrap_or(file_path);
    let size = raw.large.as_ref().map(|(size, _)| *size);
    let content_type = raw_content_type(name, &raw.bytes, size);
    let hex = raw.commit_id.hex();
    let immutable = rev == hex || rev == format!("commit_id({hex})");
    let mut response = match raw.large {
        Some((_, content)) => Body::from_stream(content).into_response(),
        None => raw.bytes.into_response(),
    };
    let headers = response.headers_mut();
    if let Some(size) = size {
        headers.insert(header::CONTENT_LENGTH, size.into());
    }
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; sandbox"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(if immutable {
            IMMUTABLE_PRIVATE
        } else {
            "private, no-cache"
        }),
    );
    if content_type == "application/octet-stream"
        && let Some(value) = attachment(name)
    {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    response
}

/// The content type of a raw file, whose first bytes are `head` if it has another `size`.
fn raw_content_type(name: &str, head: &[u8], size: Option<u64>) -> &'static str {
    let size = size.unwrap_or(head.len() as u64);
    let extension = name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase());
    match extension.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("avif") => "image/avif",
        Some("ico") => "image/x-icon",
        Some("svg") => "image/svg+xml",
        _ if !files::is_binary_head(head, size) => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// The query parameter `name` as a non-negative number.
fn number(query: &QueryPairs, name: &str) -> ApiResult<Option<usize>> {
    param(query, name)
        .map(|value| {
            // The database takes no larger ones.
            let number = value.parse().ok().filter(|n| i64::try_from(*n).is_ok());
            number.ok_or_else(|| {
                ApiError::bad_request(
                    "bad_parameter",
                    format!("{name} must be a non-negative number, not {value:?}"),
                )
            })
        })
        .transpose()
}

async fn project_get_nix_forge(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    resource: &[&str],
    query: &QueryPairs,
) -> ApiResult<Response> {
    let proj = access::readable(&state.db, &caller.id, path.as_str()).await?;
    match resource {
        ["ssh-ca"] => Ok(json(
            &crate::server::ssh_ca::rest_project_ssh_ca(state, caller, &proj).await?,
        )),
        ["effects"] => {
            let bm = api::param(query, "bookmark");
            let commit = api::param(query, "commit");
            let limit = number(query, "limit")?.map_or(30, |n| n as u64);
            let maintainer =
                crate::server::projects::can_maintain(&state.db, &proj.id, caller).await?;
            Ok(json(
                &crate::server::ci_effects::list_effects_for_project(
                    &state.db, &proj.id, maintainer, bm, commit, limit,
                )
                .await?,
            ))
        }
        ["ci-schedules"] => Ok(json(
            &crate::server::ci_schedules::list_for_project(&state.db, &proj.id).await?,
        )),
        ["scratch-runs"] => {
            let limit = number(query, "limit")?.map_or(20, |n| n as u64);
            Ok(json(
                &crate::server::ci_scratch::list_scratch_runs_inner(
                    state, &caller.id, &proj.id, &proj.path, limit,
                )
                .await?,
            ))
        }
        ["scratch-runs", id] => {
            let scratch_id = scratch_run_id(id)?;
            Ok(json(
                &crate::server::ci_scratch::get_scratch_run_inner(
                    state, &caller.id, &proj.id, &proj.path, scratch_id,
                )
                .await?,
            ))
        }
        ["reproducibility"] => Ok(json(
            &ci_repro::get_reproducibility_inner(state, &caller.id, &proj.id, &proj.path).await?,
        )),
        [
            "reproducibility",
            id,
            "nars",
            index,
            build @ ("original" | "rebuilt"),
        ] => {
            let bad = |_| ApiError::bad_request("bad_id", "Invalid result or output number");
            let (id, index) = (id.parse().map_err(bad)?, index.parse().map_err(bad)?);
            let rebuilt = *build == "rebuilt";
            let nar = ci_repro::open_nar(state, &caller.id, &proj.id, id, index, rebuilt).await?;
            let mut response = file_body(nar).into_response();
            let headers = response.headers_mut();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/x-nix-nar"),
            );
            headers.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-cache"),
            );
            if let Some(value) = attachment(&format!("{id}-{index}-{build}.nar")) {
                headers.insert(header::CONTENT_DISPOSITION, value);
            }
            Ok(response)
        }
        ["scip", "status"] => Ok(json(
            &scip_index::project_status(state, &caller.id, &proj).await?,
        )),
        [
            "scip",
            lookup @ ("occurrences" | "definition" | "references"),
        ] => {
            let required = |name: &str| {
                api::param(query, name).ok_or_else(|| {
                    ApiError::bad_request("missing_parameter", format!("{name} is required"))
                })
            };
            let commit = required("commit")?;
            if *lookup == "occurrences" {
                let file = required("path")?;
                let found =
                    scip_index::read_file_occurrences(state, &caller.id, &proj, commit, file);
                return Ok(json(&found.await?));
            }
            // The file that a `local` symbol is in.
            let file = api::param(query, "path");
            let symbol = required("symbol")?;
            if *lookup == "definition" {
                let found =
                    scip_index::resolve_symbol(state, &caller.id, &proj, commit, symbol, file);
                Ok(json(&found.await?))
            } else {
                let found =
                    scip_index::resolve_references(state, &caller.id, &proj, commit, symbol, file);
                Ok(json(&found.await?))
            }
        }
        _ => Err(ApiError::not_found(
            "not_found",
            "unknown Nix forge REST resource",
        )),
    }
}

fn scratch_run_id(id: &str) -> ApiResult<i64> {
    id.parse()
        .map_err(|_| ApiError::bad_request("bad_id", "Invalid scratch run ID"))
}

async fn project_write_nix_forge(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    method: &Method,
    resource: &[&str],
    body: &[u8],
) -> ApiResult<Response> {
    match (method, resource) {
        (&Method::POST, ["secrets"]) => {
            let input: UpsertProjectSecret = from_json(body)?;
            let summary = secrets::upsert(state, caller, path, input).await?;
            Ok((StatusCode::CREATED, Json(summary)).into_response())
        }
        (&Method::DELETE, ["secrets", name]) => {
            if !secrets::delete(state, caller, path, name).await? {
                return Err(ApiError::not_found(
                    "secret_not_found",
                    format!("no secret named {name:?}"),
                ));
            }
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        (&Method::POST, ["fetch-hosts"]) => {
            let input: UpsertProjectFetchHost = from_json(body)?;
            let summary =
                fetch_hosts::upsert_fetch_host_inner(state, caller, path.as_str(), input).await?;
            Ok((StatusCode::CREATED, Json(summary)).into_response())
        }
        (&Method::DELETE, ["fetch-hosts", host]) => {
            if !fetch_hosts::delete_fetch_host_inner(state, caller, path.as_str(), host).await? {
                return Err(ApiError::not_found(
                    "fetch_host_not_found",
                    format!("no extra fetch host {host:?}"),
                ));
            }
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        (&Method::POST, ["input-grants"]) => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct GrantBody {
                consumer: String,
            }
            let input: GrantBody = from_json(body)?;
            let summary =
                fetch_hosts::add_input_grant_inner(state, caller, path.as_str(), &input.consumer)
                    .await?;
            Ok((StatusCode::CREATED, Json(summary)).into_response())
        }
        (&Method::DELETE, ["input-grants", consumer @ ..]) if matches!(consumer.len(), 1 | 2) => {
            let consumer = consumer.join("/");
            if !fetch_hosts::revoke_input_grant_inner(state, caller, path.as_str(), &consumer)
                .await?
            {
                return Err(ApiError::not_found(
                    "input_grant_not_found",
                    format!("no input grant for {consumer:?}"),
                ));
            }
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        (&Method::POST, ["scratch-runs"]) => {
            let input: crate::server::ci_scratch::CreateScratchRunRequest = from_json(body)?;
            let view =
                crate::server::ci_scratch::create_scratch_run(state, caller, path, input).await?;
            Ok((StatusCode::CREATED, Json(view)).into_response())
        }
        (&Method::DELETE, ["scratch-runs", id]) => {
            let scratch_id = scratch_run_id(id)?;
            crate::server::ci_scratch::delete_run(state, caller, path, scratch_id).await?;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        (&Method::POST, ["scratch-runs", id, "rerun"]) => {
            let scratch_id = scratch_run_id(id)?;
            let input: crate::server::ci_scratch::RerunScratchRequest = from_json(body)?;
            let view =
                crate::server::ci_scratch::rerun_inner(state, caller, path, scratch_id, input)
                    .await?;
            Ok((StatusCode::CREATED, Json(view)).into_response())
        }
        _ => Err(unknown_resource(
            method,
            &resource.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
        )),
    }
}
