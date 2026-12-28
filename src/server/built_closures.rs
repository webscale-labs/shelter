//! The runtime closure of each package at a commit, also of those that the commit didn't build.
//!
//! CI builds only what changed, so the closure of an unchanged package was recorded for the commit
//! that last built it. Both commits evaluated the package to the same derivation, which is how it
//! is found: a build of another derivation never stands in for it.

use std::collections::{BTreeMap, HashMap};

use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr};

use crate::server::ci_manifest::FlakeOutput;
use crate::server::error::{ApiError, ApiResult};
use crate::server::project::Project;
use crate::server::proposals::rows::project_id;
use crate::server::query::scalar;

/// The system and attribute of an output, as its closure is recorded: `default` for a package,
/// `devShells.default` for the dev shell.
pub(crate) type OutputKey = (String, String);

/// The derivation of each package that evaluated, and of the default dev shell.
pub(crate) type Derivations = BTreeMap<OutputKey, String>;

/// A recorded closure.
#[derive(Clone, Debug)]
pub(crate) struct BuiltClosure {
    /// The commit whose job built it.
    pub commit: String,
    /// A [`ClosureSnapshot`](crate::server::nix_diff::ClosureSnapshot).
    pub json: String,
}

pub(crate) type Closures = BTreeMap<OutputKey, BuiltClosure>;

/// How many builds of an output are looked at for one of the wanted derivation, newest first.
const MAX_CANDIDATES: i64 = 64;

/// What `commit` evaluated to, or `None` if no job evaluated it.
pub(crate) async fn derivations(
    db: &DatabaseConnection,
    project: &str,
    commit: &str,
) -> ApiResult<Option<Derivations>> {
    evaluated(db, project, commit, "'trunk', 'eval'").await
}

/// The JSON of the last manifest that a job of one of `kinds`, a list in SQL, evaluated `commit` to:
/// that of a trunk job if there is one.
pub(super) async fn stored_manifest_json(
    db: &impl ConnectionTrait,
    project: &str,
    commit: &str,
    kinds: &str,
) -> Result<Option<String>, DbErr> {
    // Sorts the IDs alone, as a manifest can have megabytes.
    let sql = format!(
        "SELECT manifest FROM sandbox_jobs WHERE id = (
             SELECT id FROM sandbox_jobs
             WHERE project_id = ? AND commit_id = ? AND kind IN ({kinds})
             AND manifest IS NOT NULL
             ORDER BY kind = 'trunk' DESC, id DESC LIMIT 1)"
    );
    scalar(db, sql, [project.into(), commit.into()]).await
}

/// [`derivations`] by a job of one of `kinds`.
async fn evaluated(
    db: &DatabaseConnection,
    project: &str,
    commit: &str,
    kinds: &str,
) -> ApiResult<Option<Derivations>> {
    // Without the derivations' contents, which take most of a manifest.
    #[derive(serde::Deserialize)]
    struct Manifest {
        #[serde(default)]
        outputs: Vec<Output>,
    }
    #[derive(serde::Deserialize)]
    struct Output {
        kind: String,
        system: Option<String>,
        name: String,
        derivation: Option<String>,
    }
    let Some(json) = stored_manifest_json(db, project, commit, kinds).await? else {
        return Ok(None);
    };
    let manifest: Manifest = serde_json::from_str(&json)
        .map_err(|error| ApiError::internal(format!("saved manifest of {commit}: {error}")))?;
    let outputs = manifest.outputs.into_iter();
    Ok(Some(
        outputs
            .filter_map(|o| Some((key(&o.kind, o.system?, &o.name)?, o.derivation?)))
            .collect(),
    ))
}

/// The same of a manifest that isn't stored.
pub(crate) fn derivations_of(outputs: &[FlakeOutput]) -> Derivations {
    outputs
        .iter()
        .filter_map(|output| {
            let key = key(&output.kind, output.system.clone()?, &output.name)?;
            Some((key, output.derivation.clone()?))
        })
        .collect()
}

/// `None` for an output whose closure isn't recorded.
pub(crate) fn key(kind: &str, system: String, name: &str) -> Option<OutputKey> {
    match (kind, name) {
        ("packages", _) => Some((system, name.to_owned())),
        ("devShells", "default") => Some((system, "devShells.default".to_owned())),
        _ => None,
    }
}

/// The closures of `commit`: those its own jobs recorded, and for the rest of `wanted` (what the
/// commit evaluated to) the newest trunk build of the same derivation. What a proposal's job says
/// that it built counts only for that proposal.
pub(crate) async fn closures(
    db: &DatabaseConnection,
    project: &Project,
    commit: &str,
    wanted: Option<&Derivations>,
) -> ApiResult<Closures> {
    let storage = &project.storage;
    let mut closures: Closures = storage
        .read_closure_snapshots(project.id, commit)
        .await?
        .into_iter()
        .map(|(key, json)| {
            let commit = commit.to_owned();
            (key, BuiltClosure { commit, json })
        })
        .collect();
    let id = project_id(project);
    let mut on_trunk: HashMap<String, Option<Derivations>> = HashMap::new();
    for (key, derivation) in wanted.into_iter().flatten() {
        if closures.contains_key(key) {
            continue;
        }
        let (system, attr) = key;
        let builds = storage
            .closure_commits(project.id, system, attr, MAX_CANDIDATES)
            .await?;
        for built in builds {
            if !on_trunk.contains_key(&built) {
                let at = evaluated(db, id.as_str(), &built, "'trunk'").await?;
                on_trunk.insert(built.clone(), at);
            }
            let same = on_trunk[&built]
                .as_ref()
                .is_some_and(|at| at.get(key) == Some(derivation));
            if same
                && let Some(json) = storage
                    .read_closure_snapshot(project.id, &built, system, attr)
                    .await?
            {
                closures.insert(
                    key.clone(),
                    BuiltClosure {
                        commit: built,
                        json,
                    },
                );
                break;
            }
        }
    }
    Ok(closures)
}
