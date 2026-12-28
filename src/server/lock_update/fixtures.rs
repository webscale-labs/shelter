//! What the tests of this directory share.
#![cfg(test)]

use std::collections::BTreeMap;

use anyhow::ensure;
use async_trait::async_trait;
use bytes::Bytes;
use serde_json::{Map as JsonMap, Value as JsonValue};

use super::github::{ResolvedCommit, UpstreamResolver};
use super::inputs::Updater;
use super::source_tree::FetchedSource;
use crate::server::entities::project;
use crate::server::projects;
use crate::tests::fixture::ProjectFixture;
use crate::tests::objects::Objects;
use crate::tests::update;

pub(super) const NIX: &str = "{ outputs = _: { }; }\n";

/// Knows a new commit of every GitHub repository but `o/gone`.
#[derive(Default)]
pub(super) struct NewCommits {
    pub rev: String,
    /// The flakes in each of them.
    pub flakes: BTreeMap<String, String>,
}

impl NewCommits {
    /// The commits have an ID of this digit.
    pub(super) fn new(digit: &str) -> Self {
        Self {
            rev: digit.repeat(40),
            ..Self::default()
        }
    }
}

#[async_trait]
impl UpstreamResolver for NewCommits {
    async fn resolve_github(
        &self,
        _: &str,
        repo: &str,
        _: Option<&str>,
    ) -> anyhow::Result<ResolvedCommit> {
        ensure!(repo != "gone", "GitHub API returned 502 Bad Gateway");
        Ok(ResolvedCommit {
            rev: self.rev.clone(),
            last_modified: 2,
        })
    }

    async fn fetch_github(
        &self,
        owner: &str,
        repo: &str,
        rev: &str,
    ) -> anyhow::Result<FetchedSource> {
        ensure!(rev == self.rev, "{owner}/{repo} has no commit {rev}");
        Ok(FetchedSource {
            nar_hash: format!("sha256-of-{owner}/{repo}"),
            flakes: self.flakes.clone(),
        })
    }
}

/// Alice updates the inputs of `project`.
pub(super) fn updater<'a>(
    f: &'a ProjectFixture,
    project: &'a project::Model,
    resolver: &'a dyn UpstreamResolver,
) -> Updater<'a> {
    Updater {
        state: &f.state,
        actor: &f.alice.user.id,
        consumer: &project.id,
        resolver,
    }
}

pub(super) async fn row(f: &ProjectFixture, path: &str) -> project::Model {
    let row = projects::find_by_path(&f.state.db, path).await;
    row.unwrap().unwrap()
}

/// A `flake.lock` with the input `api` at the commit `rev` of the project at `path`.
pub(super) fn pinning(origin: &str, path: &str, rev: &str) -> String {
    let json = serde_json::json!({
        "version": 7,
        "root": "root",
        "nodes": {
            "root": { "inputs": { "api": "api" } },
            "api": {
                "locked": {
                    "type": "git", "url": format!("{origin}/{path}.git"), "rev": rev,
                    "ref": "refs/heads/main", "revCount": 1, "lastModified": 1,
                    "narHash": "sha256-5AIVFLRcx8YAwbFTVPTs7YhwJH7JyHfAQsvXmpovcXI=",
                },
                "original": { "type": "git", "url": format!("{origin}/{path}.git") },
            },
        },
    });
    json.to_string()
}

/// Pushes a commit of `files` on `parent` to `bookmark` of the project at `path` as Alice. Trunk
/// has the parent before.
pub(super) async fn push(
    f: &ProjectFixture,
    path: &str,
    (seed, parent): (u8, Option<&Bytes>),
    files: &[(&str, &str)],
    bookmark: &str,
) -> Bytes {
    let mut objects = Objects::new();
    let parents: Vec<&Bytes> = parent.into_iter().collect();
    let commit = objects.commit_files(seed, &parents, "c", files);
    let old = parent.filter(|_| bookmark == "main");
    let request =
        crate::tests::push_request(objects.finish(), vec![update(bookmark, old, Some(&commit))]);
    let uri = format!("{}/push", crate::tests::project_uri(path));
    let body = prost::Message::encode_to_vec(&request);
    let reply = crate::tests::send_as(&f.app, "POST", &uri, Some(&f.alice.bearer()), body).await;
    let response: shelter_proto::pb::PushResponse = prost::Message::decode(reply.body).unwrap();
    assert!(response.accepted, "{response:?}");
    commit
}

/// A Tack lock file with a GitHub input `o/<name>` for each of `pins`, with these fields too.
pub(super) fn tack_lock(pins: &[(&str, JsonValue)]) -> String {
    let mut lock = JsonMap::new();
    for (name, more) in pins {
        let mut pin = serde_json::json!({
            "type": "github", "owner": "o", "repo": name, "rev": "1".repeat(40),
            "narHash": "sha256-old", "lastModified": 1,
        });
        let fields = more.as_object().unwrap().clone();
        pin.as_object_mut().unwrap().extend(fields);
        lock.insert((*name).to_owned(), pin);
    }
    JsonValue::Object(lock).to_string()
}

/// Pushes a commit with `.tack` on `parent` to the trunk of `f`.
pub(super) async fn push_tack(
    f: &ProjectFixture,
    (seed, parent): (u8, Option<&Bytes>),
    toml: &str,
    lock: &str,
) -> Bytes {
    let mut objects = Objects::new();
    let files = [
        ("pins.lock.json", lock.as_bytes()),
        ("pins.toml", toml.as_bytes()),
    ];
    let dir = objects.tree(&files);
    let root = objects.tree_entries(&[("40000", ".tack", &dir)]);
    let parents: Vec<&Bytes> = parent.into_iter().collect();
    let commit = objects.commit(seed, &parents, &root, "tack");
    f.push(objects, vec![update("main", parent, Some(&commit))])
        .await;
    commit
}
