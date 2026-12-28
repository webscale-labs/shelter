//! Updates the inputs in the text of a lock file.
//!
//! In `flake.lock`, an update replaces an input with everything below it, as `nix flake update` does
//! ([`flake_lock`]).
//!
//! `tack update` does more for some pins than to lock the newest commit: it verifies signatures,
//! follows tags, applies patches, and leaves frozen ones alone. [`tack::TackInput::hold`] knows them,
//! and an update skips them and says so.
//!
//! The commit of a Shelter project goes into the lock file of another one only if the user of the
//! update can read that project and, when it is private, its maintainers allow it as an input.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::Duration;

use anyhow::{Context as _, bail};
use jj_lib::object_id::ObjectId as _;
use serde_json::{Map as JsonMap, Value as JsonValue};
use shelter_proto::pins::{match_shelter_git_url, valid_rev};
use tokio::time::Instant;

use super::github::UpstreamResolver;
use super::schedule::UpdatedInputSummary;
use super::shelter_commit::{LockedCommit, ShelterCommit, newest_commit, overrides, set_locked};
use crate::AppState;
use crate::server::access;
use crate::server::ci_shelter_pins;
use crate::server::flake_lock::{self, Declarations, FlakeFiles, FlakeSource, LockTree};
use crate::server::repo::snapshot::Snapshot;
use crate::server::storage::ProjectPath;
use crate::server::tack;
use crate::server::typeid::{ProjectId, UserId};

pub(crate) const TACK_LOCK: &str = ".tack/pins.lock.json";

/// Maximum inputs updated in a single run.
const MAX_UPDATES_PER_RUN: usize = 64;

/// Most inputs that one run looks for updates of.
const MAX_CHECKED_PER_RUN: usize = 512;

/// How long a run looks for updates. What it found until then is proposed, and the next run goes on:
/// other projects wait for this one.
const MAX_RUN: Duration = Duration::from_secs(600);

/// Which inputs to update: all, or those with these names or in these groups.
struct InputFilter<'a> {
    names: BTreeSet<&'a str>,
    groups: BTreeSet<&'a str>,
}

impl<'a> InputFilter<'a> {
    fn parse(raw: &'a str) -> Self {
        let tokens = raw.split([',', '\n', ' ']).map(str::trim);
        let (groups, names): (BTreeSet<&str>, BTreeSet<&str>) = tokens
            .filter(|token| !matches!(*token, "" | "group:"))
            .partition(|token| token.starts_with("group:"));
        Self {
            names,
            groups: groups
                .iter()
                .map(|group| &group["group:".len()..])
                .collect(),
        }
    }

    fn matches(&self, name: &str, group: Option<&str>) -> bool {
        (self.names.is_empty() && self.groups.is_empty())
            || self.names.contains(name)
            || group.is_some_and(|group| self.groups.contains(group))
    }
}

/// Who updates the inputs of which project.
pub(super) struct Updater<'a> {
    pub state: &'a AppState,
    pub actor: &'a UserId,
    pub consumer: &'a ProjectId,
    pub resolver: &'a dyn UpstreamResolver,
}

/// Why an input that Shelter hosts stays as it is. It is the same for a project that doesn't exist
/// and for a private one, since everyone who can read the update sees it.
const NOT_AVAILABLE: &str = "not a project that this one can use";

