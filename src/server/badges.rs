//! Badges: small SVG images for a README that say how trunk stands ([`Kind`]).
//!
//! Everyone who reads the project may know the status of its checks. The other badges count what CI evaluated
//! and built, so they are for those who may see its output ([`may_see_ci_output`]). That is stricter than the
//! Flake page for rebuilds: it shows the result of each to every reader, but not how many outputs there are. A README elsewhere loads its images without a session, so only badges of public
//! projects say something there. Everyone else gets "unknown", which is also the badge of a project that is
//! missing or has nothing to show, so it doesn't confirm that a project exists.

use std::collections::{HashMap, HashSet};

use jj_lib::object_id::ObjectId as _;
use sea_orm::{DbErr, FromQueryResult};
use serde::{Deserialize, Serialize};
use treat::axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use treat::axum::response::{IntoResponse as _, Response};

use crate::AppState;
use crate::server::access;
use crate::server::api::{self, QueryPairs};
use crate::server::built_closures::{closures, derivations_of, stored_manifest_json};
use crate::server::cache::ReadKey;
use crate::server::ci::CheckStatus;
use crate::server::ci_automation::local_system;
use crate::server::ci_cve::{OutputCveReport, TrunkCveReport, evaluated_trunk, scan_trunk};
use crate::server::ci_manifest::{EvalStatus, FlakeOutput, Manifest, decode_stored_manifest};
use crate::server::ci_repro::{LastRebuild, last_rebuilds};
use crate::server::ci_runners::{abandoned, check_systems};
use crate::server::ci_shelter_pins::may_see_ci_output;
use crate::server::entities::project;
use crate::server::error::{ApiError, ApiResult};
use crate::server::nix_diff::ClosureSnapshot;
use crate::server::proposals::rows::project_id;
use crate::server::query::{exists, statement};
use crate::server::reads;
use crate::server::repo::snapshot::{ResolveError, Snapshot};
use crate::server::storage::{ProjectPath, now_millis};
use crate::server::typeid::{ProjectId, UserId};
use crate::server::visitors;

/// How long the server keeps what a badge says, in milliseconds.
const KEPT_MS: i64 = 60_000;

/// A browser keeps a badge for a minute, and then asks whether it changed. No shared cache keeps one: the
/// next to ask may be someone who sees more.
const CACHE_CONTROL: HeaderValue = HeaderValue::from_static("private, max-age=60");

/// The longest name of a package in a badge, in characters.
const MAX_PACKAGE_CHARS: usize = 64;

/// The package that [`Kind::Closure`] is about without a name.
const DEFAULT_PACKAGE: &str = "default";

enum Kind<'a> {
    /// Whether the checks of the tip of trunk passed on all systems.
    Checks,
    /// The size of the runtime closure of a package.
    Closure(Option<&'a str>),
    /// How many of the rebuilt outputs came out the same.
    Reproducible,
    /// How many CVEs are known in the packages.
    Cves,
}

impl<'a> Kind<'a> {
    fn of(file: &str, query: &'a QueryPairs) -> ApiResult<Self> {
        match file {
            "checks.svg" => Ok(Self::Checks),
            "closure.svg" => {
                let package = api::param(query, "package");
                let shown = |name: &str| {
                    (1..=MAX_PACKAGE_CHARS).contains(&name.len())
                        && name.bytes().all(|byte| byte.is_ascii_graphic())
                };
                if package.is_some_and(|name| !shown(name)) {
                    return Err(ApiError::bad_request(
                        "bad_parameter",
                        format!("package must have 1 to {MAX_PACKAGE_CHARS} ASCII characters"),
                    ));
                }
                Ok(Self::Closure(package))
            }
            "reproducible.svg" => Ok(Self::Reproducible),
            "cves.svg" => Ok(Self::Cves),
            _ => Err(ApiError::not_found("badge_not_found", "no such badge")),
        }
    }

