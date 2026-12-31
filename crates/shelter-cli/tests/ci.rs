//! End-to-end tests of `shl ci`, `shl site`, `shl fetch --commit`, and `shl dev` against an in-process mock of
//! the Shelter protocol and its REST API, and a stand-in for `nix`.

mod common;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use common::{Request, Response, Shl, TOKEN};
use prost::Message as _;
use serde_json::{Value, json};
use shelter_proto::ObjectKind;
use shelter_proto::pack::{PackReader, PackWriter};
use shelter_proto::pb;
use shelter_testing::assert_contains;
use tempfile::TempDir;

const PROJECT: &str = "alice/demo";

/// The answers to the polls of a scratch run, the last one again and again: its status and log.
type Polls = &'static [(&'static str, &'static str)];

#[derive(Default)]
struct Server {
    /// Every object received, in order: its kind, ID and payload.
    objects: Vec<(ObjectKind, Vec<u8>, Vec<u8>)>,
    packs: Vec<String>,
    /// Forgets the packs named by the next scratch run.
    lose_packs: bool,
    /// The bodies of the scratch runs that were asked for.
    runs: Vec<Value>,
    polls: Polls,
    polled: usize,
    /// The files of a debug VM's `/source` and `/workspace`, and its answer to `diff`.
    files: Vec<(&'static str, &'static str)>,
    diff: Value,
    /// Lists of its folders lack every name.
    cut: bool,
    exec: Value,
    /// The failure context of job 3.
    failure: Value,
    /// The deployment that is online.
    online: i64,
    /// The bodies of the restarts of apps.
    restarts: Vec<Value>,
}

impl Server {
    fn has(&self, id: &[u8]) -> bool {
        self.objects.iter().any(|(_, known, _)| known == id)
    }

    fn ingest(&mut self, pack: &[u8]) {
        let mut reader = PackReader::new(pack).unwrap();
        while let Some(located) = reader.next_frame().unwrap() {
            let frame = located.frame;
            let base = frame.base.map(|base| {
                let known = self.objects.iter().find(|(_, id, _)| id == base);
                known.unwrap().2.clone()
            });
            let payload = frame.decode(base.as_deref(), 1 << 30).unwrap();
            if !self.has(frame.id) {
                self.objects.push((frame.kind, frame.id.to_vec(), payload));
            }
        }
    }

    fn run(&self) -> Value {
        let (status, log) = self.polls[self.polled.min(self.polls.len() - 1)];
        json!({
            "id": 7,
            "status": status,
            "log": (!log.is_empty()).then_some(log),
            "url": "https://shelter.example/alice/demo/scratch/7",
            "recordedRequests": [],
        })
    }

    fn sites(&self) -> Value {
        let deployment = |id: i64, state: &str| {
            json!({
                "id": id, "commitId": id.to_string().repeat(40), "state": state,
                "active": id == self.online, "reason": (state == "failed").then_some("No room."),
                "privateInputs": [], "createdAt": "2026-12-28T10:00:00Z",
            })
        };
        let deployments = [(9, "ready"), (8, "failed"), (5, "ready"), (3, "ready")];
        let production = json!({
            "url": "https://web.example.org", "problem": null,
            "app": { "state": "failed", "reason": "The program ended with code 1.", "since": null, "log": true },
            "deployments": deployments.map(|(id, state)| deployment(id, state)),
        });
        let production = Some(production).filter(|_| self.online != 0);
        let previews = json!([
            { "number": 7, "url": "https://web-7-x.example.net", "commitId": "7".repeat(40),
              "next": "waiting", "reason": null,
              "app": { "state": "running", "reason": null, "since": null, "log": true,
                       "storesSince": "2026-12-28T10:00:00Z" } },
            { "number": 4, "url": null, "commitId": null, "next": "failed", "reason": "No room." },
        ]);
        json!({ "production": production, "previews": previews, "canMaintain": true })
    }

    fn data(&self) -> Value {
        let backup = |id: &str, kind: &str, is_stored: bool, tested: Option<&str>| {
            json!({
                "id": id, "kind": kind, "commit": "9".repeat(40), "createdAt": "2026-12-28T10:00:00Z",
                "isStored": is_stored, "storedBytes": 5, "error": null, "testedAt": tested, "testError": null,
                "expiresAt": null,
            })
        };
        json!({
            "sizeMib": 1024, "usedBytes": 700_u64 << 20, "capacityBytes": 1000_u64 << 20, "isUsed": true,
            "ranAt": null, "isChanging": false, "isElsewhere": false, "canResize": false,
            "backups": [
                backup("abak_2", "manual", false, None),
                backup("abak_1", "time", true, Some("2026-12-28T11:00:00Z")),
            ],
        })
    }