impl Updater<'_> {
    /// The project at `path`, if the user can read it and this project may have it as an input.
    async fn target(&self, path: &str) -> anyhow::Result<Option<Snapshot>> {
        let Some(target) = access::find(&self.state.db, self.actor, path).await? else {
            return Ok(None);
        };
        let allowed =
            ci_shelter_pins::consumer_allowed_private_target(self.state, self.consumer, &target)
                .await?;
        match ProjectPath::parse(&target.path).filter(|_| allowed) {
            Some(path) => Ok(Some(self.state.registry.snapshot(&path).await?)),
            None => Ok(None),
        }
    }

    /// The newest commit of `reference` in a repository on GitHub, and the flakes in it; `None` if
    /// that is `current`.
    async fn newest_on_github(
        &self,
        owner: &str,
        repo: &str,
        reference: Option<&str>,
        current: &str,
    ) -> anyhow::Result<Option<(LockedCommit, BTreeMap<String, String>)>> {
        let newest = (self.resolver)
            .resolve_github(owner, repo, reference)
            .await?;
        if newest.rev == current {
            return Ok(None);
        }
        let source = (self.resolver)
            .fetch_github(owner, repo, &newest.rev)
            .await?;
        let commit = LockedCommit {
            rev: newest.rev,
            nar_hash: source.nar_hash,
            last_modified: newest.last_modified,
            rev_count: None,
        };
        Ok(Some((commit, source.flakes)))
    }
}

/// A lock file with updated inputs.
pub(super) struct UpdatedLock {
    pub file: &'static str,
    pub text: String,
    pub updated: Vec<UpdatedInputSummary>,
    pub skipped: Vec<String>,
    pub failed: Vec<String>,
}

/// What became of one input, with what an update changes in the lock file.
enum Update<T> {
    Done(UpdatedInputSummary, T),
    Current,
    Skipped(String),
}

fn skipped<T>(reason: &str) -> anyhow::Result<Update<T>> {
    Ok(Update::Skipped(reason.to_owned()))
}

/// What a run did with the inputs of a lock file so far.
struct Progress {
    started: Instant,
    /// The inputs over [`MAX_CHECKED_PER_RUN`].
    more: usize,
    updated: Vec<UpdatedInputSummary>,
    skipped: Vec<String>,
    failed: Vec<String>,
}

impl Progress {
    /// Starts a run over `inputs`, of which it keeps as many as the run checks.
    fn start<T>(inputs: &mut Vec<T>) -> Self {
        let more = inputs.len().saturating_sub(MAX_CHECKED_PER_RUN);
        inputs.truncate(MAX_CHECKED_PER_RUN);
        Self {
            started: Instant::now(),
            more,
            updated: Vec::new(),
            skipped: Vec::new(),
            failed: Vec::new(),
        }
    }

    /// Whether the run has no time or place left for the input `name`.
    fn is_over(&mut self, name: &str) -> bool {
        let over = self.updated.len() >= MAX_UPDATES_PER_RUN || self.started.elapsed() >= MAX_RUN;
        if over {
            self.skipped.push(format!("{name} (run limit)"));
        }
        over
    }

    /// Records what became of the input `name`, and gives what changes in the lock file.
    fn add<T>(&mut self, name: &str, update: anyhow::Result<Update<T>>) -> Option<T> {
        match update {
            Ok(Update::Done(summary, change)) => {
                self.updated.push(summary);
                return Some(change);
            }
            Ok(Update::Current) => {}
            Ok(Update::Skipped(reason)) => self.skipped.push(format!("{name} ({reason})")),
            Err(err) => self.failed.push(format!("{name} ({err:#})")),
        }
        None
    }

    fn finish(mut self, file: &'static str, text: String) -> UpdatedLock {
        if self.more > 0 {
            self.skipped.push(format!("{} more (run limit)", self.more));
        }
        UpdatedLock {
            file,
            text,
            updated: self.updated,
            skipped: self.skipped,
            failed: self.failed,
        }
    }
}

// ---------- Tack ----------

/// What `.tack/pins.toml` in `text` says about the inputs. A file that Tack would refuse is an error, as
/// what it means for an input isn't known.
pub(super) async fn tack_config(text: &str) -> anyhow::Result<tack::TackConfig> {
    let text = text.to_owned();
    flake_lock::background(move || {
        let (config, problems) = tack::parse_pins_toml(&text)
            .map_err(|problem| anyhow::anyhow!(".tack/pins.toml {problem}"))?;
        if let Some(problem) = problems.first() {
            bail!(".tack/pins.toml: {problem}");
        }
        Ok(config)
    })
    .await
}

