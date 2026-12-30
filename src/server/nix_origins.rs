//! Where the value of a NixOS option comes from, for the inspector of the Flake page: each definition
//! of it, with its file, its value and its priority.
//!
//! The evaluation is one more of [`nix_eval`](crate::server::nix_eval), with the same rules: it is
//! offline, and only for those who may see what jobs for the commit evaluate. What a project's modules
//! say about files is only text. A path in the store is matched with the sources of the commit, which
//! the server knows from its lock file, and only that gives a link. Who may follow it is asked anew for
//! each viewer.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPath;
use shelter_proto::flake_lock::FlakeLock;
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::ci::{self, guest};
use crate::server::ci_shelter_pins::usable_shelter_pins;
use crate::server::error::{ApiError, ApiResult};
use crate::server::flake_lock;
use crate::server::lock_diff;
use crate::server::lock_update::shelter_commit::ShelterCommit;
use crate::server::nix_drv_diff::source_path;
use crate::server::nix_eval::{EvalCache, Sandbox, attr_names, validate_attr_path, visible_commit};
use crate::server::nix_store;
use crate::server::reads::{self, FlakeFile};
use crate::server::storage::ProjectPath;
use crate::server::text::truncated;
use crate::server::typeid::{ProjectId, UserId};

/// For all evaluations of one option: one alone has the time of an attribute.
const TIMEOUT: Duration = Duration::from_secs(30);
const MAX_VALUE_BYTES: usize = 64 << 10;
/// Of each definition, of which there can be 256.
const MAX_DEFINED_BYTES: usize = 4 << 10;
/// Longest value on one line.
const MAX_LINE: usize = 80;
const MAX_FILE_BYTES: usize = 1024;
/// Longest type of an option. That of an enumeration names all its values.
const MAX_TYPE_BYTES: usize = 200;

/// A value as JSON.
#[treat::schema]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EvaluatedValue {
    pub json: Option<String>,
    /// `json` is cut off.
    pub truncated: bool,
    /// Why there is no `json`.
    pub error: Option<String>,
}

/// The file of a definition.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DefinitionFile {
    /// Within its source, or what the module says instead of a file.
    pub path: String,
    /// The input that it is in, such as `nixpkgs` or `home-manager/nixpkgs`.
    pub input: Option<String>,
    /// The project of this server that has the file at `commit`.
    pub project: Option<String>,
    pub commit: Option<String>,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NixOptionDefinition {
    /// `None` if no file is known, or it is hidden.
    pub file: Option<DefinitionFile>,
    /// It is in an input that the viewer can't read.
    pub file_hidden: bool,
    pub line: Option<i64>,
    /// 50 for `mkForce`, 100 without any, 1000 for `mkDefault`, 1500 for the default of the option. `None`
    /// if it can't be evaluated.
    pub priority: Option<i64>,
    pub is_default: bool,
    /// It is part of the option's value. Never set if the question went on below the option.
    pub won: bool,
    pub value: EvaluatedValue,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NixOptionOrigins {
    pub commit_id: String,
    /// The path of the option, which the question may go on below.
    pub option: String,
    pub option_type: Option<String>,
    pub value: EvaluatedValue,
    /// Those that won first.
    pub definitions: Vec<NixOptionDefinition>,
    /// How many more there are.
    pub omitted: i64,
    pub duration_ms: i64,
    pub cached: bool,
}

/// An answer for any viewer, whose definitions have files as Nix gave them.
struct Evaluated {
    origins: NixOptionOrigins,
    /// Another try may say more.
    timed_out: bool,
    files: Vec<Option<String>>,
    /// The commit's own source tree in the store.
    own: String,
    /// The store names of the inputs' source trees, with what the lock file calls these.
    inputs: Vec<(String, String)>,
}

static CACHE: LazyLock<EvalCache<Arc<Evaluated>>> = LazyLock::new(EvalCache::default);

/// Splits `nixosConfigurations.web.config.networking.hostName` into the configuration and the names of
/// the option.
fn option_of(attr_path: &str) -> Option<(String, Vec<String>)> {
    let mut names = attr_names(attr_path).into_iter();
    let (kind, host, part) = (names.next()?, names.next()?, names.next()?);
    let known = matches!(kind.as_str(), "nixosConfigurations" | "homeConfigurations")
        && matches!(part.as_str(), "config" | "options");
    let names: Vec<String> = names.collect();
    (known && !names.is_empty()).then(|| (format!("{kind}.\"{host}\""), names))
}

/// `names` as an attribute path.
fn attr_path(names: &[String]) -> String {
    let plain = |name: &String| {
        let mut bytes = name.bytes();
        bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'\''))
    };
    let quoted = names.iter().map(|name| match plain(name) {
        true => name.clone(),
        false => format!("{name:?}"),
    });
    quoted.collect::<Vec<_>>().join(".")
}