    fn rest(&mut self, method: &str, resource: &str, body: &[u8]) -> (&'static str, Value) {
        let (resource, query) = resource.split_once('?').unwrap_or((resource, ""));
        match (method, resource) {
            ("POST", "scratch-runs") => {
                let body: Value = serde_json::from_slice(body).unwrap();
                let named = body["packs"].as_array().unwrap();
                if std::mem::take(&mut self.lose_packs) {
                    self.packs.clear();
                }
                let known = |pack: &Value| self.packs.iter().any(|known| pack == known.as_str());
                if !named.iter().all(known) {
                    let error = json!({ "code": "unknown_pack", "message": "no such pack" });
                    return ("400 Bad Request", error);
                }
                self.runs.push(body);
                (
                    "201 Created",
                    json!({ "id": 7, "status": "queued", "url": "u", "log": null }),
                )
            }
            ("GET", "revisions/feature/x") => (
                "200 OK",
                json!({ "commit": { "commitId": "ab".repeat(20) } }),
            ),
            ("GET", "sites") => ("200 OK", self.sites()),
            ("POST", "sites/rollback") => {
                let body: Value = serde_json::from_slice(body).unwrap();
                self.online = body["deployment"].as_i64().unwrap();
                self.restarts.push(body);
                ("200 OK", self.sites())
            }
            ("POST", "sites/restart") => {
                self.restarts.push(serde_json::from_slice(body).unwrap());
                ("200 OK", self.sites())
            }
            ("POST", "sites/deploy") => ("200 OK", self.sites()),
            ("GET", "sites/data") => ("200 OK", self.data()),
            ("POST", "sites/backup" | "sites/restore") => {
                self.restarts.push(serde_json::from_slice(body).unwrap());
                ("200 OK", self.data())
            }
            ("GET", "sites/backups/abak_gone/files") => (
                "404 Not Found",
                json!({ "code": "backup_not_found", "message": "The project has no such backup." }),
            ),
            ("GET", "scratch-runs/7") => {
                let run = self.run();
                self.polled += 1;
                ("200 OK", run)
            }
            ("GET", "ci/jobs/3/failure-context") => ("200 OK", self.failure.clone()),
            ("GET", "ci/jobs/3/debug-sessions/s1/diff") => ("200 OK", self.diff.clone()),
            ("POST", "ci/jobs/3/debug-sessions") => (
                "201 Created",
                json!({ "session_id": "s1", "mode": "cold_boot", "notice": "It starts from the commit." }),
            ),
            ("POST", "ci/jobs/3/debug-sessions/s1/exec") => ("200 OK", self.exec.clone()),
            ("GET", "ci/jobs/3/debug-sessions/s1/list") => {
                let dir = query.strip_prefix("path=").unwrap().replace("%2F", "/");
                let entries: Vec<Value> = self
                    .files
                    .iter()
                    .filter_map(|(path, _)| path.strip_prefix(&dir)?.strip_prefix('/'))
                    .filter(|name| !self.cut && !name.contains('/'))
                    .map(|name| json!({ "name": name, "kind": "file", "mode": 0o644 }))
                    .collect();
                (
                    "200 OK",
                    json!({ "entries": entries, "truncated": self.cut }),
                )
            }
            ("GET", "ci/jobs/3/debug-sessions/s1/files") => {
                let path = query.strip_prefix("path=").unwrap().replace("%2F", "/");
                match self.files.iter().find(|(known, _)| *known == path) {
                    Some((_, content)) => {
                        ("200 OK", json!({ "encoding": "utf8", "content": content }))
                    }
                    None => ("404 Not Found", json!({ "code": "gone", "message": path })),
                }
            }
            _ => (
                "404 Not Found",
                json!({ "code": "not_found", "message": resource }),
            ),
        }
    }