/// Why the entry `pin` of a Tack lock file, which `input` declares, stays as it is; `None` if it may
/// move to another commit.
pub(super) fn tack_hold(input: Option<&tack::TackInput>, pin: &JsonValue) -> Option<String> {
    let Some(input) = input else {
        return Some("not declared in .tack/pins.toml".to_owned());
    };
    input
        .hold()
        .or_else(|| pin.as_object().and_then(unmovable).map(str::to_owned))
}

/// What the entry `pin` of a Tack lock file has that a new commit alone doesn't give.
fn unmovable(pin: &JsonMap<String, JsonValue>) -> Option<&'static str> {
    let set = |name: &str| pin.get(name).and_then(JsonValue::as_bool) == Some(true);
    if pin.contains_key("patched") {
        Some("has patches")
    } else if set("submodules") {
        Some("has submodules")
    } else if set("lfs") {
        Some("uses Git LFS")
    } else {
        None
    }
}

/// Updates the GitHub inputs and the projects of this server in the Tack lock file `text`, except
/// those for which `tack update` does more ([`tack_hold`]).
pub(super) async fn update_tack_lock(
    updater: &Updater<'_>,
    text: &str,
    pins_toml: &str,
    filter: &str,
) -> anyhow::Result<UpdatedLock> {
    let mut root: JsonValue = serde_json::from_str(text).context("invalid .tack/pins.lock.json")?;
    let entries = root
        .as_object_mut()
        .context(".tack/pins.lock.json must be a JSON object")?;
    let filter = InputFilter::parse(filter);
    let config = tack_config(pins_toml).await?;
    let inputs: HashMap<&str, &tack::TackInput> = (config.inputs.iter())
        .map(|input| (input.name.as_str(), input))
        .collect();
    let omitted: HashSet<&str> = config.omit_inputs.iter().map(String::as_str).collect();

    let names = entries
        .keys()
        .filter(|name| !name.starts_with('$') && !omitted.contains(name.as_str()));
    let mut names: Vec<String> = names
        .filter(|name| {
            let input = inputs.get(name.as_str());
            filter.matches(name, input.and_then(|input| input.group.as_deref()))
        })
        .cloned()
        .collect();
    let mut progress = Progress::start(&mut names);
    for name in names {
        if progress.is_over(&name) {
            continue;
        }
        let input = inputs.get(name.as_str()).copied();
        let update = update_tack_pin(updater, input, &config.shorturls, &entries[&name]).await;
        if let Some(pin) = progress.add(&name, update) {
            entries.insert(name, pin.into());
        }
    }
    let text = if progress.updated.is_empty() {
        text.to_owned()
    } else {
        flake_lock::pretty(&root)?
    };
    Ok(progress.finish(TACK_LOCK, text))
}