fn shown(value: Result<String, String>, max: usize) -> EvaluatedValue {
    match value {
        Ok(json) => {
            let pretty = (json.len() > MAX_LINE)
                .then(|| serde_json::from_str::<serde_json::Value>(&json).ok())
                .flatten()
                .and_then(|value| serde_json::to_string_pretty(&value).ok());
            let json = pretty.unwrap_or(json);
            EvaluatedValue {
                truncated: json.len() > max,
                json: Some(json[..json.floor_char_boundary(max)].to_owned()),
                error: None,
            }
        }
        Err(reason) => EvaluatedValue {
            error: Some(reason),
            ..EvaluatedValue::default()
        },
    }
}

/// Core of the RPC and the REST endpoint.
pub(crate) async fn option_origins(
    state: &AppState,
    viewer: &UserId,
    project: (&ProjectId, &ProjectPath),
    rev: Option<&str>,
    raw_attr_path: &str,
) -> ApiResult<NixOptionOrigins> {
    let asked = validate_attr_path(raw_attr_path)?;
    let (configuration, names) = option_of(&asked).ok_or_else(|| {
        ApiError::bad_request(
            "not_an_option",
            "Ask for an option such as nixosConfigurations.web.config.networking.hostName",
        )
    })?;
    let commit = visible_commit(state, viewer, project, rev).await?;
    let key = (
        project.0.to_string(),
        commit.hex(),
        format!("{configuration}.{}", attr_path(&names)),
    );
    let (evaluated, cached) = match CACHE.get(&key) {
        Some(hit) => (hit, true),
        None => {
            let runner = state.ci.as_ref().ok_or_else(|| {
                // The page doesn't get the text of a 5xx.
                ApiError::conflict(
                    "eval_unavailable",
                    "This server has no sandbox of its own, which showing definitions needs",
                )
            })?;
            let asked = (configuration.as_str(), names.as_slice());
            let evaluated = evaluate(state, runner, viewer, project, &commit, asked).await?;
            let evaluated = Arc::new(evaluated);
            if !evaluated.timed_out {
                CACHE.put(key, evaluated.clone());
            }
            (evaluated, false)
        }
    };
    let mut origins = evaluated.origins.clone();
    origins.cached = cached;
    let sources = Sources::of(state, viewer, project, &evaluated).await?;
    for (definition, file) in origins.definitions.iter_mut().zip(&evaluated.files) {
        if let Some(file) = file {
            definition.file = sources.place(file);
            definition.file_hidden = definition.file.is_none();
        }
        if definition.file.is_none() {
            definition.line = None;
        }
    }
    Ok(origins)
}

async fn evaluate(
    state: &AppState,
    runner: &ci::Runner,
    viewer: &UserId,
    (project, path): (&ProjectId, &ProjectPath),
    commit: &CommitId,
    (configuration, names): (&str, &[String]),
) -> ApiResult<Evaluated> {
    let sandbox = Sandbox::start(state, runner, viewer, project, &commit.hex()).await?;
    let found = guest::option_origins(&sandbox.guest, configuration, names, TIMEOUT).await;
    sandbox.close().await;
    let found = found.map_err(|(_, message)| ApiError::bad_request("eval_failed", message))?;

    let snapshot = state.registry.snapshot(path).await?;
    let own = ShelterCommit::at(&snapshot, commit.clone()).await?.meta;
    let inputs = match reads::flake_file(&snapshot, commit, "flake.lock").await? {
        // Nix could evaluate it.
        FlakeFile::Text(text) => flake_lock::background(move || Ok(inputs_of(&text))).await?,
        FlakeFile::Missing | FlakeFile::Unreadable(_) => Vec::new(),
    };
    let mut files = Vec::with_capacity(found.definitions.len());
    let mut definitions = Vec::with_capacity(found.definitions.len());
    for definition in found.definitions {
        files.push(definition.file);
        definitions.push(NixOptionDefinition {
            file: None,
            file_hidden: false,
            line: definition.line.and_then(|line| i64::try_from(line).ok()),
            priority: definition.priority,
            is_default: definition.is_default,
            won: definition.won,
            value: shown(definition.value, MAX_DEFINED_BYTES),
        });
    }
    Ok(Evaluated {
        origins: NixOptionOrigins {
            commit_id: commit.hex(),
            option: attr_path(&found.option),
            option_type: (found.option_type).map(|text| truncated(text, MAX_TYPE_BYTES)),
            value: shown(found.value, MAX_VALUE_BYTES),
            definitions,
            omitted: found.omitted as i64,
            duration_ms: found.duration_ms as i64,
            cached: false,
        },
        timed_out: found.timed_out,
        files,
        own: source_path(&own.nar_hash).ok_or_else(|| ApiError::internal("not a NAR hash"))?,
        inputs,
    })
}