    fn answer(&mut self, request: &Request) -> Response {
        const PROTOBUF: &str = "application/x-protobuf";
        if !request.authorized {
            return common::unauthorized();
        }
        let ok = |message: Vec<u8>| ("200 OK", PROTOBUF, message);
        let project = format!("/api/shelter/v1/projects/{PROJECT}");
        let rest = format!("/api/v1/projects/{PROJECT}/");
        let (method, target) = (request.method.as_str(), request.target.as_str());
        if let Some(resource) = target.strip_prefix(&rest) {
            if resource == "nix-cache/public-key" {
                return ("200 OK", "text/plain", b"cache:key".to_vec());
            }
            if let Some(app) = resource.strip_prefix("sites/log") {
                let log = match app {
                    "?proposal=4" => String::new(),
                    app => format!("\u{1b}[31mlog of {app}\n"),
                };
                return ("200 OK", "text/plain", log.into_bytes());
            }
            let (status, body) = self.rest(method, resource, &request.body);
            return (
                status,
                "application/json",
                serde_json::to_vec(&body).unwrap(),
            );
        }
        if target == "/api/shelter/v1/info" {
            return ok(common::server_info(&["abort-record"]).encode_to_vec());
        }
        let endpoint = target.split('?').next().unwrap().strip_prefix(&project);
        match (method, endpoint) {
            ("GET", Some("")) => ok(pb::ProjectInfo {
                path: PROJECT.into(),
                project_id: Bytes::from(vec![7; 16]),
                object_format: Some(common::git_format()),
                default_bookmark: "main".into(),
                ..Default::default()
            }
            .encode_to_vec()),
            ("POST", Some("/has")) => {
                let request = pb::HasRequest::decode(&request.body[..]).unwrap();
                let mut bitmap = vec![0u8; request.commit_ids.len().div_ceil(8)];
                for (i, id) in request.commit_ids.iter().enumerate() {
                    if self.has(id) && self.runs.len() > 100 {
                        bitmap[i / 8] |= 1 << (i % 8);
                    }
                }
                ok(pb::HasResponse {
                    bitmap: bitmap.into(),
                }
                .encode_to_vec())
            }
            ("POST", Some("/packs")) => {
                self.ingest(&request.body);
                let pack_id = format!("pack-{}", self.objects.len() + self.runs.len());
                self.packs.push(pack_id.clone());
                ok(pb::PackUploadResponse {
                    pack_id,
                    ..Default::default()
                }
                .encode_to_vec())
            }
            ("POST", Some("/fetch")) => {
                let request = pb::FetchRequest::decode(&request.body[..]).unwrap();
                assert!(request.skip_tags && request.wants.iter().all(|id| self.has(id)));
                let header = pb::FetchResponseHeader {
                    view: Some(pb::View::default()),
                    partial: true,
                };
                let mut writer = PackWriter::new();
                for (kind, id, payload) in &self.objects {
                    writer.push_object(*kind, id, payload, None, 3).unwrap();
                }
                let mut body = header.encode_length_delimited_to_vec();
                body.extend(writer.finish_to_vec().0);
                ("200 OK", "application/x-shelter-fetch", body)
            }
            _ => ("404 Not Found", "text/plain", b"not found".to_vec()),
        }
    }
}

struct Fixture {
    tmp: TempDir,
    shl: Shl,
    http: common::MockServer,
    server: Arc<Mutex<Server>>,
    repo: PathBuf,
}

impl Fixture {
    /// A repo whose working copy adds `a.txt`, with the mock as its remote.
    fn new(server: Server) -> Self {
        let server = Arc::new(Mutex::new(server));
        let http = common::MockServer::start({
            let server = server.clone();
            move |_, request| Some(server.lock().unwrap().answer(request))
        });
        let tmp = shelter_testing::temp_dir();
        let shl = Shl::new(tmp.path(), Some(TOKEN))
            .with_env("SHELTER_DEBUG_CACHE", tmp.path().join("sessions.json"));
        shl.ok(tmp.path(), &["init", "repo"]);
        let repo = tmp.path().join("repo");
        let url = format!("{}/{PROJECT}", http.url);
        shl.ok(&repo, &["remote", "add", "origin", &url]);
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        Self {
            tmp,
            shl,
            http,
            server,
            repo,
        }
    }