/// Moves the entry `pin`, which `input` declares, to its newest commit.
async fn update_tack_pin(
    updater: &Updater<'_>,
    input: Option<&tack::TackInput>,
    shorturls: &[tack::TackKeyValue],
    pin: &JsonValue,
) -> anyhow::Result<Update<JsonMap<String, JsonValue>>> {
    if let Some(reason) = tack_hold(input, pin) {
        return Ok(Update::Skipped(reason));
    }
    let (Some(input), Some(pin)) = (input, pin.as_object()) else {
        return skipped("not an entry of Tack");
    };
    let Some(url) = input.url.as_deref() else {
        return skipped("has no URL");
    };
    let url = match tack::expand_shorturl(url, shorturls) {
        Ok(url) => url,
        Err(problem) => return Ok(Update::Skipped(problem)),
    };
    let declared = DeclaredSource::parse(&url);
    if declared.pinned {
        return skipped("pinned rev");
    }
    // An entry of an older URL is Tack's to replace, with what else depends on it.
    const MOVED: &str = "its URL changed since `tack update`";
    let text = |name: &str| pin.get(name).and_then(JsonValue::as_str);
    let current = text("rev").unwrap_or_default();
    let reference = declared.reference.as_deref().or(text("ref"));
    let (commit, source) = match text("type").unwrap_or_default() {
        "github" => {
            let (Some(owner), Some(repo)) = (text("owner"), text("repo")) else {
                return skipped("no repository");
            };
            if text("host").is_some_and(|host| host != "github.com") {
                return skipped("GitHub Enterprise");
            }
            let same = declared.github.as_ref().is_some_and(|(of, name)| {
                of.eq_ignore_ascii_case(owner) && name.eq_ignore_ascii_case(repo)
            });
            if !same {
                return skipped(MOVED);
            }
            let newest = updater.newest_on_github(owner, repo, reference, current);
            let Some((commit, _)) = newest.await? else {
                return Ok(Update::Current);
            };
            (commit, format!("github:{owner}/{repo}"))
        }
        "git" => {
            let origin = &updater.state.auth_runtime.origin;
            let locked = text("url").and_then(|url| tack::shelter_project_from_url(url, origin));
            let Some(project) = locked else {
                return skipped("external git");
            };
            if tack::shelter_project_from_url(&url, origin).as_ref() != Some(&project) {
                return skipped(MOVED);
            }
            let Some(target) = updater.target(&project).await? else {
                return skipped(NOT_AVAILABLE);
            };
            let newest = newest_commit(&target, reference).await?;
            if newest.hex() == current {
                return Ok(Update::Current);
            }
            let commit = ShelterCommit::at(&target, newest).await?.meta;
            (commit, format!("shelter:{project}"))
        }
        other => return skipped(other),
    };
    let summary = UpdatedInputSummary {
        name: input.name.clone(),
        old_rev: current.to_owned(),
        new_rev: commit.rev.clone(),
        source,
    };
    let mut pin = pin.clone();
    set_tack_pin(&mut pin, &commit)?;
    Ok(Update::Done(summary, pin))
}

/// Moves an entry of a Tack lock file to another commit of the same repository, without what Tack
/// recorded about the old one.
pub(crate) fn set_tack_pin(
    pin: &mut JsonMap<String, JsonValue>,
    commit: &LockedCommit,
) -> anyhow::Result<()> {
    if let Some(reason) = unmovable(pin) {
        bail!("only `tack update` can move an input that {reason}");
    }
    pin.insert("rev".into(), commit.rev.clone().into());
    pin.insert("narHash".into(), commit.nar_hash.clone().into());
    pin.insert("lastModified".into(), commit.last_modified.into());
    for of_old in ["signedBy", "tag", "version", "archive"] {
        pin.remove(of_old);
    }
    Ok(())
}

/// What the URL of a Tack input says about its commit.
#[derive(Debug, Default, PartialEq, Eq)]
struct DeclaredSource {
    /// The owner and the name of a `github:` one.
    github: Option<(String, String)>,
    reference: Option<String>,
    /// The URL names the commit itself.
    pinned: bool,
}

impl DeclaredSource {
    fn parse(url: &str) -> Self {
        let mut declared = Self::default();
        let url = url.split('#').next().unwrap_or(url);
        let (path, query) = url.split_once('?').unwrap_or((url, ""));
        if let Some(path) = path.strip_prefix("github:") {
            let mut parts = path.splitn(3, '/');
            if let (Some(owner), Some(repo)) = (parts.next(), parts.next()) {
                declared.github = Some((owner.to_owned(), repo.to_owned()));
            }
            let reference = parts.next().map(str::trim);
            declared.reference = reference
                .filter(|reference| !reference.is_empty())
                .map(str::to_owned);
        }
        for (key, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
            match key {
                "rev" if !value.is_empty() => declared.pinned = true,
                "ref" if !value.is_empty() => declared.reference = Some(value.to_owned()),
                _ => {}
            }
        }
        declared.pinned |=
            (declared.reference.as_ref()).is_some_and(|reference| valid_rev(reference));
        declared
    }
}

// ---------- flake.lock ----------