/// The store names of the source trees that the lock file `text` pins, with the names of the inputs.
fn inputs_of(text: &str) -> Vec<(String, String)> {
    let Ok(lock) = FlakeLock::parse(text, usize::MAX) else {
        return Vec::new();
    };
    let nodes = lock.nodes.iter().enumerate();
    nodes
        .filter_map(|(index, node)| {
            let tree = source_path(node.locked.as_ref()?.nar_hash.as_deref()?)?;
            Some((tree, lock_diff::path(&lock, index)))
        })
        .collect()
}

/// A commit of a project on this server.
type Linked = (String, String);

/// The sources of a commit, as one viewer may know them.
struct Sources<'a> {
    evaluated: &'a Evaluated,
    own: Linked,
    /// The pinned commits of this server, by their trees; `None` if the viewer can't read any with the tree.
    pinned: HashMap<String, Option<Linked>>,
}

impl<'a> Sources<'a> {
    async fn of(
        state: &AppState,
        viewer: &UserId,
        (project, path): (&ProjectId, &ProjectPath),
        evaluated: &'a Evaluated,
    ) -> ApiResult<Self> {
        let commit = &evaluated.origins.commit_id;
        let mut pinned = HashMap::new();
        for pin in usable_shelter_pins(state, project, commit).await? {
            let Some(tree) = source_path(&pin.nar_hash) else {
                continue;
            };
            let readable = access::find(&state.db, Some(viewer), &pin.project_path).await?;
            let linked: &mut Option<Linked> = pinned.entry(tree).or_default();
            if let Some(target) = readable {
                linked.get_or_insert((target.path, pin.rev));
            }
        }
        Ok(Self {
            evaluated,
            own: (path.to_string(), commit.clone()),
            pinned,
        })
    }

    /// What to say about `file`; `None` if it may be in an input that the viewer can't read.
    fn place(&self, file: &str) -> Option<DefinitionFile> {
        let hides = self.pinned.values().any(Option::is_none);
        let unlinked = |path: &str, input: Option<&String>| DefinitionFile {
            path: truncated(path.to_owned(), MAX_FILE_BYTES),
            input: input.cloned(),
            project: None,
            commit: None,
        };
        let Some((tree, path)) = nix_store::base_name(file).and_then(|path| path.split_once('/'))
        else {
            return (!hides).then(|| unlinked(file, None));
        };
        // Such as `flake.nix#nixosModules.default`.
        let path = path.split('#').next().unwrap_or(path);
        let path = path.split(", via option ").next().unwrap_or(path);
        let input = (self.evaluated.inputs.iter()).find(|(input, _)| input == tree);
        let input = input.map(|(_, name)| name);
        let linked = if tree == self.evaluated.own {
            Some(&self.own)
        } else {
            match self.pinned.get(tree) {
                Some(linked) => Some(linked.as_ref()?),
                None => None,
            }
        };
        match linked {
            Some((project, commit)) if is_file_path(path) => Some(DefinitionFile {
                input: input.filter(|_| tree != self.evaluated.own).cloned(),
                project: Some(project.clone()),
                commit: Some(commit.clone()),
                ..unlinked(path, None)
            }),
            _ if input.is_some() => Some(unlinked(path, input)),
            // Something that the evaluation made, maybe of an input.
            _ => (!hides).then(|| unlinked(&format!("{}/{path}", without_hash(tree)), None)),
        }
    }
}

fn without_hash(tree: &str) -> &str {
    tree.split_once('-').map_or(tree, |(_, name)| name)
}

/// Whether the code page can have a URL for `path`.
fn is_file_path(path: &str) -> bool {
    path.len() <= MAX_FILE_BYTES
        && RepoPath::from_internal_string(path).is_ok()
        && !path.is_empty()
        && path.split('/').all(|name| !matches!(name, "." | ".."))
}

