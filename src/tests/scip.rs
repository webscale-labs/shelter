//! Code intelligence, from the protobuf an indexer makes to the answers of the API.

use bytes::Bytes;
use prost::Message as _;
use sea_orm::ActiveValue::Set;
use serde_json::Value;
use shelter_proto::runner::{
    BuildPlan, ClaimedJob, CompleteRequest, PlanRequest, PollRequest, RunnerJobKind,
    RunnerJobStatus, ScipBuild,
};
use treat::axum::body::{Body, to_bytes};
use treat::axum::http::{HeaderMap, StatusCode, header};
use treat::axum::response::IntoResponse;

use super::TestUser;
use super::fixture::ProjectFixture;
use super::objects::Objects;
use super::update;
use crate::server::ci_runner_api;
use crate::server::ci_runner_files;
use crate::server::ci_runners;
use crate::server::enums::ProjectVisibility;
use crate::server::project_data::ProjectFiles;
use crate::server::projects;
use crate::server::proposals::{indexer, rows};
use crate::server::scip_index::{self, ScipResult};
use crate::server::storage::ProjectPath;
use crate::server::typeid::ProjectId;

const VERIFY: &str = "rust-analyzer cargo alice-api 0.1.0 auth/verify().";
const HASH: &str = "sha256-5AIVFLRcx8YAwbFTVPTs7YhwJH7JyHfAQsvXmpovcXI=";