/// Updates the GitHub inputs and the projects of this server in the `flake.lock` in `text`, beside the
/// `flake.nix` in `nix`, with everything below them: the inputs of the flake itself, and nested ones
/// (`api/core`) that the filter names.
pub(super) async fn update_flake_lock(
    updater: &Updater<'_>,
    nix: Option<&str>,
    text: &str,
    filter: &str,
) -> anyhow::Result<UpdatedLock> {
    let mut text = text.to_owned();
    let read = text.clone();
    let tree = flake_lock::background(move || LockTree::parse(&read)).await;
    let mut tree = tree.context("invalid flake.lock")?;
    let overrides = overrides(nix).await;
    let filter = InputFilter::parse(filter);
    let direct = tree.roots().filter(|name| filter.matches(name, None));
    let mut paths: Vec<Vec<String>> = direct.map(|name| vec![name.clone()]).collect();
    paths.extend(
        (filter.names.iter())
            .filter(|name| name.contains('/'))
            .map(|name| name.split('/').map(str::to_owned).collect())
            .filter(|path: &Vec<String>| tree.input(path).is_ok()),
    );
    let mut progress = Progress::start(&mut paths);
    for path in paths {
        let name = path.join("/");
        if progress.is_over(&name) {
            continue;
        }
        let update = update_flake_input(updater, &tree, &path, overrides.as_ref()).await;
        if let Some(updated) = progress.add(&name, update) {
            (tree, text) = updated;
        }
    }
    Ok(progress.finish("flake.lock", text))
}

