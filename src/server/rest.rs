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
//! | `sites` | [`ProjectSites`](crate::server::sites::ProjectSites): the production site and its deployments, newest first, and the previews of draft and open proposals. `app` is there if an app is online: `state` (`running`, `starting`, `asleep`, `failed`), `reason`, `since`, and whether the caller may read its `log` |
//! | `sites/data` | [`AppDataSummary`](crate::server::app_change::AppDataSummary): the size of the data of production's app, and its backups, for maintainers |
//! | `sites/backups/{id}/files` | the files in a backup as `.tar.zst`, for maintainers. It can take minutes until the first byte (`404 backup_not_found`, `409 no_place`, `409 ci_busy`) |
//! | `sites/log?proposal=N\|deployment=N` | the newest output of an app as text, of production without a parameter, for those with a role who may see the output of its checks (`app_not_found`, 404; `no_apps`, 409) |
//! | `badges/{checks,closure,reproducible,cves}.svg` | a small image for a README ([`badges`](crate::server::badges)); `closure.svg?package=NAME` takes the `default` package without it |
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
//! their files of a public project; anything else answers them `401 unauthorized`. Only a badge says
//! "unknown" instead, to users too, whether the project is unreadable, missing, or without one. Every other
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
//! Site writes ([`sites`](crate::server::sites)) need a maintainer (`403 forbidden`) and a project with a
//! site (`404 site_not_found`), and answer with its [`ProjectSites`](crate::server::sites::ProjectSites):
//!
//! | Write | Body | Effect |
//! | --- | --- | --- |
//! | `POST sites/rollback` | `{ "deployment": 12 }` | puts an older deployment online (`404 deployment_not_found`, `409 private_inputs` if everyone may open the site and not all its inputs, `409 no_apps` if it is an app and this server runs none, `409 missing_secrets` if it can't get its secrets, or if it names a host that is allowed neither for production nor for previews, or for production while apps have no network) |
//! | | with `"data": "before"` | the same for an app that stores data, which gets that from before a newer version took over (`404 backup_not_found`). Without it, the data stays. `dataBefore` of the deployment says when that was. It is tried on a copy first, which can take two minutes (`409 app_does_not_start` with the reason, `409 ci_busy`, `409 no_app_data`), or with `"untried": true` not |
//! | `POST sites/restore` | `{ "backup": "abak_…", "untried": false }` | gives the app of production the data of a backup, in the same way. What it has now becomes a backup. Answers with an [`AppDataSummary`](crate::server::app_change::AppDataSummary) (`404 backup_not_found`, `409 unreadable_backup`, `409 no_backup`, `409 stale_state`) |
//! | `POST sites/backup` | — | makes a backup of the data of the app now (`409 no_backup`) |
//! | `POST sites/delete-data` | `{ "project": "owner/name" }` | deletes the data after a last backup. The app starts empty then, and all backups go after 7 days, unless one is restored (`400 wrong_project`, `404 data_not_found`) |
//! | `POST sites/resize-data` | `{ "sizeMib": 4096 }` | lets the data take more, for server admins (`400 bad_size`, `409 no_app_data`). An app that runs starts again |
//! | `POST sites/deploy` | — | starts the checks of trunk, which build its site and put it online (`409 ci_busy` while they run, `400 no_trusted_runner` if no runner may build it) |
//! | `POST sites/restart` | `{}` or `{ "proposal": 7 }` | stops the app of production or of a preview and ends its pause; its next visitor starts it (`404 app_not_found`, `409 no_apps`). With `"force": true`, it ends an app that has been storing its data for longer than 10 minutes, and what isn't stored yet is lost (`409 not_stuck`) |
//! | `POST sites/allow-data` | `{ "proposal": 7, "commit": "…", "names": ["KEY"], "hosts": [], "private_inputs": [] }` | lets the preview of that commit use these secrets of previews and reach these hosts, each `{ "host": "db.example.com:5432", "allow_private": false }`. The lists are those of its `data` in `GET proposals/7`, or the answer is `409 stale_state` (`403 private_inputs` if the caller can't read all of them, `409 untrusted_build` if a runner built it that may have no secrets) |
//! | `POST sites/withdraw-data` | `{ "proposal": 7, "commit": "…" }` | takes that back, and stops the app |
//!
//! The secrets and hosts of a project's apps ([`app_access`](crate::server::app_access),
//! [`app_hosts`](crate::server::app_hosts)) need a maintainer (`403 forbidden`). An `environment` is `production`
//! or `preview`:
//!
//! | Method and path | Body | Effect |
//! | --- | --- | --- |
//! | `GET app-secrets` | — | the secrets by name, each an [`AppSecretSummary`](crate::server::app_access::AppSecretSummary) without its value |
//! | `POST app-secrets` | [`UpsertAppSecret`](crate::server::app_access::UpsertAppSecret) | saves a secret, or replaces it (`201`; `409 no_apps`) |
//! | `DELETE app-secrets/{environment}/{name}` | — | deletes a secret (`204`; `404 secret_not_found`) |
//! | `GET app-hosts` | — | the hosts that the apps may reach, by name, each an [`AppHostSummary`](crate::server::app_hosts::AppHostSummary) |
//! | `POST app-hosts` | [`AllowAppHost`](crate::server::app_hosts::AllowAppHost) | allows a host such as `api.example.com` or `db.example.com:5432` (`201`; `403 forbidden` for what takes a server admin: `allowPrivate`, and ports other than those of the web and of databases; `400 private_host` for a private address without `allowPrivate`; `409 no_apps`) |
//! | `DELETE app-hosts/{environment}/{host}` | — | removes a host (`204`; `404 host_not_found`) |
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
use treat::axum::extract::ws::WebSocketUpgrade;
use treat::axum::http::HeaderMap;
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
use crate::server::app_access::{self, UpsertAppSecret};
use crate::server::app_change::{self, Restore};
use crate::server::app_hosts::{self, AllowAppHost};
use crate::server::badges;
use crate::server::ci_bisect;
use crate::server::ci_cve;
use crate::server::ci_debug::{self, DebugCaller};
use crate::server::ci_effects;
use crate::server::ci_evaluations;
use crate::server::ci_repro;
use crate::server::ci_runner_files::file_body;
use crate::server::ci_schedules;
use crate::server::ci_scratch::{self, CreateScratchRunRequest, RerunScratchRequest};
use crate::server::collaborators;
use crate::server::compare;
use crate::server::entities::user;
use crate::server::enums::{ProposalLinkKind, ProposalState};
use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::fetch_hosts::{self, UpsertProjectFetchHost};
use crate::server::nix_cache;
use crate::server::nix_eval;
use crate::server::nix_origins;
use crate::server::projects;
use crate::server::proposals::dto::{PreviewHost, ProposalRepo};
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
use crate::server::site_previews::{self, ShownData};
use crate::server::sites::{self, RollBack, Which};
use crate::server::ssh_ca;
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