/// The part of SCIP's protobuf that tests write.
#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct IndexProto {
    #[prost(message, repeated, tag = "2")]
    pub documents: Vec<DocumentProto>,
    #[prost(message, repeated, tag = "3")]
    pub external_symbols: Vec<SymbolProto>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct DocumentProto {
    #[prost(string, tag = "1")]
    pub relative_path: String,
    #[prost(message, repeated, tag = "2")]
    pub occurrences: Vec<OccurrenceProto>,
    #[prost(message, repeated, tag = "3")]
    pub symbols: Vec<SymbolProto>,
    #[prost(int32, tag = "6")]
    pub position_encoding: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct OccurrenceProto {
    #[prost(int32, repeated, tag = "1")]
    pub range: Vec<i32>,
    #[prost(string, tag = "2")]
    pub symbol: String,
    #[prost(int32, tag = "3")]
    pub symbol_roles: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct SymbolProto {
    #[prost(string, tag = "1")]
    pub symbol: String,
    #[prost(string, repeated, tag = "3")]
    pub documentation: Vec<String>,
}

/// A document with `(line, start, end, symbol, definition)` occurrences. Columns count UTF-8 bytes.
pub(crate) fn document(path: &str, occurrences: &[(i32, i32, i32, &str, bool)]) -> DocumentProto {
    DocumentProto {
        relative_path: path.into(),
        occurrences: occurrences
            .iter()
            .map(|(line, start, end, symbol, definition)| OccurrenceProto {
                range: vec![*line, *start, *end],
                symbol: (*symbol).into(),
                symbol_roles: i32::from(*definition),
            })
            .collect(),
        symbols: occurrences
            .iter()
            .filter(|occurrence| occurrence.4)
            .map(|occurrence| SymbolProto {
                symbol: occurrence.3.into(),
                documentation: vec![format!("Documents {}.", occurrence.3)],
            })
            .collect(),
        position_encoding: 1,
    }
}

pub(crate) fn index(documents: Vec<DocumentProto>) -> IndexProto {
    IndexProto {
        documents,
        external_symbols: Vec::new(),
    }
}

/// Ingests `index` as the output `scip.x86_64-linux.main` of `commit`, as a trunk job does.
async fn ingest(f: &ProjectFixture, project: &ProjectId, commit: &str, index: &IndexProto) {
    let dir = shelter_testing::temp_dir();
    let file = dir.path().join("index.scip");
    std::fs::write(&file, index.encode_to_vec()).unwrap();
    let log = scip_index::ingest(
        &f.state,
        project,
        commit,
        "x86_64-linux",
        vec![built(Ok(file))],
    )
    .await;
    assert!(log.contains("indexed"), "{log}");
}

fn built(index: Result<std::path::PathBuf, String>) -> ScipResult {
    ScipResult {
        build: ScipBuild {
            name: "main".into(),
            derivation: String::new(),
            indexer: None,
        },
        index,
    }
}

impl ProjectFixture {
    async fn id_of(&self, path: &str) -> ProjectId {
        let path = ProjectPath::parse(path).unwrap();
        rows::project_id(&self.state.registry.get(&path).await.unwrap())
    }

    /// Creates the project `path` of alice's.
    async fn add(&self, path: &str) -> ProjectId {
        super::create_project(&self.app, path).await;
        super::set_owner(&self.state, path, &self.alice.user).await;
        self.id_of(path).await
    }

    /// Pushes commits to `main` of `path`, which was at `before`.
    async fn push_to(&self, path: &str, objects: Objects, before: Option<&Bytes>, tip: &Bytes) {
        let request =
            super::push_request(objects.finish(), vec![update("main", before, Some(tip))]);
        let uri = format!("{}/push", super::project_uri(path));
        let token = self.alice.bearer();
        let reply = super::send_as(
            &self.app,
            "POST",
            &uri,
            Some(&token),
            request.encode_to_vec(),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK);
        let answer = shelter_proto::pb::PushResponse::decode(reply.body).unwrap();
        assert!(answer.accepted, "{answer:?}");
    }

    /// Indexes the operation log again, now queueing the jobs of its pushes.
    async fn index_with_ci(&self) {
        treat::assets::sqlx::query("UPDATE projects SET proposals_op_seq = 0")
            .execute(self.store.storage.pool())
            .await
            .unwrap();
        let project = self.project().await;
        indexer::index_project_with_automation(&self.state, &project, None, true)
            .await
            .unwrap();
    }

    async fn scip(
        &self,
        caller: &TestUser,
        path: &str,
        lookup: &str,
        query: &[(&str, &str)],
    ) -> (StatusCode, Value) {
        let resource = format!("scip/{lookup}");
        let reply = super::rest(&self.app, caller, "GET", path, &resource, query, None).await;
        (reply.status, reply.json())
    }

    /// `(project, commit, file, line)` of each definition that `caller` gets.
    async fn definitions(
        &self,
        caller: &TestUser,
        path: &str,
        commit: &str,
        symbol: &str,
        file: &str,
    ) -> Vec<(String, String, String, i64)> {
        let query = [("commit", commit), ("symbol", symbol), ("path", file)];
        let (status, answer) = self.scip(caller, path, "definition", &query).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        links(&answer["definitions"])
    }
}

fn links(list: &Value) -> Vec<(String, String, String, i64)> {
    let text = |link: &Value, name: &str| link[name].as_str().unwrap().to_owned();
    list.as_array()
        .unwrap()
        .iter()
        .map(|link| {
            let line = link["startLine"].as_i64().unwrap();
            (
                text(link, "projectPath"),
                text(link, "commitId"),
                text(link, "relativePath"),
                line,
            )
        })
        .collect()
}

fn lock(f: &ProjectFixture, pins: &[(&str, &str)]) -> String {
    let origin = f.state.auth_runtime.origin.trim_end_matches('/');
    let mut nodes = serde_json::json!({ "root": { "inputs": {} } });
    for (n, (path, rev)) in pins.iter().enumerate() {
        let name = format!("input{n}");
        nodes["root"]["inputs"][&name] = name.clone().into();
        nodes[&name] = serde_json::json!({
            "locked": { "type": "git", "url": format!("{origin}/{path}.git"), "rev": rev, "narHash": HASH },
        });
    }
    serde_json::json!({ "version": 7, "root": "root", "nodes": nodes }).to_string()
}

/// `alice/web` uses `verify` of `alice/api`, which it pins at a commit with a newer one on top.
struct Pinned {
    f: ProjectFixture,
    api: ProjectId,
    pinned: String,
    newest: String,
    commit: String,
}

impl Pinned {
    async fn new() -> Self {
        let f = ProjectFixture::new("alice/web").await;
        let api = f.add("alice/api").await;
        let mut objects = Objects::new();
        let first = objects.commit_files(1, &[], "one", &[("lib.rs", "pub fn verify() {}\n")]);
        let second = objects.commit_files(
            2,
            &[&first],
            "two",
            &[("lib.rs", "// Moved.\n\npub fn verify() {}\n")],
        );
        f.push_to("alice/api", objects, None, &second).await;
        let (pinned, newest) = (hex::encode(&first), hex::encode(&second));

        let mut objects = Objects::new();
        let lock = lock(&f, &[("alice/api", &pinned)]);
        let files = [
            ("flake.lock", lock.as_str()),
            ("main.rs", "fn main() { verify() }\n"),
        ];
        let commit = objects.commit_files(3, &[], "web", &files);
        f.push_to("alice/web", objects, None, &commit).await;
        let web = f.id_of("alice/web").await;
        let commit = hex::encode(commit);
        ingest(
            &f,
            &web,
            &commit,
            &index(vec![document("main.rs", &[(0, 12, 18, VERIFY, false)])]),
        )
        .await;
        Self {
            f,
            api,
            pinned,
            newest,
            commit,
        }
    }

    async fn definitions(&self, caller: &TestUser) -> Vec<(String, String, String, i64)> {
        self.f
            .definitions(caller, "alice/web", &self.commit, VERIFY, "main.rs")
            .await
    }

    async fn index_api(&self, commit: &str, line: i32) {
        let lib = document("lib.rs", &[(line, 7, 13, VERIFY, true)]);
        ingest(&self.f, &self.api, commit, &index(vec![lib])).await;
    }
}

#[tokio::test]
async fn a_definition_in_a_pinned_project_is_the_one_of_the_pinned_commit() {
    let p = Pinned::new().await;
    // An index of a newer commit alone doesn't say where the pinned one has it.
    p.index_api(&p.newest, 2).await;
    assert!(p.definitions(&p.f.alice).await.is_empty());

    p.index_api(&p.pinned, 0).await;
    let expected = (
        "alice/api".to_owned(),
        p.pinned.clone(),
        "lib.rs".to_owned(),
        0,
    );
    assert_eq!(p.definitions(&p.f.alice).await, [expected]);
    let query = [("commit", p.commit.as_str()), ("symbol", VERIFY)];
    let (_, answer) =
        p.f.scip(&p.f.alice, "alice/web", "definition", &query)
            .await;
    assert_eq!(answer["documentation"], format!("Documents {VERIFY}."));
    assert_eq!(answer["definitions"][0]["pinned"], true);
}

#[tokio::test]
async fn a_private_definition_is_only_for_those_who_can_read_it() {
    let p = Pinned::new().await;
    p.index_api(&p.pinned, 0).await;
    // A project that does not pin it gets there by the name of the package.
    let free = p.f.add("alice/free").await;
    let mut objects = Objects::new();
    let commit = objects.commit_files(4, &[], "free", &[("main.rs", "verify()\n")]);
    p.f.push_to("alice/free", objects, None, &commit).await;
    let commit = hex::encode(&commit);
    let main = document("main.rs", &[(0, 0, 6, VERIFY, false)]);
    ingest(&p.f, &free, &commit, &index(vec![main])).await;
    let by_name = async |caller: &TestUser| {
        let found =
            p.f.definitions(caller, "alice/free", &commit, VERIFY, "main.rs");
        found.await.len()
    };
    for caller in [&p.f.alice, &p.f.bob] {
        assert_eq!(
            (p.definitions(caller).await.len(), by_name(caller).await),
            (1, 1)
        );
    }
    let mut row = super::project_row(&p.f.state, "alice/api").await;
    row.visibility = Set(ProjectVisibility::Private);
    sea_orm::ActiveModelTrait::update(row, &p.f.state.db)
        .await
        .unwrap();

    assert_eq!(
        (p.definitions(&p.f.bob).await.len(), by_name(&p.f.bob).await),
        (0, 0)
    );
    assert_eq!(
        (
            p.definitions(&p.f.alice).await.len(),
            by_name(&p.f.alice).await
        ),
        (1, 1)
    );
    // The build that made the index of `alice/web` saw the private project.
    let query = [("commit", p.commit.as_str()), ("path", "main.rs")];
    let (_, answer) = p.f.scip(&p.f.bob, "alice/web", "occurrences", &query).await;
    assert_eq!(answer, Value::Null);
    let query = [("commit", p.pinned.as_str()), ("path", "lib.rs")];
    let (status, _) = p.f.scip(&p.f.bob, "alice/api", "occurrences", &query).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Neither does the name of a package say so.
    for caller in [&p.f.alice, &p.f.bob] {
        let (_, status) = p.f.scip(caller, "alice/web", "status", &[]).await;
        assert_eq!(status["packageMappings"], serde_json::json!([]), "{status}");
    }
}

#[tokio::test]
async fn the_first_project_with_a_package_keeps_it_and_an_override_wins() {
    let p = Pinned::new().await;
    p.index_api(&p.newest, 2).await;
    // A project that pins neither, and one that claims the same package later.
    let copy = p.f.add("alice/copy").await;
    let mut objects = Objects::new();
    let commit = objects.commit_files(4, &[], "copy", &[("lib.rs", "pub fn verify() {}\n")]);
    p.f.push_to("alice/copy", objects, None, &commit).await;
    let copied = hex::encode(&commit);
    let lib = document("lib.rs", &[(0, 7, 13, VERIFY, true)]);
    ingest(&p.f, &copy, &copied, &index(vec![lib])).await;

    let other = p.f.add("alice/other").await;
    let mut objects = Objects::new();
    // A lock file that no job can use pins nothing.
    let files = [("main.rs", "verify()\n"), ("flake.lock", "{")];
    let commit = objects.commit_files(5, &[], "other", &files);
    p.f.push_to("alice/other", objects, None, &commit).await;
    let commit = hex::encode(&commit);
    // Another version of the package: what matters is its name.
    let used = VERIFY.replace("0.1.0", "0.2.0");
    ingest(
        &p.f,
        &other,
        &commit,
        &index(vec![document("main.rs", &[(0, 0, 6, &used, false)])]),
    )
    .await;
    let find = async || {
        p.f.definitions(&p.f.alice, "alice/other", &commit, &used, "main.rs")
            .await
    };
    let owned = (
        "alice/api".to_owned(),
        p.newest.clone(),
        "lib.rs".to_owned(),
        2,
    );
    assert_eq!(find().await, std::slice::from_ref(&owned));

    treat::assets::sqlx::query(
        "INSERT INTO shelter_scip_packages
             (project_id, manager, package_name, target_project_id)
         VALUES (?, 'cargo', 'alice-api', ?)",
    )
    .bind(other.as_str())
    .bind(copy.as_str())
    .execute(p.f.store.storage.pool())
    .await
    .unwrap();
    let chosen = ("alice/copy".to_owned(), copied, "lib.rs".to_owned(), 0);
    assert_eq!(find().await, [chosen]);
    // Who may not read the project that an override names still sees that there is one.
    let row = projects::find_by_path(&p.f.state.db, "alice/other").await;
    let row = row.unwrap().unwrap();
    let overrides = async |viewer: &TestUser| {
        let view = scip_index::project_status(&p.f.state, &viewer.id, &row);
        let mappings = view.await.unwrap().package_mappings.into_iter();
        mappings
            .filter(|mapping| mapping.is_override)
            .map(|mapping| mapping.target_project_path)
            .collect::<Vec<_>>()
    };
    let mut target = super::project_row(&p.f.state, "alice/copy").await;
    target.visibility = Set(ProjectVisibility::Private);
    sea_orm::ActiveModelTrait::update(target, &p.f.state.db)
        .await
        .unwrap();
    assert_eq!(overrides(&p.f.alice).await, [Some("alice/copy".to_owned())]);
    assert_eq!(overrides(&p.f.bob).await, [None]);
    scip_index::remove_override(&p.f.state, &other, "cargo", "alice-api")
        .await
        .unwrap();
    assert_eq!(overrides(&p.f.alice).await, []);
    assert_eq!(find().await, [owned]);
}

#[tokio::test]
async fn a_commit_without_an_index_uses_its_nearest_ancestors_and_drops_changed_lines() {
    let f = ProjectFixture::new("alice/web").await;
    let web = f.id_of("alice/web").await;
    let (a, b) = ("x cargo web 1 a().", "x cargo web 1 b().");
    let mut objects = Objects::new();
    let text = "fn a() {}\nfn b() { é; a() }\n";
    let old = objects.commit_files(1, &[], "old", &[("lib.rs", "\n\n\nfn a() {}\n")]);
    let base = objects.commit_files(2, &[&old], "base", &[("lib.rs", text)]);
    let between = "// New.\nfn a() {}\nfn b() { é; a() }\n";
    let between = objects.commit_files(3, &[&base], "between", &[("lib.rs", between)]);
    let tip = objects.commit_files(
        4,
        &[&between],
        "tip",
        &[("lib.rs", "fn a() {}\nfn b() {}\n")],
    );
    f.push_to("alice/web", objects, None, &tip).await;
    let [old, base, between, tip] = [old, base, between, tip].map(hex::encode);

    ingest(
        &f,
        &web,
        &old,
        &index(vec![document("lib.rs", &[(3, 3, 4, a, true)])]),
    )
    .await;
    let lib = [
        (0, 3, 4, a, true),
        (1, 3, 4, b, true),
        (1, 13, 14, a, false),
    ];
    ingest(&f, &web, &base, &index(vec![document("lib.rs", &lib)])).await;
    // Made last, but it is not an ancestor of `between`.
    ingest(
        &f,
        &web,
        &tip,
        &index(vec![document("lib.rs", &[(0, 3, 4, a, true)])]),
    )
    .await;

    let query = [("commit", between.as_str()), ("path", "lib.rs")];
    let (_, file) = f.scip(&f.alice, "alice/web", "occurrences", &query).await;
    assert_eq!(file["inheritedFromCommit"], base);
    let spans: Vec<_> = file["occurrences"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| [&o["startLine"], &o["startCol"], &o["endCol"]].map(|n| n.as_i64().unwrap()))
        .collect();
    // `é` has two bytes, but is one unit of the browser.
    assert_eq!(spans, [[1, 3, 4], [2, 3, 4], [2, 12, 13]]);
    let at = |commit: &str, line| {
        (
            "alice/web".to_owned(),
            commit.to_owned(),
            "lib.rs".to_owned(),
            line,
        )
    };
    assert_eq!(
        f.definitions(&f.alice, "alice/web", &between, a, "").await,
        [at(&between, 1)]
    );
    let column = async |commit: &str| {
        let query = [("commit", commit), ("symbol", a)];
        let (_, found) = f.scip(&f.alice, "alice/web", "references", &query).await;
        [
            found["references"][0]["startCol"].clone(),
            found["references"][0]["commitId"].clone(),
        ]
    };
    for commit in [&base, &between] {
        assert_eq!(
            column(commit).await,
            [Value::from(12), commit.as_str().into()]
        );
    }

    // `b` changed at the tip, so without an index there its position is only right at the old commit.
    treat::assets::sqlx::query("DELETE FROM shelter_scip_commits WHERE commit_id = ?")
        .bind(&tip)
        .execute(f.store.storage.pool())
        .await
        .unwrap();
    assert_eq!(
        f.definitions(&f.alice, "alice/web", &tip, a, "").await,
        [at(&tip, 0)]
    );
    assert_eq!(
        f.definitions(&f.alice, "alice/web", &tip, b, "").await,
        [at(&base, 1)]
    );
    assert_eq!(column(&tip).await, [Value::from(12), base.as_str().into()]);
    let query = [("commit", tip.as_str()), ("path", "lib.rs")];
    let (_, file) = f.scip(&f.alice, "alice/web", "occurrences", &query).await;
    assert_eq!(file["occurrences"].as_array().unwrap().len(), 1, "{file}");
}

#[tokio::test]
async fn a_local_symbol_stays_in_its_file() {
    let f = ProjectFixture::new("alice/web").await;
    let web = f.id_of("alice/web").await;
    let mut objects = Objects::new();
    let files = [("a.rs", "let x = 1;\nx\n"), ("b.rs", "\nlet y = 1;\n")];
    let commit = objects.commit_files(1, &[], "web", &files);
    f.push_to("alice/web", objects, None, &commit).await;
    let commit = hex::encode(commit);
    let a = document(
        "a.rs",
        &[(0, 4, 5, "local 0", true), (1, 0, 1, "local 0", false)],
    );
    let b = document("b.rs", &[(1, 4, 5, "local 0", true)]);
    ingest(&f, &web, &commit, &index(vec![a, b])).await;

    for (file, line, uses) in [("a.rs", 0, 1), ("b.rs", 1, 0)] {
        let found = f
            .definitions(&f.alice, "alice/web", &commit, "local 0", file)
            .await;
        assert_eq!(
            found,
            [(
                "alice/web".to_owned(),
                commit.clone(),
                file.to_owned(),
                line
            )]
        );
        let query = [
            ("commit", commit.as_str()),
            ("symbol", "local 0"),
            ("path", file),
        ];
        let (_, answer) = f.scip(&f.alice, "alice/web", "references", &query).await;
        assert_eq!(links(&answer["references"]).len(), uses, "{answer}");
    }
    let query = [("commit", commit.as_str()), ("symbol", "local 0")];
    let (status, _) = f.scip(&f.alice, "alice/web", "definition", &query).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_new_index_replaces_the_old_one_and_a_failed_one_does_not() {
    let f = ProjectFixture::new("alice/web").await;
    let web = f.id_of("alice/web").await;
    let mut objects = Objects::new();
    let commit = objects.commit_files(1, &[], "web", &[("a.rs", "a\nb\n")]);
    f.push_to("alice/web", objects, None, &commit).await;
    let commit = hex::encode(commit);
    let symbol = "x cargo web 1 a().";
    let kept = || {
        std::fs::read_dir(ProjectFiles::ScipIndices.dir(&f.state.data_dir, &web))
            .unwrap()
            .count()
    };
    for line in [0, 1] {
        ingest(
            &f,
            &web,
            &commit,
            &index(vec![document("a.rs", &[(line, 0, 1, symbol, true)])]),
        )
        .await;
        assert_eq!(kept(), 1);
    }
    let junk = f.state.data_dir.join("junk");
    std::fs::write(&junk, b"\x12\xff\xff\xff\x7fx").unwrap();
    for (result, reason) in [
        (Ok(junk), "larger than"),
        (Err("it broke".to_owned()), "it broke"),
    ] {
        let log =
            scip_index::ingest(&f.state, &web, &commit, "x86_64-linux", vec![built(result)]).await;
        assert!(log.contains(reason), "{log}");
        assert_eq!(kept(), 1);
    }
    let found = f
        .definitions(&f.alice, "alice/web", &commit, symbol, "")
        .await;
    assert_eq!(
        found,
        [("alice/web".to_owned(), commit.clone(), "a.rs".to_owned(), 1)]
    );

    // A project without one says why.
    let other = f.add("alice/other").await;
    let mut objects = Objects::new();
    let commit = objects.commit_files(2, &[], "other", &[("a.rs", "a\n")]);
    f.push_to("alice/other", objects, None, &commit).await;
    let commit = hex::encode(commit);
    let log = scip_index::ingest(
        &f.state,
        &other,
        &commit,
        "x86_64-linux",
        vec![built(Err("it broke".into()))],
    );
    log.await;
    let (_, status) = f.scip(&f.alice, "alice/other", "status", &[]).await;
    assert_eq!(status["message"], "scip.x86_64-linux.main: it broke");
    assert_eq!(status["latestCommitId"], Value::Null);
}

/// Polls as a runner with `token`, and gives the job it leases.
async fn claim(f: &ProjectFixture, token: &str) -> ClaimedJob {
    let poll = PollRequest {
        systems: vec!["x86_64-linux".into()],
        labels: Vec::new(),
        image_id: Some("image".into()),
        version: Some("0.1.0".into()),
        active_jobs: 0,
        max_jobs: 1,
        wait_secs: Some(0),
        ..PollRequest::new(Vec::new())
    };
    let reply = ci_runner_api::handle_poll(&f.state, bearer(token), json(&poll)).await;
    read(reply).await
}

fn bearer(token: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let value = format!("Bearer {token}").parse().unwrap();
    headers.insert(header::AUTHORIZATION, value);
    headers
}

fn json(value: &impl serde::Serialize) -> Body {
    Body::from(serde_json::to_vec(value).unwrap())
}

async fn read<T: serde::de::DeserializeOwned>(reply: impl IntoResponse) -> T {
    let reply = reply.into_response();
    let status = reply.status();
    let body = to_bytes(reply.into_body(), 1 << 20).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    serde_json::from_slice(&body).unwrap()
}

/// From a push to a definition: a runner builds the `scip` output that the server asks for.
#[tokio::test]
async fn a_trunk_build_with_a_scip_output_leads_to_definitions() {
    let f = ProjectFixture::new("alice/web").await;
    let server = ci_runners::SERVER;
    let systems = ["x86_64-linux".to_owned()];
    let runner = ci_runners::create_runner(&f.state.db, None, "builder", &systems, &[], 1, server)
        .await
        .unwrap();
    let mut objects = Objects::new();
    let files = [
        ("flake.nix", "{ outputs = _: {}; }"),
        ("lib.rs", "pub fn verify() {}\npub fn all() { verify() }\n"),
    ];
    let commit = objects.commit_files(1, &[], "web", &files);
    f.push_to("alice/web", objects, None, &commit).await;
    let commit = hex::encode(&commit);
    f.index_with_ci().await;

    let job = claim(&f, &runner.token).await;
    assert_eq!(
        (&job.kind, &job.commit_id),
        (&RunnerJobKind::Trunk, &commit)
    );
    let lease = || bearer(&job.lease_token);
    let drv = |name: &str| format!("/nix/store/{}-{name}.drv", "0".repeat(32));
    let output = |name: &str, derivation: Option<String>, error: Option<&str>| {
        serde_json::json!({
            "kind": "scip", "system": "x86_64-linux", "name": name, "derivation": derivation, "error": error,
        })
    };
    let manifest = serde_json::json!({
        "eval_status": "partial",
        "outputs": [
            output("bad", None, Some("does not evaluate")),
            output("go", Some(drv("go")), None),
            output("rust", Some(drv("rust")), None),
        ],
    })
    .to_string();
    let request = PlanRequest {
        manifest_json: manifest.clone(),
    };
    let plan = ci_runner_api::handle_plan(&f.state, lease(), &job.job_id, json(&request)).await;
    let plan: BuildPlan = read(plan).await;
    assert!(plan.packages.is_empty());
    let named = |build: &ScipBuild| (build.name.clone(), build.derivation.clone());
    let builds: Vec<_> = plan.scip.iter().map(named).collect();
    assert_eq!(
        builds,
        [
            ("go".to_owned(), drv("go")),
            ("rust".to_owned(), drv("rust"))
        ]
    );

    let lib = document(
        "lib.rs",
        &[(0, 7, 13, VERIFY, true), (1, 15, 21, VERIFY, false)],
    );
    let bytes = index(vec![lib]).encode_to_vec();
    let sent = ci_runner_files::handle_put_file(
        &f.state,
        lease(),
        &job.job_id,
        "scip",
        "rust",
        Body::from(bytes),
    )
    .await;
    let sent = sent.into_response().status();
    assert!(sent.is_success(), "{sent}");
    let done = CompleteRequest {
        manifest_json: Some(manifest),
        image_id: Some("image".into()),
        scip_errors: [("go".to_owned(), "no indexer".to_owned())].into(),
        ..CompleteRequest::new(RunnerJobStatus::Passed, "built\n")
    };
    let reply = ci_runner_api::handle_complete(&f.state, lease(), &job.job_id, json(&done)).await;
    assert_eq!(reply.into_response().status(), StatusCode::OK);

    let (_, status) = f.scip(&f.alice, "alice/web", "status", &[]).await;
    assert_eq!(status["latestCommitId"], commit, "{status}");
    assert_eq!(status["message"], "scip.x86_64-linux.go: no indexer");
    let found = f
        .definitions(&f.bob, "alice/web", &commit, VERIFY, "lib.rs")
        .await;
    assert_eq!(
        found,
        [(
            "alice/web".to_owned(),
            commit.clone(),
            "lib.rs".to_owned(),
            0
        )]
    );
    let query = [("commit", commit.as_str()), ("symbol", VERIFY)];
    let (_, uses) = f.scip(&f.bob, "alice/web", "references", &query).await;
    assert_eq!(links(&uses["references"]).len(), 1);

    // An index that does not evaluate is an extra, too.
    let outcome: (String, String) =
        treat::assets::sqlx::query_as("SELECT status, log FROM sandbox_jobs WHERE kind = 'trunk'")
            .fetch_one(f.store.storage.pool())
            .await
            .unwrap();
    assert_eq!(outcome.0, "passed");
    assert!(
        outcome.1.contains("no index from scip.x86_64-linux.go"),
        "{}",
        outcome.1
    );
}

/// Two systems build the same commit, and each knows something that the other one does not.
#[tokio::test]
async fn the_index_of_another_system_adds_to_the_one_of_a_commit() {
    let f = ProjectFixture::new("alice/web").await;
    let web = f.id_of("alice/web").await;
    let mut objects = Objects::new();
    let files = [("Cargo.toml", ""), ("a.go", "a\n"), ("b.rs", "b\nb\n")];
    let commit = objects.commit_files(1, &[], "web", &files);
    f.push_to("alice/web", objects, None, &commit).await;
    let commit = hex::encode(commit);
    let (go, rust) = ("x gomod web-go 1 alpha().", "x cargo web 1 beta().");
    let dir = shelter_testing::temp_dir();
    let ingest = async |system: &str, documents: Vec<DocumentProto>, failed: &[&str]| {
        let file = dir.path().join(system);
        std::fs::write(&file, index(documents).encode_to_vec()).unwrap();
        let mut results = vec![built(Ok(file))];
        results.extend(failed.iter().map(|error| built(Err((*error).to_owned()))));
        let log = scip_index::ingest(&f.state, &web, &commit, system, results).await;
        assert!(log.contains("indexed"), "{log}");
    };
    let b = || document("b.rs", &[(0, 0, 1, rust, true), (1, 0, 1, rust, false)]);
    let both = || vec![document("a.go", &[(0, 0, 1, go, true)]), b()];
    ingest("x86_64-linux", both(), &[]).await;
    // The other system finishes last, with less, twice.
    for _ in 0..2 {
        ingest("aarch64-linux", vec![b()], &["no Go here"]).await;
    }
    for (symbol, file) in [(go, "a.go"), (rust, "b.rs")] {
        let found = f
            .definitions(&f.alice, "alice/web", &commit, symbol, file)
            .await;
        let at = ("alice/web".to_owned(), commit.clone(), file.to_owned(), 0);
        assert_eq!(found, [at]);
        let query = [("commit", commit.as_str()), ("path", file)];
        let (_, answer) = f.scip(&f.alice, "alice/web", "occurrences", &query).await;
        assert!(
            !answer["occurrences"].as_array().unwrap().is_empty(),
            "{answer}"
        );
    }
    let query = [("commit", commit.as_str()), ("symbol", rust)];
    let (_, uses) = f.scip(&f.alice, "alice/web", "references", &query).await;
    assert_eq!(links(&uses["references"]).len(), 1);
    let (_, status) = f.scip(&f.alice, "alice/web", "status", &[]).await;
    assert_eq!(status["fileCount"], 2);
    assert_eq!(status["message"], "scip.aarch64-linux.main: no Go here");
    assert_eq!(
        status["packageMappings"].as_array().unwrap().len(),
        2,
        "{status}"
    );
    let project = super::project_row(&f.state, "alice/web").await;
    let project = sea_orm::TryIntoModel::try_into_model(project).unwrap();
    let user = &f.alice.user.id;
    for name in ["alpha", "beta"] {
        let found = scip_index::search_symbols(&f.state, user, &project, name, 9).await;
        assert_eq!(found.unwrap().len(), 1, "{name}");
    }
}

/// A flake that has an index of its own on one system gets none from the dev shell of another one.
#[tokio::test]
async fn a_dev_shell_makes_no_index_for_a_flake_that_does() {
    let f = ProjectFixture::new("alice/web").await;
    let web = f.id_of("alice/web").await;
    let mut objects = Objects::new();
    let commit = objects.commit_files(1, &[], "web", &[("Cargo.toml", "")]);
    f.push_to("alice/web", objects, None, &commit).await;
    let commit = hex::encode(commit);
    let output = |kind: &str, system: &str, name: &str| crate::server::ci_manifest::FlakeOutput {
        kind: kind.into(),
        system: Some(system.into()),
        name: name.into(),
        derivation: Some(format!("/nix/store/{}-{name}.drv", "0".repeat(32))),
        fingerprint: None,
        error: None,
        cached_store_path: None,
        cached_nar_size: None,
        closure_size: None,
        closure_paths: None,
        cache_error: None,
    };
    let (arm, x86) = ("aarch64-linux", "x86_64-linux");
    let shells = [
        output("devShells", arm, "default"),
        output("devShells", x86, "default"),
    ];
    let mut outputs = Vec::from(shells);
    let plan = async |outputs: &[_], system: &str| {
        let builds = scip_index::plan_builds(&f.state, &web, &commit, system, outputs).await;
        builds
            .into_iter()
            .map(|build| build.name)
            .collect::<Vec<_>>()
    };
    assert_eq!(plan(&outputs, arm).await, ["rust-analyzer"]);
    outputs.push(output("scip", x86, "go"));
    assert_eq!(plan(&outputs, x86).await, ["go"]);
    assert!(plan(&outputs, arm).await.is_empty());
    // Without a runner for the other system, nothing else would say why there is no index.
    let (_, status) = f.scip(&f.alice, "alice/web", "status", &[]).await;
    let message = status["message"].as_str().unwrap();
    assert!(message.contains("for x86_64-linux only"), "{message}");
}