/// Updates the input at `path` of `tree` to the newest commit of its reference, and gives the whole
/// file after that.
async fn update_flake_input(
    updater: &Updater<'_>,
    tree: &LockTree,
    path: &[String],
    overrides: Option<&Declarations>,
) -> anyhow::Result<Update<(LockTree, String)>> {
    let input = tree.input(path)?;
    let original = |name: &str| input.original.get(name).and_then(JsonValue::as_str);
    if original("rev").is_some() {
        return skipped("pinned rev");
    }
    let old_rev = input.locked.get("rev").and_then(JsonValue::as_str);
    let old_rev = old_rev.unwrap_or_default();
    let (next, new_rev, source) = match original("type").unwrap_or_default() {
        "git" => {
            let state = updater.state;
            let url = original("url").unwrap_or_default();
            let Some(project) = match_shelter_git_url(url, &state.auth_runtime.origin) else {
                return skipped("external git");
            };
            let Some(target) = updater.target(&project).await? else {
                return skipped(NOT_AVAILABLE);
            };
            let newest = newest_commit(&target, original("ref")).await?;
            if newest.hex() == old_rev {
                return Ok(Update::Current);
            }
            let commit = ShelterCommit::at(&target, newest).await?;
            let mut next = tree.clone();
            let locked = commit.lock(state, &mut next, path, overrides, None);
            locked.await?;
            (next, commit.meta.rev, format!("shelter:{project}"))
        }
        "github" => {
            let (Some(owner), Some(repo)) = (original("owner"), original("repo")) else {
                return skipped("no repository");
            };
            if original("host").is_some_and(|host| host != "github.com") {
                return skipped("GitHub Enterprise");
            }
            let newest = updater.newest_on_github(owner, repo, original("ref"), old_rev);
            let Some((commit, flakes)) = newest.await? else {
                return Ok(Update::Current);
            };
            let mut locked = input.original.clone();
            locked.remove("ref");
            set_locked(&mut locked, &commit);
            let flake = if input.flake {
                let dir = original("dir").unwrap_or_default();
                Some(FlakeSource::load(&FlakeFiles::Known(&flakes), dir).await?)
            } else {
                None
            };
            let mut next = tree.clone();
            next.relock(path, locked, flake.as_ref(), overrides)?;
            (next, commit.rev, format!("github:{owner}/{repo}"))
        }
        // Which commit it is depends on the registry of the person who updates it.
        "indirect" => return skipped("a registry input; give it a URL in flake.nix"),
        kind => return skipped(kind),
    };
    let summary = UpdatedInputSummary {
        name: path.join("/"),
        old_rev: old_rev.to_owned(),
        new_rev,
        source,
    };
    // An update that the rest of the file can't have fails here, and the input stays as it is.
    let written = flake_lock::background(move || {
        let text = next.text()?;
        Ok((LockTree::parse(&text)?, text))
    });
    Ok(Update::Done(summary, written.await?))
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;

    use super::super::fixtures::{NIX, NewCommits, pinning, push, row, tack_lock, updater};
    use super::super::github::ResolvedCommit;
    use super::super::shelter_commit::kept_rev_count;
    use super::super::source_tree::FetchedSource;
    use super::*;
    use crate::tests::create_project;
    use crate::tests::fixture::ProjectFixture;

    #[tokio::test]
    async fn updates_flake_lock_and_respects_pinned_rev_and_filter() {
        let lock = r#"{
  "nodes": {
    "nixpkgs": {
      "locked": {
        "lastModified": 1700000000,
        "narHash": "sha256-oldoldoldoldoldoldoldoldoldoldoldoldoldoldo=",
        "owner": "NixOS",
        "repo": "nixpkgs",
        "rev": "1111111111111111111111111111111111111111",
        "type": "github"
      },
      "original": { "owner": "NixOS", "ref": "nixpkgs-unstable", "repo": "nixpkgs", "type": "github" }
    },
    "pinned": {
      "locked": {
        "lastModified": 1700000000,
        "narHash": "sha256-pinpinpinpinpinpinpinpinpinpinpinpinpinpinp=",
        "owner": "acme",
        "repo": "pinned",
        "rev": "2222222222222222222222222222222222222222",
        "type": "github"
      },
      "original": { "owner": "acme", "repo": "pinned", "rev": "2222222222222222222222222222222222222222", "type": "github" }
    },
    "root": {
      "inputs": { "nixpkgs": "nixpkgs", "pinned": "pinned" }
    }
  },
  "root": "root",
  "version": 7
}"#;
        // What the updated input brings.
        let dependency = r#"{
  "nodes": {
    "lib": {
      "locked": { "owner": "o", "repo": "lib", "rev": "3333333333333333333333333333333333333333", "type": "github" },
      "original": { "owner": "o", "repo": "lib", "type": "github" }
    },
    "root": { "inputs": { "lib": "lib" } }
  },
  "root": "root",
  "version": 7
}"#;
        let new_rev = "4".repeat(40);
        let resolver = NewCommits {
            flakes: [
                (
                    "flake.nix",
                    "{ inputs.lib.url = \"github:o/lib\"; outputs = _: { }; }",
                ),
                ("flake.lock", dependency),
            ]
            .map(|(name, text)| (name.to_owned(), text.to_owned()))
            .into(),
            ..NewCommits::new("4")
        };
        let f = ProjectFixture::new("alice/pinned").await;
        let project = row(&f, "alice/pinned").await;
        let updater = updater(&f, &project, &resolver);
        let done = update_flake_lock(&updater, None, lock, "").await.unwrap();
        let UpdatedLock {
            text: out,
            updated,
            skipped,
            ..
        } = done;
        assert_eq!(updated.len(), 1);
        assert_eq!(updated[0].name, "nixpkgs");
        assert_eq!(updated[0].new_rev, new_rev);
        assert!(skipped.iter().any(|s| s.contains("pinned")));
        let parsed: JsonValue = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["nodes"]["nixpkgs"]["locked"]["rev"], new_rev);
        assert_eq!(
            parsed["nodes"]["nixpkgs"]["locked"]["narHash"],
            "sha256-of-NixOS/nixpkgs"
        );
        assert_eq!(parsed["nodes"]["nixpkgs"]["inputs"]["lib"], "lib");
        assert_eq!(
            parsed["nodes"]["lib"]["locked"]["rev"],
            "3333333333333333333333333333333333333333"
        );
        assert_eq!(
            parsed["nodes"]["pinned"]["locked"]["rev"],
            "2222222222222222222222222222222222222222"
        );
    }

    #[tokio::test]
    async fn flake_lock_updates_follow_shelter_projects_that_the_project_may_use() {
        let f = ProjectFixture::new("alice/web").await;
        create_project(&f.app, "alice/api").await;
        crate::tests::set_owner(&f.state, "alice/api", &f.alice).await;
        let c1 = push(&f, "alice/api", (1, None), &[("flake.nix", NIX)], "main").await;
        let files = [("flake.nix", NIX), ("a", "")];
        let c2 = push(&f, "alice/api", (2, Some(&c1)), &files, "main").await;

        let origin = f.state.auth_runtime.origin.clone();
        let lock = pinning(&origin, "alice/api", &hex::encode(&c1));
        let web = row(&f, "alice/web").await;
        let resolver = NewCommits::default();
        let updater = updater(&f, &web, &resolver);
        let run = async |lock: &str| {
            update_flake_lock(&updater, Some(NIX), lock, "")
                .await
                .unwrap()
        };
        let done = run(&lock).await;
        assert_eq!(done.updated.len(), 1, "{:?}", done.skipped);
        assert_eq!(done.updated[0].new_rev, hex::encode(&c2));
        assert_eq!(done.updated[0].source, "shelter:alice/api");
        let parsed: JsonValue = serde_json::from_str(&done.text).unwrap();
        let locked = &parsed["nodes"]["api"]["locked"];
        assert_eq!(locked["revCount"], 2);
        assert_eq!(locked["ref"], "refs/heads/main");
        assert_eq!(locked["lastModified"], crate::tests::objects::COMMIT_TIME);
        // The count is kept for the next time.
        let api = row(&f, "alice/api").await;
        assert_eq!(kept_rev_count(&api.id, &hex::encode(&c2)), Some(2));

        // Without a grant, a private project looks like one that doesn't exist, even for its owner.
        let mut private = sea_orm::IntoActiveModel::into_active_model(api.clone());
        private.visibility = sea_orm::Set(crate::server::enums::ProjectVisibility::Private);
        sea_orm::ActiveModelTrait::update(private, &f.state.db)
            .await
            .unwrap();
        let refused = run(&lock).await;
        let missing = run(&pinning(&origin, "alice/nope", &hex::encode(&c1))).await;
        assert_eq!(refused.updated, []);
        assert_eq!(refused.text, lock);
        assert_eq!(refused.skipped, missing.skipped);
        ci_shelter_pins::grant_input_access(&f.state, &api.id, &web.id, &f.alice.user.id)
            .await
            .unwrap();
        assert_eq!(run(&lock).await.updated.len(), 1);
    }

    /// Knows every repository, and counts how often it is asked.
    #[derive(Default)]
    struct CountingResolver(std::sync::atomic::AtomicUsize);

    #[async_trait]
    impl UpstreamResolver for CountingResolver {
        async fn resolve_github(
            &self,
            _: &str,
            _: &str,
            _: Option<&str>,
        ) -> anyhow::Result<ResolvedCommit> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(ResolvedCommit {
                rev: "1".repeat(40),
                last_modified: 1,
            })
        }

        async fn fetch_github(&self, _: &str, _: &str, _: &str) -> anyhow::Result<FetchedSource> {
            bail!("nothing changed")
        }
    }

    #[tokio::test]
    async fn a_tack_lock_with_many_inputs_is_checked_in_part() {
        let f = ProjectFixture::new("alice/tack-many").await;
        let rev = "1".repeat(40);
        let count = 20_000;
        let entries: Vec<String> = (0..count)
            .map(|at| {
                format!(r#""a{at}":{{"type":"github","owner":"o","repo":"r","rev":"{rev}"}}"#)
            })
            .collect();
        let lock = format!("{{{}}}", entries.join(","));
        // Each URL would expand to 8 kB.
        let inputs: String = (0..count)
            .map(|at| format!("[inputs.a{at}]\nurl = \"s:o\"\n"))
            .collect();
        let toml = format!(
            "[shorturls]\ns = \"github:o/r/{}{{path}}\"\n{inputs}",
            "x".repeat(8_000)
        );
        let resolver = CountingResolver::default();
        let project = row(&f, "alice/tack-many").await;
        let updater = updater(&f, &project, &resolver);
        let started = std::time::Instant::now();
        let done = update_tack_lock(&updater, &lock, &toml, "").await.unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(resolver.0.into_inner(), MAX_CHECKED_PER_RUN);
        let more = count - MAX_CHECKED_PER_RUN;
        assert_eq!(done.skipped, [format!("{more} more (run limit)")]);
        assert_eq!(done.updated, []);
    }

    #[tokio::test]
    async fn pins_that_only_tack_moves_stay_and_are_named() {
        let f = ProjectFixture::new("alice/tack-held").await;
        let project = row(&f, "alice/tack-held").await;
        let resolver = NewCommits::new("2");
        let updater = updater(&f, &project, &resolver);
        let toml = r#"
[signers]
alice = "ssh-ed25519 AAAA"
[groups.trusted]
signers = ["alice"]
[inputs.free]
url = "github:o/free"
[inputs.signed]
url = "github:o/signed"
signers = ["alice"]
[inputs.trusted.grouped]
url = "github:o/grouped"
[inputs.frozen]
url = "github:o/frozen"
frozen = true
[inputs.tagged]
url = "github:o/tagged"
tag = "v{version}"
[inputs.patched]
url = "github:o/patched"
patches = ["fix.patch"]
[inputs.once-patched]
url = "github:o/once-patched"
[inputs.moved]
url = "github:other/moved"
[inputs.exact]
url = "github:o/exact?rev=1111111111111111111111111111111111111111"
"#;
        let none = || serde_json::json!({});
        let lock = tack_lock(&[
            (
                "free",
                serde_json::json!({ "signedBy": { "signer": "bob" }, "archive": { "hash": "x" } }),
            ),
            ("signed", none()),
            ("grouped", none()),
            ("frozen", none()),
            ("tagged", serde_json::json!({ "tag": "v1", "version": "1" })),
            ("patched", none()),
            ("once-patched", serde_json::json!({ "patched": {} })),
            ("moved", none()),
            ("exact", none()),
            ("stale", none()),
        ]);
        let run = async |toml: &str| update_tack_lock(&updater, &lock, toml, "").await;
        let done = run(toml).await.unwrap();
        let names: Vec<_> = done.updated.iter().map(|input| &*input.name).collect();
        assert_eq!(names, ["free"]);
        assert_eq!(done.failed, Vec::<String>::new());
        for held in [
            "signed (needs a signature of alice",
            "grouped (needs a signature of alice",
            "frozen (frozen)",
            "tagged (follows the tags",
            "patched (has patches)",
            "once-patched (has patches)",
            "moved (its URL changed",
            "exact (pinned rev)",
            "stale (not declared",
        ] {
            let named = done.skipped.iter().any(|skipped| skipped.starts_with(held));
            assert!(named, "{held}: {:?}", done.skipped);
        }
        let (old, new): (JsonValue, JsonValue) = (
            serde_json::from_str(&lock).unwrap(),
            serde_json::from_str(&done.text).unwrap(),
        );
        for (name, pin) in old.as_object().unwrap() {
            assert_eq!(*pin == new[name], name != "free", "{name}");
        }
        // Nothing of the old commit stays.
        assert!(new["free"].get("signedBy").is_none() && new["free"].get("archive").is_none());

        // Tack refuses this one, and the signers of the input aren't known.
        let broken = toml.replace("signers = [\"alice\"]", "signers = \"alice\"");
        let error = run(&broken).await.err().unwrap().to_string();
        assert!(error.contains("must be an array"), "{error}");
    }
}