    fn label(&self) -> String {
        match self {
            Self::Checks => "checks".to_owned(),
            Self::Closure(None) => "closure".to_owned(),
            Self::Closure(Some(package)) => format!("{package} closure"),
            Self::Reproducible => "reproducible".to_owned(),
            Self::Cves => "CVEs".to_owned(),
        }
    }

    /// What tells its value apart from those of the other badges of a project.
    fn key(&self) -> String {
        match self {
            Self::Closure(package) => format!("closure {}", package.unwrap_or(DEFAULT_PACKAGE)),
            other => other.label(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Tone {
    Neutral,
    Good,
    Warning,
    Bad,
}

impl Tone {
    /// A color that white text is readable on, and that stands out from a white and a black page.
    fn color(self) -> &'static str {
        match self {
            Self::Neutral => "#75697b",
            Self::Good => "#3d7a4c",
            Self::Warning => "#96631b",
            Self::Bad => "#af3c40",
        }
    }
}

/// What a badge says about a project.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Value {
    text: String,
    tone: Tone,
    /// The commit whose output it tells about, if only those may know who may see that.
    output_of: Option<String>,
}

impl Value {
    fn status(text: impl Into<String>, tone: Tone) -> Self {
        Self {
            text: text.into(),
            tone,
            output_of: None,
        }
    }
}

/// The badge `file` of the project at `path`, for `user`, or for a visitor.
pub async fn get(
    state: &AppState,
    user: Option<&UserId>,
    path: &str,
    file: &str,
    query: &QueryPairs,
    headers: &HeaderMap,
) -> ApiResult<Response> {
    let path = reads::project_path(path)?;
    let kind = Kind::of(file, query)?;
    let value = match access::find(&state.db, user, path.as_str()).await? {
        Some(project) => {
            let permit = visitors::admit_read(state, user, &path).await?;
            visitors::within(&permit, visible(state, user, &path, &project, &kind)).await?
        }
        None => None,
    };
    let unknown = || Value::status("unknown", Tone::Neutral);
    let svg = render(&kind.label(), &value.unwrap_or_else(unknown));
    Ok(respond(svg, headers))
}

/// What the badge says to `user`, who may read `project`.
async fn visible(
    state: &AppState,
    user: Option<&UserId>,
    path: &ProjectPath,
    project: &project::Model,
    kind: &Kind<'_>,
) -> ApiResult<Option<Value>> {
    let snapshot = match state.registry.snapshot(path).await {
        // Its row misses a move.
        Err(error) if error.status == StatusCode::NOT_FOUND => return Ok(None),
        snapshot => snapshot?,
    };
    // Another project moved here after the check.
    if project_id(snapshot.project()) != project.id {
        return Ok(None);
    }
    let key = ReadKey {
        project: snapshot.project().id,
        method: "badge",
        args: kind.key(),
    };
    // Jobs change the value without an operation of the project, so time stands in for that.
    let period = u64::try_from(now_millis() / KEPT_MS).map_err(ApiError::internal)?;
    let read = async {
        let value = value(state, &snapshot, &project.id, kind).await?;
        serde_json::to_value(value).map_err(ApiError::internal)
    };
    let reads = &state.registry.caches().reads;
    let value = reads.once(key, period, 0, read).await?;
    let value: Option<Value> = serde_json::from_value(value).map_err(ApiError::internal)?;
    if let Some(Value {
        output_of: Some(commit),
        ..
    }) = &value
        && !may_see_ci_output(state, user, project, commit).await?
    {
        return Ok(None);
    }
    Ok(value)
}

/// What the badge says to those who may know, or `None` if there is nothing to say. It is about the tip of
/// trunk alone, and says something good only if all that it stands for was checked there. Otherwise it says
/// what is missing.
async fn value(
    state: &AppState,
    snapshot: &Snapshot,
    project: &ProjectId,
    kind: &Kind<'_>,
) -> ApiResult<Option<Value>> {
    let any_job = "SELECT 1 FROM sandbox_jobs WHERE project_id = ? AND kind = 'trunk' LIMIT 1";
    if !exists(&state.db, any_job, [project.as_str().into()]).await? {
        return Ok(None);
    }
    let tip = match snapshot.resolve("trunk()").await {
        Ok(tip) => tip.hex(),
        Err(ResolveError::NotFound(_) | ResolveError::ConflictedRef { .. }) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let jobs = jobs(state, project, &tip).await?;
    let mut systems = check_systems(&state.db, project, state.ci.is_some()).await?;
    if let Kind::Checks = kind {
        return Ok(Some(checks(&jobs, &systems)));
    }
    systems.extend(jobs.into_iter().map(|job| job.target_system));

    let kinds = "'trunk', 'eval'";
    let manifest = stored_manifest_json(&state.db, project.as_str(), &tip, kinds).await?;
    let Some(manifest) = manifest else {
        return Ok(Some(Value::status("not evaluated", Tone::Neutral)));
    };
    let manifest = decode_stored_manifest(&manifest).map_err(ApiError::internal)?;
    let shown = match kind {
        Kind::Closure(package) => {
            let package = package.unwrap_or(DEFAULT_PACKAGE);
            closure(state, snapshot, &tip, &manifest, package).await?
        }
        Kind::Reproducible => {
            let rebuilds = last_rebuilds(&state.db, project).await?;
            reproducible(&manifest, &systems, &rebuilds)
        }
        _ => {
            let trunk = evaluated_trunk(state, snapshot.project(), &tip).await?;
            let report = scan_trunk(state, snapshot, trunk).await?;
            cves(&manifest, &systems, &report)
        }
    };
    Ok(shown.map(|(text, tone)| Value {
        output_of: Some(tip),
        ..Value::status(text, tone)
    }))
}

/// The last trunk job of a commit for a system.
#[derive(FromQueryResult)]
struct TrunkJob {
    target_system: String,
    status: CheckStatus,
    /// Whether it found anything in the flake.
    has_outputs: bool,
}

/// Those of the commit `tip`, without the ones that wait for a system whose last runner is gone.
async fn jobs(state: &AppState, project: &ProjectId, tip: &str) -> Result<Vec<TrunkJob>, DbErr> {
    let sql = format!(
        "SELECT j.target_system, iif(j.status = 'superseded', 'error', j.status) AS status,
                coalesce(json_array_length(j.manifest, '$.outputs'), 0) > 0 AS has_outputs
         FROM sandbox_jobs j
         WHERE j.project_id = ? AND j.commit_id = ? AND j.kind = 'trunk'
           AND j.id = (SELECT max(o.id) FROM sandbox_jobs o
                       WHERE o.project_id = j.project_id AND o.commit_id = j.commit_id
                         AND o.kind = 'trunk' AND o.target_system = j.target_system)
           AND NOT {}",
        abandoned(state.ci.is_some())
    );
    TrunkJob::find_by_statement(statement(sql, [project.as_str().into(), tip.into()]))
        .all(&state.db)
        .await
}

/// How the checks stand after `jobs`, of which each of `systems` should have one.
fn checks(jobs: &[TrunkJob], systems: &[String]) -> Value {
    let any = |wanted: &[CheckStatus]| jobs.iter().any(|job| wanted.contains(&job.status));
    let mut missing = systems
        .iter()
        .filter(|system| jobs.iter().all(|job| job.target_system != **system));
    let (text, tone) = if jobs.is_empty() {
        ("not run", Tone::Neutral)
    } else if any(&[CheckStatus::Failed, CheckStatus::TimedOut]) {
        ("failing", Tone::Bad)
    } else if any(&[CheckStatus::Error]) {
        ("error", Tone::Bad)
    } else if any(&[CheckStatus::Running]) {
        ("running", Tone::Warning)
    } else if any(&[CheckStatus::Queued]) {
        ("queued", Tone::Neutral)
    } else if let Some(system) = missing.next() {
        let text = match missing.count() {
            0 => format!("not run on {system}"),
            more => format!("not run on {} systems", more + 1),
        };
        return Value::status(text, Tone::Neutral);
    } else if jobs.iter().any(|job| !job.has_outputs) {
        ("none", Tone::Neutral)
    } else {
        ("passing", Tone::Good)
    };
    Value::status(text, tone)
}

type Shown = Option<(String, Tone)>;

/// The size of the runtime closure of `package`, for this server's system if it was built for that.
async fn closure(
    state: &AppState,
    snapshot: &Snapshot,
    tip: &str,
    manifest: &Manifest,
    package: &str,
) -> ApiResult<Shown> {
    let is_package = |output: &&FlakeOutput| output.kind == "packages" && output.name == package;
    if !manifest.outputs.iter().any(|output| is_package(&output)) {
        return Ok(None);
    }
    let mut wanted = derivations_of(&manifest.outputs);
    wanted.retain(|(_, attr), _| attr == package);
    let built = closures(&state.db, snapshot.project(), tip, Some(&wanted)).await?;
    let closure = built
        .into_iter()
        .filter(|(key, _)| wanted.contains_key(key))
        .min_by_key(|((system, _), _)| system != local_system());
    // It wasn't built, or it is too large.
    let missing = || ("not recorded".to_owned(), Tone::Neutral);
    let Some((_, closure)) = closure else {
        return Ok(Some(missing()));
    };
    let read = tokio::task::spawn_blocking(move || ClosureSnapshot::parse(&closure.json).ok());
    let closure = read.await.map_err(ApiError::internal)?;
    let shown = closure.map(|closure| (size(closure.total_size()), Tone::Neutral));
    Ok(Some(shown.unwrap_or_else(missing)))
}

/// How many outputs came out the same when they were built again: all that the tip has on `systems`, of the
/// kinds that are rebuilt. A rebuild of another derivation says nothing about them.
fn reproducible(manifest: &Manifest, systems: &[String], rebuilds: &[LastRebuild]) -> Shown {
    let rebuild_of = |output: &FlakeOutput| {
        rebuilds.iter().find(|rebuild| {
            Some(&rebuild.system) == output.system.as_ref()
                && rebuild.output_kind == output.kind
                && rebuild.output_name == output.name
        })
    };
    let outputs = || manifest.outputs.iter();
    let kinds: HashSet<&str> = outputs()
        .filter(|output| rebuild_of(output).is_some())
        .map(|output| &*output.kind)
        .collect();
    let (mut same, mut different, mut missing) = (0, 0, 0);
    for output in outputs().filter(|output| on(systems, output) && kinds.contains(&*output.kind)) {
        match rebuild_of(output) {
            Some(last) if Some(&last.drv_path) != output.derivation.as_ref() => missing += 1,
            Some(last) if last.reproducible => same += 1,
            Some(_) => different += 1,
            None => missing += 1,
        }
    }
    let all = same + different + missing;
    if all == 0 {
        None
    } else if different > 0 {
        Some((format!("{same} of {all}"), Tone::Warning))
    } else if missing > 0 {
        Some((format!("{missing} not rebuilt"), Tone::Neutral))
    } else {
        Some(complete(manifest, format!("{same} of {all}")))
    }
}

/// The number of CVEs known in the packages that the tip has on `systems`. The dev shell is no part of what a
/// project ships.
fn cves(manifest: &Manifest, systems: &[String], report: &TrunkCveReport) -> Shown {
    let packages = || {
        let outputs = manifest.outputs.iter();
        outputs.filter(|output| output.kind == "packages" && on(systems, output))
    };
    let scanned: HashMap<(&str, &str), &OutputCveReport> = report
        .outputs
        .iter()
        .filter(|output| output.built_commit.is_some())
        .map(|output| ((&*output.system, &*output.attr), output))
        .collect();
    let scan_of = |output: &FlakeOutput| {
        let key = (output.system.as_deref()?, &*output.name);
        scanned.get(&key).copied()
    };
    let missing = packages()
        .filter(|output| scan_of(output).is_none())
        .count();
    let known: HashSet<&str> = packages()
        .filter_map(scan_of)
        .flat_map(|output| &output.findings)
        .map(|finding| &*finding.cve_id)
        .collect();
    if !known.is_empty() {
        Some((format!("{} known", known.len()), Tone::Bad))
    } else if missing > 0 {
        Some((format!("{missing} not scanned"), Tone::Neutral))
    } else {
        packages().next()?;
        Some(complete(manifest, "none known".to_owned()))
    }
}

fn on(systems: &[String], output: &FlakeOutput) -> bool {
    (output.system.as_ref()).is_some_and(|system| systems.contains(system))
}

/// The good result `text`, unless the evaluation of the flake left something out.
fn complete(manifest: &Manifest, text: String) -> (String, Tone) {
    match manifest.eval_status {
        EvalStatus::Complete => (text, Tone::Good),
        EvalStatus::Partial => ("partly evaluated".to_owned(), Tone::Neutral),
    }
}

/// `bytes` as the pages write it (`formatSize`).
fn size(bytes: i64) -> String {
    let mut value = bytes as f64;
    let mut unit = "B";
    for next in ["KiB", "MiB", "GiB"] {
        if value < 1024.0 {
            break;
        }
        value /= 1024.0;
        unit = next;
    }
    match unit {
        "B" => format!("{bytes} B"),
        _ => format!("{value:.1} {unit}"),
    }
}

/// `text` for the content or an attribute of an XML element.
fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for char in text.chars() {
        match char {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            char => escaped.push(char),
        }
    }
    escaped
}

/// The image. Its reader's own font shows the text, which `textLength` fits to the width that it has here.
fn render(label: &str, value: &Value) -> String {
    /// In a font of 11 px where all characters are as wide.
    const CHAR: f32 = 6.6;
    const PADDING: f32 = 6.0;
    let width = |text: &str| (text.chars().count() as f32).mul_add(CHAR, 2.0 * PADDING);
    let text = |x: f32, text: &str| {
        format!(
            r#"<text x="{:.1}" y="14" textLength="{:.1}">{}</text>"#,
            x + PADDING,
            width(text) - 2.0 * PADDING,
            escape(text)
        )
    };
    let (left, right) = (width(label), width(&value.text));
    let all = left + right;
    let title = escape(&format!("{label}: {}", value.text));
    let color = value.tone.color();
    let (label, value) = (text(0.0, label), text(left, &value.text));
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{all:.1}" height="20" role="img" aria-label="{title}"><title>{title}</title><clipPath id="r"><rect width="{all:.1}" height="20" rx="4"/></clipPath><g clip-path="url(#r)"><rect width="{all:.1}" height="20" fill="#514359"/><rect x="{left:.1}" width="{right:.1}" height="20" fill="{color}"/></g><g fill="#fff" font-family="ui-monospace,SFMono-Regular,Menlo,Consolas,DejaVu Sans Mono,monospace" font-size="11">{label}{value}</g></svg>"##
    )
}

fn respond(svg: String, headers: &HeaderMap) -> Response {
    let etag = format!("\"{}\"", &blake3::hash(svg.as_bytes()).to_hex()[..32]);
    let mut response = if api::if_none_match(headers, &etag) {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        svg.into_response()
    };
    let headers = response.headers_mut();
    if let Ok(etag) = HeaderValue::from_str(&etag) {
        headers.insert(header::ETAG, etag);
    }
    let fixed = [
        (header::CONTENT_TYPE, "image/svg+xml"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; sandbox",
        ),
    ];
    for (name, value) in fixed {
        headers.insert(name, HeaderValue::from_static(value));
    }
    headers.insert(header::CACHE_CONTROL, CACHE_CONTROL);
    response
}