/// Where the value of the NixOS or Home Manager option at `attr_path` comes from. It starts a VM, so it needs
/// an account.
#[treat::rpc(browser)]
pub async fn nix_option_origins(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    rev: Option<String>,
    attr_path: String,
) -> ApiResult<NixOptionOrigins> {
    let viewer = &viewer.user().id;
    let project_path = access::project_path(state, viewer, &path).await?;
    let project = access::readable(&state.db, viewer, project_path.as_str()).await?;
    let place = (&project.id, &project_path);
    option_origins(state, viewer, place, rev.as_deref(), &attr_path).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_options_of_configurations_are_options() {
        let option = |path: &str| option_of(path).map(|(host, names)| (host, attr_path(&names)));
        let found = |host: &str, names: &str| Some((host.to_owned(), names.to_owned()));
        assert_eq!(
            option("nixosConfigurations.web.config.networking.hostName"),
            found("nixosConfigurations.\"web\"", "networking.hostName")
        );
        assert_eq!(
            option(r#"homeConfigurations."a@b.c".options.programs."x.y".enable"#),
            found("homeConfigurations.\"a@b.c\"", "programs.\"x.y\".enable")
        );
        for other in [
            "nixosConfigurations.web.config",
            "nixosConfigurations.web.pkgs.hello",
            "packages.x86_64-linux.config.a",
        ] {
            assert_eq!(option(other), None, "{other}");
        }
    }

    /// The files are the project's words, so only its known sources give links.
    #[test]
    fn only_files_of_known_sources_are_linked() {
        let tree = |digit: char| format!("{}-source", digit.to_string().repeat(32));
        let evaluated = Evaluated {
            origins: NixOptionOrigins {
                commit_id: "c1".into(),
                option: String::new(),
                option_type: None,
                value: EvaluatedValue::default(),
                definitions: Vec::new(),
                omitted: 0,
                duration_ms: 0,
                cached: false,
            },
            timed_out: false,
            files: Vec::new(),
            own: tree('0'),
            inputs: vec![(tree('1'), "nixpkgs".into()), (tree('2'), "shared".into())],
        };
        let sources = |shared: Option<Linked>| Sources {
            evaluated: &evaluated,
            own: ("alice/web".into(), "c1".into()),
            pinned: HashMap::from([(tree('2'), shared)]),
        };
        let place = |sources: &Sources<'_>, file: String| {
            let DefinitionFile {
                path,
                input,
                project,
                commit,
            } = sources.place(&file)?;
            Some((path, input, project.zip(commit)))
        };
        let of = |digit: char, path: &str| format!("/nix/store/{}/{path}", tree(digit));
        let text = |text: &str| Some(text.to_owned());
        let link = |project: &str, commit: &str| Some((project.to_owned(), commit.to_owned()));

        let all = sources(link("alice/shared", "c2"));
        let own = Some(("hosts/web.nix".to_owned(), None, link("alice/web", "c1")));
        assert_eq!(place(&all, of('0', "hosts/web.nix")), own);
        assert_eq!(place(&all, of('0', "hosts/web.nix#nixosModules.web")), own);
        assert_eq!(
            place(&all, of('0', "../x")),
            Some(("source/../x".into(), None, None))
        );
        assert_eq!(
            place(&all, of('1', "nixos/ssh.nix")),
            Some(("nixos/ssh.nix".into(), text("nixpkgs"), None))
        );
        assert_eq!(
            place(&all, of('2', "a.nix")),
            Some(("a.nix".into(), text("shared"), link("alice/shared", "c2")))
        );
        let made = Some(("source/a.nix".into(), None, None));
        assert_eq!(place(&all, of('3', "a.nix")), made);
        let unknown = "<unknown-file>".to_owned();
        assert_eq!(
            place(&all, unknown.clone()),
            Some((unknown.clone(), None, None))
        );

        // Whatever may be of an input that the viewer can't read, says nothing.
        let some = sources(None);
        assert_eq!(place(&some, of('0', "hosts/web.nix")), own);
        assert_eq!(
            place(&some, of('1', "a.nix")),
            Some(("a.nix".into(), text("nixpkgs"), None))
        );
        for file in [of('2', "a.nix"), of('3', "a.nix"), unknown] {
            assert_eq!(place(&some, file), None);
        }
    }

    #[test]
    fn long_values_are_cut_between_characters() {
        let json = format!("\"{}\"", "é".repeat(100));
        let cut = shown(Ok(json), 100);
        assert!(cut.truncated && cut.json.unwrap().len() == 99);
        let short = shown(Ok("[80]".into()), 100);
        assert_eq!(
            (short.json.as_deref(), short.truncated),
            (Some("[80]"), false)
        );
    }
}