    fn commit_id(&self) -> String {
        self.shl
            .ok(
                &self.repo,
                &["log", "--no-graph", "-r", "@", "-T", "commit_id"],
            )
            .0
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn a_scratch_run_is_followed_until_it_passes() {
    let f = Fixture::new(Server {
        lose_packs: true,
        polls: &[
            ("queued", ""),
            ("running", "building a\n"),
            ("running", "building a\nbuilding b\n"),
            ("passed", "building a\nbuilding b\ndone\n"),
        ],
        ..Server::default()
    });
    let (stdout, stderr) = f.shl.ok(&f.repo, &["ci", "run"]);
    // jj has an alias `ci`, but only its other default aliases are left.
    assert!(!stderr.contains("alias"), "{stderr}");
    f.shl.ok(&f.repo, &["st"]);
    assert_eq!(stdout, "building a\nbuilding b\ndone\n");
    assert_contains(&stderr, "Started scratch run #7");
    assert_contains(&stderr, "Scratch run #7 passed.");
    let server = f.server.lock().unwrap();
    assert_eq!(server.runs.len(), 1);
    let id = server.runs[0]["commit_id"].as_str().unwrap();
    assert!(
        server.has(&hex::decode(id).unwrap()),
        "the commit was not uploaded"
    );
    assert_eq!(server.runs[0]["change_id"].as_str().unwrap().len(), 32);
    assert_eq!(server.polled, 4);
}

#[test]
fn a_failed_scratch_run_fails_the_command() {
    let f = Fixture::new(Server {
        polls: &[("running", ""), ("failed", "error: boom\n")],
        ..Server::default()
    });
    let out = f.shl.run(&f.repo, &["ci", "run"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(text(&out.stdout), "error: boom\n");
    assert!(
        text(&out.stderr).contains("ended with status 'failed'"),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn a_site_is_rolled_back_to_the_deployment_before() {
    let f = Fixture::new(Server {
        online: 9,
        ..Server::default()
    });
    let site = |args: &[&str]| f.shl.ok(&f.repo, &[&["site"], args].concat());
    let (status, _) = site(&["status"]);
    assert!(status.starts_with("https://web.example.org\n"), "{status}");
    assert_contains(&status, "8: No room.");
    let rows: Vec<Vec<&str>> = status
        .lines()
        .skip(4)
        .map(|line| line.split_whitespace().take(2).collect())
        .collect();
    assert_eq!(rows[..2], [["9", "online"], ["8", "failed"]]);
    let row = |line: &str| line.split_whitespace().collect::<Vec<_>>().join(" ");
    let previews: Vec<String> = status.lines().rev().take(2).map(row).collect();
    assert_contains(
        &status,
        "\nApp: doesn't start\nThe program ended with code 1.\n",
    );
    let online = "#7 online, running, waiting 777777777777 https://web-7-x.example.net";
    assert_eq!(previews, ["#4 failed", online]);
    // One that failed is none to go back to.
    for (args, online) in [
        (&["rollback"][..], 5),
        (&["rollback"], 3),
        (&["rollback", "5"], 5),
    ] {
        let (_, said) = site(args);
        assert_contains(&said, &format!("shows deployment {online} "));
    }
    let (_, said) = site(&["deploy"]);
    assert_contains(&said, "Started the checks of trunk");
    let json: Value = serde_json::from_slice(site(&["status", "--json"]).0.as_bytes()).unwrap();
    assert_eq!(json["production"]["deployments"][2]["active"], true);
    site(&["rollback", "3"]);
    let none = f.shl.fails(&f.repo, &["site", "rollback"]);
    assert_contains(&none, "There is no earlier deployment");
}

#[test]
fn the_data_of_an_app_is_shown_and_restored() {
    let f = Fixture::new(Server {
        online: 9,
        ..Server::default()
    });
    let site = |args: &[&str]| f.shl.ok(&f.repo, &[&["site"], args].concat());
    let (shown, _) = site(&["data", "status"]);
    assert_contains(&shown, "Data: 700 of 1000 MiB\n");
    assert_contains(&shown, "on the server's own disk");
    let row = |line: &str| line.split_whitespace().collect::<Vec<_>>().join(" ");
    let rows: Vec<String> = shown.lines().rev().take(2).map(row).collect();
    assert!(
        rows[0].starts_with("abak_1 time tested 999999999999"),
        "{rows:?}"
    );
    assert!(
        rows[1].starts_with("abak_2 manual being stored"),
        "{rows:?}"
    );
    site(&["data", "backup"]);
    site(&["data", "restore", "abak_1", "--untried"]);
    site(&["rollback", "5", "--data-before"]);
    assert_eq!(
        f.server.lock().unwrap().restarts,
        [
            json!({}),
            json!({ "backup": "abak_1", "untried": true }),
            json!({ "deployment": 5, "data": "before", "untried": false }),
        ]
    );
    // One that fails leaves no file, and one that is there stays.
    let failed = f.shl.fails(
        &f.repo,
        &["site", "data", "download", "abak_gone", "out.tar.zst"],
    );
    assert_contains(&failed, "no such backup");
    assert!(!f.repo.join("out.tar.zst").exists());
    std::fs::write(f.repo.join("mine"), "x").unwrap();
    f.shl
        .fails(&f.repo, &["site", "data", "download", "abak_gone", "mine"]);
    assert_eq!(std::fs::read(f.repo.join("mine")).unwrap(), b"x");
}

#[test]
fn the_log_and_the_restart_of_an_app_are_of_the_one_that_is_named() {
    let f = Fixture::new(Server {
        online: 9,
        ..Server::default()
    });
    let site = |args: &[&str]| f.shl.ok(&f.repo, &[&["site"], args].concat());
    // As it is, for a program that reads it.
    assert_eq!(site(&["log"]).0, "\u{1b}[31mlog of \n");
    let of = |args: &[&str]| site(&[&["log"], args].concat());
    assert_eq!(of(&["12"]).0, "\u{1b}[31mlog of ?deployment=12\n");
    assert_eq!(of(&["--preview", "7"]).0, "\u{1b}[31mlog of ?proposal=7\n");
    let (log, said) = of(&["--preview", "4"]);
    assert_eq!(log, "");
    assert_contains(&said, "Nobody has opened the app");
    f.shl
        .fails(&f.repo, &["site", "log", "12", "--preview", "7"]);
    let hint = "With --force, it ends now";
    assert!(!site(&["restart"]).1.contains(hint));
    assert_contains(&site(&["restart", "--preview", "7"]).1, hint);
    assert_contains(&site(&["restart", "--force"]).1, "is lost");
    assert_eq!(
        f.server.lock().unwrap().restarts,
        [
            json!({}),
            json!({ "proposal": 7 }),
            json!({ "force": true })
        ]
    );
}

#[test]
fn private_commits_are_not_uploaded_for_a_run() {
    let f = Fixture::new(Server {
        polls: &[("passed", "")],
        ..Server::default()
    });
    let shl = f.shl.with_config(
        "private.toml",
        "[git]\nprivate-commits = \"description(substring:'secret')\"\n",
    );
    shl.ok(&f.repo, &["describe", "-m", "secret"]);
    shl.ok(&f.repo, &["new"]);
    let stderr = shl.fails(&f.repo, &["ci", "run"]);
    assert_contains(&stderr, "is private");
    assert!(f.server.lock().unwrap().objects.is_empty());
    shl.ok(&f.repo, &["ci", "run", "--allow-private"]);
}

/// What the "bring back" command of a scratch run does.
#[test]
fn a_hidden_commit_is_fetched_by_its_id() {
    let f = Fixture::new(Server {
        polls: &[("passed", "")],
        ..Server::default()
    });
    f.shl.ok(&f.repo, &["ci", "run"]);
    let id = f.commit_id();
    f.shl.ok(f.tmp.path(), &["init", "other"]);
    let other = f.tmp.path().join("other");
    let url = format!("{}/{PROJECT}", f.http.url);
    f.shl.ok(&other, &["remote", "add", "origin", &url]);
    let log = f.shl.ok(&other, &["log"]).0;

    let short = f.shl.fails(&other, &["fetch", "--commit", &id[..12]]);
    assert_contains(&short, "not a full commit ID");
    f.shl.ok(&other, &["fetch", "--commit", &id]);
    assert_eq!(f.shl.ok(&other, &["log"]).0, log);
    f.shl.ok(&other, &["restore", "--from", &id]);
    assert_eq!(std::fs::read_to_string(other.join("a.txt")).unwrap(), "a\n");
    let (_, again) = f.shl.ok(&other, &["fetch", "--commit", &id]);
    assert_contains(&again, "already here");
}

#[test]
fn debug_start_says_why_the_snapshot_was_not_used() {
    let f = Fixture::new(Server::default());
    let (_, stderr) = f.shl.ok(&f.repo, &["ci", "debug", "start", "3"]);
    assert_contains(&stderr, "It starts from the commit.");
}

#[test]
fn debug_exec_keeps_the_exit_code() {
    let f = Fixture::new(Server {
        exec: json!({ "stdout": "out\n", "stderr": "err\n", "exit_code": 42 }),
        ..Server::default()
    });
    for json in [false, true] {
        let mut args = vec!["ci", "debug", "exec", "s1", "--job", "3"];
        args.extend(json.then_some("--json"));
        args.extend(["--", "false"]);
        let out = f.shl.run(&f.repo, &args);
        assert_eq!(out.status.code(), Some(42), "{}", text(&out.stderr));
        assert!(text(&out.stdout).contains("out"));
    }
    f.server.lock().unwrap().exec = json!({ "stdout": "", "exit_code": null, "timed_out": true });
    let out = f.shl.run(
        &f.repo,
        &["ci", "debug", "exec", "s1", "--job", "3", "--", "sleep"],
    );
    assert_eq!(out.status.code(), Some(124));
}

#[test]
fn help_does_not_show_the_debug_token() {
    let f = Fixture::new(Server::default());
    let shl = f.shl.with_env("SHELTER_DEBUG_TOKEN", "shld_secret");
    for args in [&["ci", "debug", "exec", "--help"][..], &["mcp", "--help"]] {
        let (stdout, _) = shl.ok(&f.repo, args);
        assert!(stdout.contains("SHELTER_DEBUG_TOKEN") && !stdout.contains("shld_secret"));
    }
    let args = [
        "ci",
        "debug",
        "apply",
        "s1",
        "--job",
        "3",
        "--token",
        "shld_secret",
    ];
    assert!(shl.fails(&f.repo, &args).contains("operation log"));
}

#[test]
fn debug_edits_are_applied_as_a_whole_or_not_at_all() {
    let change = |path: &str, kind: &str| json!({ "path": path, "kind": kind, "type": "file", "executable": false });
    let f = Fixture::new(Server {
        files: vec![
            ("/source/a.txt", "a\n"),
            ("/workspace/a.txt", "fixed\n"),
            ("/workspace/new.txt", "new\n"),
            ("/workspace/.git/config", "evil\n"),
        ],
        diff: json!({ "changes": [change("a.txt", "modified"), change("new.txt", "added")] }),
        ..Server::default()
    });
    let args = ["ci", "debug", "apply", "s1", "--job", "3"];
    std::fs::write(f.repo.join("a.txt"), "mine\n").unwrap();
    let stderr = f.shl.fails(&f.repo, &args);
    assert!(
        stderr.contains("a.txt") && !f.repo.join("new.txt").exists(),
        "{stderr}"
    );

    std::fs::write(f.repo.join("a.txt"), "a\n").unwrap();
    f.shl.ok(&f.repo, &args);
    assert_eq!(
        std::fs::read_to_string(f.repo.join("a.txt")).unwrap(),
        "fixed\n"
    );
    assert_eq!(
        std::fs::read_to_string(f.repo.join("new.txt")).unwrap(),
        "new\n"
    );

    // The folder has more files than the server lists.
    let ls = ["ci", "debug", "ls", "s1", "/source", "--job", "3"];
    assert!(!f.shl.ok(&f.repo, &ls).1.contains("cut"));
    {
        let mut server = f.server.lock().unwrap();
        server.cut = true;
        server.exec = json!({ "exit_code": 0, "stdout": "81a4\n" });
        server.diff = json!({ "changes": [change("a.txt", "modified")] });
    }
    assert!(f.shl.ok(&f.repo, &ls).1.contains("cut the list"));
    std::fs::write(f.repo.join("a.txt"), "a\n").unwrap();
    f.shl.ok(&f.repo, &args);
    let applied = std::fs::read_to_string(f.repo.join("a.txt")).unwrap();
    assert_eq!(applied, "fixed\n");
    f.server.lock().unwrap().exec = json!({ "exit_code": 1, "stdout": "" });
    assert!(f.shl.fails(&f.repo, &args).contains("is missing"));
    f.server.lock().unwrap().cut = false;

    f.server.lock().unwrap().diff = json!({ "changes": [change(".git/config", "added")] });
    assert!(f.shl.fails(&f.repo, &args).contains("refusing"));
    f.server.lock().unwrap().diff = json!({
        "changes": [change("a.txt", "removed"), change("new.txt", "removed")]
    });
    assert!(f.shl.fails(&f.repo, &args).contains("is empty"));
}

/// The state of a failed job, and which project it is asked for.
#[test]
fn inspect_shows_the_logs_of_the_project_that_a_flag_names() {
    let f = Fixture::new(Server {
        failure: json!({
            "job_id": 3,
            "kind": "check",
            "status": "failed",
            "commit_id": "abc",
            "failed_drvs": [{
                "label": "hello",
                "phase": "buildPhase",
                "log_tail": ["cc hello.c", "hello.c:1: \u{1b}[31merror\u{1b}[0m"],
            }],
            "log_tail": "building hello\nerror: 1 build failed\n",
        }),
        ..Server::default()
    });
    let inspect = ["ci", "inspect", "3"];
    let (stdout, _) = f.shl.ok(&f.repo, &inspect);
    for line in [
        "      cc hello.c\n      hello.c:1: error\n",
        "End of the log:\n  building hello\n  error: 1 build failed\n",
    ] {
        assert_contains(&stdout, line);
    }

    let elsewhere = f
        .shl
        .with_env("SHELTER_PROJECT", format!("{}/alice/other", f.http.url));
    f.shl.fails(&f.repo, &["ci", "inspect", "4"]);
    elsewhere.fails(&f.repo, &inspect);
    let remote = [&inspect[..], &["--remote", "origin"]].concat();
    elsewhere.ok(&f.repo, &remote);
    let project = format!("{}/{PROJECT}", f.http.url);
    elsewhere.ok(&f.repo, &[&inspect[..], &["--project", &project]].concat());
    let both = [&remote[..], &["--project", &project]].concat();
    let stderr = f.shl.fails(&f.repo, &both);
    assert_contains(&stderr, "cannot be used with");
}

/// A tool that boots a VM doesn't hold up the others, and can be cancelled.
#[test]
fn mcp_requests_run_at_the_same_time() {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    let released = Arc::new(AtomicBool::new(false));
    let http = common::MockServer::start({
        let released = released.clone();
        move |_, request: &Request| {
            assert_eq!(request.target, "/api/v1/mcp");
            let message: Value = serde_json::from_slice(&request.body).unwrap();
            while message["method"] == "slow" && !released.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(5));
            }
            let answer = json!({ "jsonrpc": "2.0", "id": message["id"], "result": {} });
            let response: Response = match message["id"].is_null() {
                true => ("202 Accepted", "application/json", vec![]),
                false => ("200 OK", "application/json", answer.to_string().into()),
            };
            Some(response)
        }
    });
    let tmp = shelter_testing::temp_dir();
    let shl = Shl::new(tmp.path(), Some(TOKEN));
    let mut mcp = shl
        .command(tmp.path(), &["mcp", "--server", &http.url])
        .spawn()
        .unwrap();
    let mut stdin = mcp.stdin.take().unwrap();
    let mut stdout = BufReader::new(mcp.stdout.take().unwrap()).lines();
    let mut send = |message: Value| writeln!(stdin, "{message}").unwrap();
    let mut answered = || -> Value {
        let line = stdout.next().unwrap().unwrap();
        serde_json::from_str::<Value>(&line).unwrap()["id"].clone()
    };
    send(json!({ "jsonrpc": "2.0", "id": 1, "method": "slow" }));
    send(json!({ "jsonrpc": "2.0", "id": "two", "method": "slow" }));
    send(json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" }));
    assert_eq!(answered(), 3);
    let cancel = json!({ "requestId": 1 });
    send(json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": cancel }));
    send(json!({ "jsonrpc": "2.0", "id": 4, "method": "ping" }));
    assert_eq!(answered(), 4);
    // The end of the input doesn't cut off the answer that is still to come.
    drop(stdin);
    released.store(true, Ordering::Relaxed);
    assert_eq!(answered(), "two");
    assert!(stdout.next().is_none());
    assert!(mcp.wait().unwrap().success());
}

/// A `nix` that writes what it gets to `seen`, then runs `then`.
#[cfg(unix)]
fn fake_nix(dir: &Path, then: &str) -> (Shl, impl Fn(&Shl) -> Shl, PathBuf) {
    use std::os::unix::fs::PermissionsExt as _;
    let (bin, seen) = (dir.join("bin"), dir.join("seen"));
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&seen).unwrap();
    std::fs::write(
        dir.join("user-netrc"),
        "machine cache.example login me password mine\n",
    )
    .unwrap();
    let script = format!(
        "#!/bin/sh\n\
         case \"$*\" in *'config show netrc-file'*) echo {netrc}; exit;; esac\n\
         echo \"$@\" > {seen}/args\n\
         env > {seen}/env\n\
         git config --get-urlmatch http.extraHeader \"$SERVER/x\" > {seen}/header\n\
         git config --get-urlmatch http.extraHeader http://other.example/x > {seen}/other\n\
         while [ $# -gt 0 ]; do [ \"$1\" = netrc-file ] && cp \"$2\" {seen}/netrc; shift; done\n\
         {then}\n",
        netrc = dir.join("user-netrc").display(),
        seen = seen.display(),
    );
    std::fs::write(bin.join("nix"), script).unwrap();
    std::fs::set_permissions(bin.join("nix"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let tmp = dir.join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    let with = move |shl: &Shl| shl.with_env("PATH", path.clone()).with_env("TMPDIR", &tmp);
    (Shl::new(dir, None), with, seen)
}

#[cfg(unix)]
fn left_behind(dir: &Path) -> usize {
    std::fs::read_dir(dir.join("tmp")).unwrap().count()
}

#[cfg(unix)]
#[test]
fn dev_signs_git_in_and_keeps_the_netrc_and_exit_code() {
    let f = Fixture::new(Server::default());
    let (_, with, seen) = fake_nix(f.tmp.path(), "exit 7");
    let shl = with(&f.shl).with_env("SERVER", &f.http.url);
    let target = format!("{}/{PROJECT}#tools", f.http.url);
    let out = shl.run(&f.repo, &["dev", &target]);
    assert_eq!(out.status.code(), Some(7), "{}", text(&out.stderr));
    let read = |name: &str| std::fs::read_to_string(seen.join(name)).unwrap();
    assert!(read("args").contains(&format!("git+{}/{PROJECT}.git#tools", f.http.url)));
    assert_eq!(read("header"), format!("Authorization: Bearer {TOKEN}\n"));
    assert_eq!(read("other"), "");
    let netrc = read("netrc");
    assert!(
        netrc.starts_with("machine 127.0.0.1\n") && netrc.contains(TOKEN),
        "{netrc}"
    );
    assert_contains(&netrc, "machine cache.example login me password mine");
    // Only what the test itself sets.
    let env = read("env");
    let leaks: HashSet<&str> = env.lines().filter(|line| line.contains(TOKEN)).collect();
    assert_eq!(
        leaks,
        HashSet::from([format!("SHELTER_TOKEN={TOKEN}").as_str()])
    );
    assert_eq!(left_behind(f.tmp.path()), 0);

    shl.run(&f.repo, &["dev", &target, "--rev", "feature/x"]);
    assert!(
        read("args").contains(&format!("?rev={}#tools", "ab".repeat(20))),
        "{}",
        read("args")
    );

    std::fs::create_dir(f.repo.join("backend")).unwrap();
    shl.run(&f.repo, &["dev", "backend"]);
    assert!(
        read("args").trim_end().ends_with(" ./backend"),
        "{}",
        read("args")
    );
    assert!(
        shl.fails(&f.repo, &["dev", ".", "--rev", "main"])
            .contains("--rev")
    );
    assert!(
        shl.fails(&f.repo, &["dev", ".", "--remote", "typo"])
            .contains("typo")
    );
}

#[cfg(unix)]
#[test]
fn ctrl_c_is_for_the_child_and_a_kill_leaves_no_token() {
    let f = Fixture::new(Server::default());
    let started = f.tmp.path().join("started");
    let wait = format!(
        "trap 'exit 3' INT\n: > {}\nwhile :; do sleep 0.1; done",
        started.display()
    );
    let (_, with, _) = fake_nix(f.tmp.path(), &wait);
    let shl = with(&f.shl).with_env("SERVER", &f.http.url);
    // To the whole process group, as a terminal does, or to `shl` alone.
    for (signal, group, code) in [("-INT", true, 3), ("-TERM", false, 1)] {
        use std::os::unix::process::CommandExt as _;
        let _ = std::fs::remove_file(&started);
        let mut child = shl
            .command(&f.repo, &["dev", "."])
            .process_group(0)
            .spawn()
            .unwrap();
        while !started.exists() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(left_behind(f.tmp.path()), 1);
        let kill = |signal: &str, target: String| {
            let args = [signal, "--", &target];
            assert!(
                std::process::Command::new("kill")
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        };
        let prefix = if group { "-" } else { "" };
        kill(signal, format!("{prefix}{}", child.id()));
        assert_eq!(child.wait().unwrap().code(), Some(code), "{signal}");
        assert_eq!(left_behind(f.tmp.path()), 0, "{signal}");
        if !group {
            kill("-KILL", format!("-{}", child.id()));
        }
    }
}