/// The JSON of a read, or of what a write made.
pub fn answer<T: Serialize>(result: Result<T, impl Into<ApiError>>) -> ApiResult<Response> {
    Ok(Json(result.map_err(Into::into)?).into_response())
}

pub fn created<T: Serialize>(result: ApiResult<T>) -> ApiResult<Response> {
    Ok((StatusCode::CREATED, answer(result)?).into_response())
}

/// The answer to a `DELETE`: `404` with `code` and `message` unless it `found` what to delete.
pub fn deleted(found: bool, code: &'static str, message: String) -> ApiResult<Response> {
    if !found {
        return Err(ApiError::not_found(code, message));
    }
    Ok(StatusCode::NO_CONTENT.into_response())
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

/// The project path, the job ID, and the rest of a path below `ci/jobs/{job_id}`: the only one that
/// takes a job's debug token (`shld_`).
fn debug_job(segments: &[String]) -> Option<(String, &str, Vec<&str>)> {
    let (path, resource) = split_resource(segments);
    match resource {
        [ci, jobs, job, tail @ ..] if ci == "ci" && jobs == "jobs" => {
            let tail = tail.iter().map(String::as_str).collect();
            Some((path.join("/"), job, tail))
        }
        _ => None,
    }
}

/// The refusal of a debug token outside [`debug_job`].
fn debug_token_scope() -> Response {
    error_response(ApiError::new(
        StatusCode::UNAUTHORIZED,
        "debug_token_scope",
        "Job-scoped debug tokens are only accepted on their assigned CI job debug endpoints",
    ))
}

/// [`project_get`] for a caller who may have a debug token, also to open a terminal with `ws`.
pub async fn project_get_with_debug(
    state: &AppState,
    caller: Option<&DebugCaller>,
    segments: &[String],
    query: &QueryPairs,
    headers: &HeaderMap,
    ws: Option<WebSocketUpgrade>,
) -> Response {
    let Some((path, job, tail)) = debug_job(segments) else {
        let user = match caller {
            Some(DebugCaller::DebugToken(_)) => return debug_token_scope(),
            Some(DebugCaller::User(user, _)) => Some(user),
            None => None,
        };
        // Not in `project_get`, which tells an unreadable project from one without a badge.
        if let [owner, name, badges, file] = segments
            && badges == "badges"
        {
            let path = format!("{owner}/{name}");
            let user = user.map(|user| &user.id);
            let badge = Box::pin(badges::get(state, user, &path, file, query, headers));
            return badge.await.unwrap_or_else(error_response);
        }
        return project_get(state, user, segments, query).await;
    };
    let answer = async {
        // Browsers can't send an `Authorization` header with a WebSocket.
        let caller = match (caller, param(query, "token")) {
            (Some(caller), _) => caller.clone(),
            (None, Some(token)) if ws.is_some() => {
                DebugCaller::DebugToken(ci_debug::verify_debug_token(state, token).await?)
            }
            _ => return Err(access::sign_in_required()),
        };
        let path = reads::project_path(&path)?;
        Box::pin(ci_debug::handle_rest(
            state,
            &caller,
            &path,
            &Method::GET,
            job,
            &tail,
            query,
            headers,
            ws,
            &[],
        ))
        .await
    };
    answer.await.unwrap_or_else(error_response)
}

/// [`project_write`] for a caller who may have a debug token.
pub async fn project_write_with_debug(
    state: &AppState,
    caller: &DebugCaller,
    method: Method,
    segments: &[String],
    query: &QueryPairs,
    headers: &HeaderMap,
    body: Body,
) -> Response {
    let Some((path, job, tail)) = debug_job(segments) else {
        return match caller {
            DebugCaller::User(user, _) => {
                project_write(state, user, method, segments, query, body).await
            }
            DebugCaller::DebugToken(_) => debug_token_scope(),
        };
    };
    let answer = async {
        let body = api::read_body(body, MAX_DEBUG_JSON_BODY).await?;
        let path = reads::project_path(&path)?;
        Box::pin(ci_debug::handle_rest(
            state, caller, &path, &method, job, &tail, query, headers, None, &body,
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
            answer(boxed(|| service::list(state, caller, &path, filter)).await)
        }
        ["proposals", n] => {
            let number = proposal_number(n)?;
            let caller = user()?;
            answer(boxed(|| service::detail(state, caller, &path, number)).await)
        }
        ["proposals", n, "links"] => {
            let number = proposal_number(n)?;
            answer(links::list(state, user()?, &path, number).await)
        }
        ["proposals", n, "pins"] => {
            let number = proposal_number(n)?;
            answer(boxed(|| pins::list_pins(state, caller, &path, number)).await)
        }
        ["proposals", n, "threads"] => {
            let revision = number(query, "revision")?.map(|version| version as i64);
            let number = proposal_number(n)?;
            answer(threads::list(state, user()?, &path, number, revision).await)
        }
        ["proposals", n, "reviews"] => {
            let number = proposal_number(n)?;
            answer(reviews::list(state, &path, number).await)
        }
        ["proposals", n, "progress"] => {
            let number = proposal_number(n)?;
            answer(reviews::progress(state, user()?, &path, number).await)
        }
        ["proposals", n, "timeline"] => {
            let number = proposal_number(n)?;
            answer(reviews::timeline(state, user()?, &path, number, param(query, "until")).await)
        }
        ["proposals", n, "evolution"] => {
            let (caller, number) = (user()?, proposal_number(n)?);
            answer(boxed(|| evolution::evolution(state, caller, &path, number)).await)
        }
        ["proposals", n, "interdiff"] => {
            let number = proposal_number(n)?;
            let version = |name| -> ApiResult<Option<i32>> {
                Ok(self::number(query, name)?.map(|v| i32::try_from(v).unwrap_or(i32::MAX)))
            };
            let hide = flag(query, "hide_rebase_only")?;
            let (from, to) = (version("from")?, version("to")?);
            answer(boxed(|| evolution::interdiff(state, &path, number, from, to, hide)).await)
        }
        ["collaborators"] => {
            let guard = api::query_guard(query)?;
            let list = Box::pin(collaborators::list(state, user()?, path.as_str(), guard));
            answer(list.await)
        }
        ["secrets"] => answer(secrets::list(state, user()?, path.as_str()).await),
        ["secrets", "audit"] => {
            let limit = number(query, "limit")?.map_or(50, |n| n as u64);
            answer(secrets::list_audit(state, user()?, path.as_str(), limit).await)
        }
        ["app-secrets"] => answer(app_access::list(state, user()?, path.as_str()).await),
        ["app-hosts"] => answer(app_hosts::list(state, user()?, path.as_str()).await),
        ["fetch-hosts"] => {
            answer(fetch_hosts::list_fetch_hosts_inner(state, user()?, path.as_str()).await)
        }
        ["input-grants"] => {
            answer(fetch_hosts::list_input_grants_inner(state, user()?, path.as_str()).await)
        }
        ["trunk", "cves"] => {
            answer(boxed(|| ci_cve::trunk_cves(state, caller.map(|user| &user.id), &path)).await)
        }
        ["ssh-ca"]
        | ["effects"]
        | ["ci-schedules"]
        | ["scratch-runs"]
        | ["scratch-runs", _]
        | ["reproducibility"]
        | ["reproducibility", _, "nars", _, _]
        | ["scip", _]
        | ["sites"]
        | ["sites", "log"]
        | ["sites", "data"]
        | ["sites", "backups", _, "files"]
        | ["ci", "bisect"]
        | ["ci", "bisect", _] => {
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
            answer(boxed(|| releases::list(state, caller, &path, list)).await)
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
        ["releases", tag] => answer(boxed(|| releases::detail(state, caller, &path, tag)).await),
        ["releases", tag, file] => boxed(|| releases::download(state, &path, tag, file)).await,
        ["refs"] => answer(reads::refs(state, &path).await),
        ["log"] => {
            let revset = param(query, "revset");
            let offset = number(query, "offset")?.unwrap_or(0);
            let limit = number(query, "limit")?;
            answer(reads::log(state, &path, revset, offset, limit).await)
        }
        ["revisions", rev @ ..] if !rev.is_empty() => {
            answer(reads::resolve(state, &path, &rev.join("/")).await)
        }
        ["commits", id] => answer(reads::commit(state, &path, id).await),
        ["diff", rev @ ..] if !rev.is_empty() => {
            let diff = boxed(async || reads::diff(state, &path, &rev.join("/")).await).await?;
            answer(comparison(diff))
        }
        ["conflicts", rev] => answer(reads::conflicts(state, &path, rev).await),
        ["conflicts", rev, file @ ..] => {
            answer(boxed(async || reads::conflict(state, &path, rev, &file.join("/")).await).await)
        }
        ["compare", from, to] => {
            let diff = boxed(|| reads::compare(state, &path, from, to)).await?;
            answer(comparison(diff))
        }
        ["compare", from, to, "changes"] => {
            answer(boxed(|| compare::changes(state, &path, from, to)).await)
        }
        ["compare", from, to, "closures"] => {
            answer(ci_evaluations::compare_closures(state, &user()?.id, &path, from, to).await)
        }
        ["flake", rev] => match reads::flake(state, &path, Some(*rev)).await? {
            Some(view) => answer(Ok::<_, ApiError>(view)),
            None => Err(ApiError::not_found(
                "no_flake",
                format!("{rev} has neither flake.nix nor flake.lock"),
            )),
        },
        ["files", rev, file @ ..] => {
            answer(reads::browse(state, &path, Some(rev), &file.join("/")).await)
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

/// A `POST`, `PATCH`, `PUT`, or `DELETE` of `/api/v1/projects/{segments…}` by `caller`.
pub async fn project_write(
    state: &AppState,
    caller: &user::Model,
    method: Method,
    segments: &[String],
    query: &QueryPairs,
    body: Body,
) -> Response {
    let written = write(state, caller, method, segments, query, body).await;
    written.unwrap_or_else(error_response)
}

/// A write by `caller` to the project resource that `segments` name. It checks the project path,
/// reads the body, and finds the project before it dispatches on the resource, which decodes the
/// body.
async fn write(
    state: &AppState,
    caller: &user::Model,
    method: Method,
    segments: &[String],
    query: &QueryPairs,
    body: Body,
) -> ApiResult<Response> {
    let (path, resource) = split_resource(segments);
    let path = reads::project_path(&path.join("/"))?;
    let body = api::read_body(body, MAX_JSON_BODY).await?;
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
    // No `PUT` has query parameters.
    let none = QueryPairs::new();
    let query = if method == Method::PUT { &none } else { query };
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
            created(boxed(|| releases::create(state, caller, path, body)).await)
        }
        (&Method::PATCH, ["releases", tag]) => {
            let patch: ReleasePatch = from_json(body)?;
            answer(boxed(|| releases::update(state, caller, path, tag, patch)).await)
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
            ["secrets", ..]
            | ["app-secrets", ..]
            | ["app-hosts", ..]
            | ["fetch-hosts", ..]
            | ["input-grants", ..]
            | ["scratch-runs", ..],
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
            created(boxed(|| service::create(state, caller, path, input)).await)
        }
        (&Method::PATCH, ["proposals", n]) => {
            let patch: ProposalPatch = from_json(body)?;
            let number = proposal_number(n)?;
            answer(boxed(|| service::update(state, caller, path, number, patch)).await)
        }
        (&Method::PUT, ["proposals", n, "cuts", change]) => {
            let body: CutBody = from_json(body)?;
            let number = proposal_number(n)?;
            let replaces = body.replaces.as_deref();
            answer(service::set_cut(state, caller, path, number, change, replaces).await)
        }
        (&Method::DELETE, ["proposals", n, "cuts", change]) => {
            let number = proposal_number(n)?;
            answer(service::remove_cut(state, caller, path, number, change).await)
        }
        (&Method::POST, ["proposals", n, "links"]) => {
            let input: AddProposalLink = from_json(body)?;
            let number = proposal_number(n)?;
            created(links::add(state, caller, path, number, input).await)
        }
        (&Method::POST, ["proposals", n, "pins", "update"]) => {
            let input: UpdateProposalPinBody = from_json(body)?;
            let number = proposal_number(n)?;
            answer(Box::pin(pins::update_pin(state, caller, path, number, &input.input)).await)
        }
        (&Method::DELETE, ["proposals", n, "links", "hidden", kind]) => {
            let number = proposal_number(n)?;
            let kind = kind.parse::<ProposalLinkKind>().map_err(|_| {
                ApiError::bad_request("bad_link_kind", format!("{kind:?} is no kind of link"))
            })?;
            answer(links::remove_hidden(state, caller, path, number, kind).await)
        }
        (&Method::DELETE, ["proposals", n, "links", owner, name, linked]) => {
            let number = proposal_number(n)?;
            let to = Reference {
                path: reads::project_path(&format!("{owner}/{name}"))?,
                number: proposal_number(linked)?,
            };
            answer(links::remove(state, caller, path, number, &to).await)
        }
        (&Method::POST, ["proposals", n, "merge"]) => {
            let request: MergeRequest = from_json(body)?;
            let number = proposal_number(n)?;
            answer(match flag(query, "dry_run")? {
                true => boxed(|| merge::preview(state, caller, path, number, request)).await,
                false => boxed(|| merge::merge(state, caller, path, number, request)).await,
            })
        }
        (&Method::POST, ["proposals", n, "merge-set"]) => {
            let number = proposal_number(n)?;
            if flag(query, "dry_run")? {
                return answer(boxed(|| links::plan(state, caller, path, number)).await);
            }
            let request: MergeSetRequest = from_json(body)?;
            answer(boxed(|| links::merge_set(state, caller, path, number, request.proposals)).await)
        }
        (&Method::POST, ["proposals", n, "threads"]) => {
            let input: threads::NewThread = from_json(body)?;
            let number = proposal_number(n)?;
            created(threads::create(state, caller, path, number, input).await)
        }
        (&Method::POST, ["proposals", n, "threads", thread, "comments"]) => {
            let input: threads::NewComment = from_json(body)?;
            let number = proposal_number(n)?;
            created(threads::reply(state, caller, path, number, thread, input).await)
        }
        (&Method::PATCH, ["proposals", n, "threads", thread, "comments", comment]) => {
            let input: threads::CommentEdit = from_json(body)?;
            let number = proposal_number(n)?;
            answer(threads::edit_comment(state, caller, path, number, thread, comment, input).await)
        }
        (&Method::DELETE, ["proposals", n, "threads", thread, "comments", comment]) => {
            let number = proposal_number(n)?;
            answer(threads::delete_comment(state, caller, path, number, thread, comment).await)
        }
        (&Method::PUT | &Method::DELETE, ["proposals", n, "threads", thread, "resolved"]) => {
            let number = proposal_number(n)?;
            let resolved = method == Method::PUT;
            answer(threads::set_resolved(state, caller, path, number, thread, resolved).await)
        }
        (&Method::POST, ["proposals", n, "reviews"]) => {
            let input: SubmitReview = from_json(body)?;
            let number = proposal_number(n)?;
            created(reviews::submit(state, caller, path, number, input).await)
        }
        (&Method::PUT | &Method::DELETE, ["proposals", n, "files", "viewed", file @ ..])
            if !file.is_empty() =>
        {
            let number = proposal_number(n)?;
            let mark = method == Method::PUT;
            let file = file.join("/");
            answer(reviews::set_file_viewed(state, caller, path, number, &file, mark).await)
        }
        (&Method::PUT | &Method::DELETE, ["proposals", n, "changes", change, "reviewed"]) => {
            let number = proposal_number(n)?;
            let mark = method == Method::PUT;
            answer(reviews::set_change_reviewed(state, caller, path, number, change, mark).await)
        }
        (&Method::POST, ["ci", "bisect"]) => {
            let body: ci_bisect::StartBisectBody = from_json(body)?;
            created(
                Box::pin(ci_bisect::start_bisect_inner(
                    state,
                    caller,
                    path,
                    body.into(),
                ))
                .await,
            )
        }
        (&Method::DELETE, ["ci", "bisect", id]) => {
            let run_id = bisect_run_id(id)?;
            let project_row = access::readable(&state.db, &caller.id, path.as_str()).await?;
            answer(
                Box::pin(ci_bisect::cancel_bisect_run_inner(
                    state,
                    caller,
                    &project_row,
                    run_id,
                ))
                .await,
            )
        }
        (&Method::POST, ["sites", "rollback"]) => {
            let to: RollBack = from_json(body)?;
            answer(boxed(|| sites::roll_back(state, caller, path.as_str(), to)).await)
        }
        (&Method::POST, ["sites", "backup"]) => {
            answer(boxed(|| app_change::back_up(state, caller, path.as_str())).await)
        }
        (&Method::POST, ["sites", "delete-data"]) => {
            let what: app_change::Delete = from_json(body)?;
            answer(boxed(|| app_change::delete(state, caller, path.as_str(), &what)).await)
        }
        (&Method::POST, ["sites", "resize-data"]) => {
            let to: app_change::Resize = from_json(body)?;
            answer(app_change::resize(state, caller, path.as_str(), &to).await)
        }
        (&Method::POST, ["sites", "restore"]) => {
            let what: Restore = from_json(body)?;
            answer(boxed(|| app_change::restore(state, caller, path.as_str(), &what)).await)
        }
        (&Method::POST, ["sites", "deploy"]) => {
            answer(boxed(|| sites::deploy_trunk(state, caller, path.as_str())).await)
        }
        (&Method::POST, ["sites", "restart"]) => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Restart {
                proposal: Option<i64>,
                #[serde(default)]
                force: bool,
            }
            let app: Restart = from_json(body)?;
            let which = Which::of(app.proposal);
            match app.force {
                true => answer(sites::end_app(state, caller, path.as_str(), which).await),
                false => answer(sites::restart(state, caller, path.as_str(), which).await),
            }
        }
        (&Method::POST, ["sites", "allow-data"]) => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Allow {
                proposal: i64,
                commit: String,
                names: Vec<String>,
                hosts: Vec<PreviewHost>,
                private_inputs: Vec<String>,
            }
            let to: Allow = from_json(body)?;
            let shown = ShownData {
                names: to.names,
                hosts: to.hosts,
                private_inputs: to.private_inputs,
            };
            let (path, proposal) = (path.as_str(), to.proposal);
            site_previews::allow_data(state, caller, path, proposal, &to.commit, &shown).await?;
            let project = access::readable(&state.db, &caller.id, path).await?;
            answer(sites::sites_of(state, caller, &project).await)
        }
        (&Method::POST, ["sites", "withdraw-data"]) => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Withdraw {
                proposal: i64,
                commit: String,
            }
            let of: Withdraw = from_json(body)?;
            let (path, proposal) = (path.as_str(), of.proposal);
            site_previews::withdraw_data(state, caller, path, proposal, &of.commit).await?;
            let project = access::readable(&state.db, &caller.id, path).await?;
            answer(sites::sites_of(state, caller, &project).await)
        }
        (&Method::POST, ["flake", question @ ("eval" | "origins")]) => {
            let req: nix_eval::EvalAttrRestBody = from_json(body)?;
            let project_row = access::readable(&state.db, &caller.id, path.as_str()).await?;
            let (project, rev) = ((&project_row.id, path), req.rev.as_deref());
            let (viewer, attr_path) = (&caller.id, req.attr_path.as_str());
            if *question == "eval" {
                let value = boxed(|| {
                    nix_eval::inspect_flake_attr_inner(state, viewer, project, rev, attr_path)
                });
                answer(value.await)
            } else {
                let origins =
                    boxed(|| nix_origins::option_origins(state, viewer, project, rev, attr_path));
                answer(origins.await)
            }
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
        ["ssh-ca"] => answer(ssh_ca::view_ca(state, caller, &proj.path).await),
        ["effects"] => {
            let bm = param(query, "bookmark");
            let commit = param(query, "commit");
            let limit = number(query, "limit")?.map_or(30, |n| n as u64);
            let maintainer = projects::can_maintain(&state.db, &proj.id, caller).await?;
            answer(
                ci_effects::list_effects_for_project(
                    &state.db, &proj.id, maintainer, bm, commit, limit,
                )
                .await,
            )
        }
        ["ci-schedules"] => answer(ci_schedules::list_for_project(&state.db, &proj.id).await),
        ["scratch-runs"] => {
            let limit = number(query, "limit")?.map_or(20, |n| n as u64);
            answer(ci_scratch::list_scratch_runs_inner(state, &caller.id, &proj, limit).await)
        }
        ["scratch-runs", id] => {
            let scratch_id = scratch_run_id(id)?;
            answer(ci_scratch::get_scratch_run_inner(state, &caller.id, &proj, scratch_id).await)
        }
        ["reproducibility"] => answer(
            ci_repro::get_reproducibility_inner(state, &caller.id, &proj.id, &proj.path).await,
        ),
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
        ["ci", "bisect"] => {
            answer(ci_bisect::list_bisect_runs_inner(state, caller, &proj, 20).await)
        }
        ["ci", "bisect", id] => {
            let run_id = bisect_run_id(id)?;
            answer(ci_bisect::get_bisect_run_inner(state, caller, &proj, run_id).await)
        }
        ["sites"] => answer(sites::sites_of(state, caller, &proj).await),
        ["sites", "data"] => answer(app_change::data_of(state, caller, path.as_str()).await),
        ["sites", "backups", id, "files"] => {
            let files = boxed(|| app_change::files(state, caller, path.as_str(), id)).await?;
            let (name, file, sending) = files;
            let length = file.metadata()?.len();
            let pieces = file_body(tokio::fs::File::from_std(file)).into_data_stream();
            let pieces = futures::StreamExt::inspect(pieces, move |_| {
                let _until_all_is_sent = &sending;
            });
            let mut response = Body::from_stream(pieces).into_response();
            let headers = response.headers_mut();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/zstd"),
            );
            headers.insert(header::CONTENT_LENGTH, length.into());
            headers.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            );
            headers.insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            if let Some(value) = attachment(&name) {
                headers.insert(header::CONTENT_DISPOSITION, value);
            }
            Ok(response)
        }
        ["sites", "log"] => {
            let id = |name| number(query, name).map(|id| id.map(|id| id as i64));
            let which = match (id("proposal")?, id("deployment")?) {
                (Some(_), Some(_)) => {
                    let text = "Give a proposal or a deployment, not both";
                    return Err(ApiError::bad_request("bad_parameter", text));
                }
                (proposal, None) => Which::of(proposal),
                (None, Some(deployment)) => Which::Deployment(deployment),
            };
            let log = sites::app_log_of(state, caller, &proj, which).await?;
            let mut response = plain(log);
            let private = HeaderValue::from_static("private, no-store");
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, private);
            Ok(response)
        }
        ["scip", "status"] => answer(scip_index::project_status(state, &caller.id, &proj).await),
        [
            "scip",
            lookup @ ("occurrences" | "definition" | "references"),
        ] => {
            let required = |name: &str| {
                param(query, name).ok_or_else(|| {
                    ApiError::bad_request("missing_parameter", format!("{name} is required"))
                })
            };
            let commit = required("commit")?;
            if *lookup == "occurrences" {
                let file = required("path")?;
                let found =
                    scip_index::read_file_occurrences(state, &caller.id, &proj, commit, file);
                return answer(found.await);
            }
            // The file that a `local` symbol is in.
            let file = param(query, "path");
            let symbol = required("symbol")?;
            if *lookup == "definition" {
                let found =
                    scip_index::resolve_symbol(state, &caller.id, &proj, commit, symbol, file);
                answer(found.await)
            } else {
                let found =
                    scip_index::resolve_references(state, &caller.id, &proj, commit, symbol, file);
                answer(found.await)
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

fn bisect_run_id(id: &str) -> ApiResult<i64> {
    id.parse()
        .map_err(|_| ApiError::bad_request("bad_bisect_id", "bisect id must be an integer"))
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
            created(secrets::upsert(state, caller, path.as_str(), input).await)
        }
        (&Method::DELETE, ["secrets", name]) => {
            let found = secrets::delete(state, caller, path.as_str(), name).await?;
            let missing = format!("no secret named {name:?}");
            deleted(found, "secret_not_found", missing)
        }
        (&Method::POST, ["app-secrets"]) => {
            let input: UpsertAppSecret = from_json(body)?;
            created(app_access::upsert(state, caller, path.as_str(), input).await)
        }
        (&Method::DELETE, ["app-secrets", environment, name]) => {
            let missing = format!("no secret {name:?} of apps in {environment:?}");
            let found = match environment.parse() {
                Ok(environment) => {
                    app_access::delete(state, caller, path.as_str(), environment, name).await?
                }
                Err(_) => false,
            };
            deleted(found, "secret_not_found", missing)
        }
        (&Method::POST, ["app-hosts"]) => {
            let input: AllowAppHost = from_json(body)?;
            created(app_hosts::allow(state, caller, path.as_str(), input).await)
        }
        (&Method::DELETE, ["app-hosts", environment, host]) => {
            let missing = format!("no host {host:?} of apps in {environment:?}");
            let found = match environment.parse() {
                Ok(environment) => {
                    app_hosts::remove(state, caller, path.as_str(), environment, host).await?
                }
                Err(_) => false,
            };
            deleted(found, "host_not_found", missing)
        }
        (&Method::POST, ["fetch-hosts"]) => {
            let input: UpsertProjectFetchHost = from_json(body)?;
            created(fetch_hosts::upsert_fetch_host_inner(state, caller, path.as_str(), input).await)
        }
        (&Method::DELETE, ["fetch-hosts", host]) => {
            let path = path.as_str();
            let found = fetch_hosts::delete_fetch_host_inner(state, caller, path, host).await?;
            let missing = format!("no extra fetch host {host:?}");
            deleted(found, "fetch_host_not_found", missing)
        }
        (&Method::POST, ["input-grants"]) => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct GrantBody {
                consumer: String,
            }
            let input: GrantBody = from_json(body)?;
            created(
                fetch_hosts::add_input_grant_inner(state, caller, path.as_str(), &input.consumer)
                    .await,
            )
        }
        (&Method::DELETE, ["input-grants", consumer @ ..]) if matches!(consumer.len(), 1 | 2) => {
            let consumer = consumer.join("/");
            let path = path.as_str();
            let found =
                fetch_hosts::revoke_input_grant_inner(state, caller, path, &consumer).await?;
            let missing = format!("no input grant for {consumer:?}");
            deleted(found, "input_grant_not_found", missing)
        }
        (&Method::POST, ["scratch-runs"]) => {
            let input: CreateScratchRunRequest = from_json(body)?;
            created(ci_scratch::create_scratch_run(state, caller, path, input).await)
        }
        (&Method::DELETE, ["scratch-runs", id]) => {
            let scratch_id = scratch_run_id(id)?;
            ci_scratch::delete_run(state, caller, path, scratch_id).await?;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        (&Method::POST, ["scratch-runs", id, "rerun"]) => {
            let scratch_id = scratch_run_id(id)?;
            let input: RerunScratchRequest = from_json(body)?;
            created(ci_scratch::rerun_inner(state, caller, path, scratch_id, input).await)
        }
        _ => Err(unknown_resource(
            method,
            &resource.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
        )),
    }
}
