//! End-to-end tests of proposal tracking (`shl proposal fetch`/`untrack` and
//! `shl fetch`) and of `shl push` against an in-process mock of the Shelter
//! protocol. The mock keeps every object it receives and answers `info`, the
//! project, `view`, `has`, `packs`, `push` (compare-and-swap of bookmarks and
//! existing proposal refs) and `fetch` (the requested refs and every object
//! as one pack). Tests stand in for the server's own proposal writes (create,
//! rebase, delete) by editing its refs directly.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::io::Read as _;
use std::io::Write as _;
use std::net::TcpListener;
use std::net::TcpStream;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use bytes::Bytes;
use prost::Message as _;
use shelter_proto::ObjectKind;
use shelter_proto::pack::PackReader;
use shelter_proto::pack::PackWriter;
use shelter_proto::pb;
use shelter_proto::pb::ref_update_result::Outcome;

const PROJECT: &str = "alice/demo";

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "shl-proposals-test-{}-{label}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs `shl` with an isolated configuration.
struct Shl {
    config: PathBuf,
    credentials: PathBuf,
    servers: PathBuf,
}

impl Shl {
    fn new(tmp: &TempDir) -> Self {
        let config = tmp.path().join("jj-config.toml");
        std::fs::write(&config, "[ui]\npaginate = \"never\"\n").unwrap();
        Self {
            config,
            credentials: tmp.path().join("credentials.toml"),
            servers: tmp.path().join("servers.toml"),
        }
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_shl"))
            .current_dir(cwd)
            .env("JJ_CONFIG", &self.config)
            .env("JJ_USER", "Alice")
            .env("JJ_EMAIL", "alice@example.com")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("SHELTER_CREDENTIALS", &self.credentials)
            .env("SHELTER_SERVERS", &self.servers)
            .env_remove("SHELTER_TOKEN")
            .args(args)
            .output()
            .expect("failed to execute shl")
    }

    /// Runs `shl` and returns its stdout and stderr; panics on failure.
    fn ok(&self, cwd: &Path, args: &[&str]) -> (String, String) {
        let out = self.run(cwd, args);
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(
            out.status.success(),
            "shl {args:?} failed:\nstdout: {stdout}\nstderr: {stderr}"
        );
        (stdout, stderr)
    }

    /// Runs `shl` and returns its stderr; panics on success.
    fn fails(&self, cwd: &Path, args: &[&str]) -> String {
        let out = self.run(cwd, args);
        assert!(
            !out.status.success(),
            "shl {args:?} succeeded:\nstdout: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        String::from_utf8_lossy(&out.stderr).into_owned()
    }

    /// The template `template` for the single revision `revset`.
    fn show(&self, cwd: &Path, revset: &str, template: &str) -> String {
        self.ok(
            cwd,
            &["log", "--no-graph", "-r", revset, "-T", template],
        )
        .0
    }
}

fn git_refs(repo: &Path) -> String {
    let out = Command::new("git")
        .current_dir(repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["show-ref"])
        .output()
        .expect("failed to execute git");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn tracking_file(repo: &Path) -> Option<String> {
    std::fs::read_to_string(repo.join(".jj/repo/shelter/proposals.toml")).ok()
}

#[derive(Default)]
struct ServerState {
    /// Every object received, by ID.
    objects: HashMap<Vec<u8>, (ObjectKind, Vec<u8>)>,
    /// Object IDs in the order they arrived (parents before children).
    order: Vec<Vec<u8>>,
    bookmarks: BTreeMap<String, Vec<u8>>,
    proposals: BTreeMap<String, Vec<u8>>,
    op_seq: u64,
    packs: u64,
    /// Proposals opened over REST.
    rest: Vec<MockProposal>,
    /// Requests that change something (`METHOD path`).
    writes: Vec<String>,
}

/// A proposal of the mock's REST API.
#[derive(Clone, Debug)]
struct MockProposal {
    number: u64,
    title: String,
    body: String,
    state: String,
    anonymous: bool,
    source_ref: String,
    to_bookmark: String,
    cuts: Vec<String>,
    /// Heads of the recorded revisions.
    revisions: Vec<Vec<u8>>,
}

/// A commit as the mock reads it from its Git object.
struct MockCommit {
    parents: Vec<Vec<u8>>,
    change_id: String,
    description: String,
}

impl ServerState {
    fn ingest(&mut self, pack: &[u8]) {
        let mut reader = PackReader::new(pack).unwrap();
        while let Some(located) = reader.next_frame().unwrap() {
            let frame = located.frame;
            let base = frame
                .base
                .map(|base| self.objects[base].1.clone());
            let payload = frame.decode(base.as_deref(), 1 << 30).unwrap();
            if self
                .objects
                .insert(frame.id.to_vec(), (frame.kind, payload))
                .is_none()
            {
                self.order.push(frame.id.to_vec());
            }
        }
    }

    fn commit(&self, id: &[u8]) -> Option<MockCommit> {
        let (kind, payload) = self.objects.get(id)?;
        if *kind != ObjectKind::Commit {
            return None;
        }
        let text = String::from_utf8_lossy(payload);
        let (headers, message) = text.split_once("\n\n").unwrap_or((&text, ""));
        let mut commit = MockCommit {
            parents: vec![],
            change_id: String::new(),
            description: message.lines().next().unwrap_or("").to_owned(),
        };
        for line in headers.lines() {
            if let Some(parent) = line.strip_prefix("parent ") {
                commit.parents.push(hex::decode(parent).unwrap());
            } else if let Some(change_id) = line.strip_prefix("change-id ") {
                commit.change_id = change_id.to_owned();
            }
        }
        Some(commit)
    }

    fn rest_head(&self, proposal: &MockProposal) -> Option<Vec<u8>> {
        let refs = if proposal.anonymous {
            &self.proposals
        } else {
            &self.bookmarks
        };
        refs.get(&proposal.source_ref).cloned()
    }

    /// Records a revision for every proposal whose head moved.
    fn index_revisions(&mut self) {
        let heads: Vec<_> = self.rest.iter().map(|p| self.rest_head(p)).collect();
        for (proposal, head) in self.rest.iter_mut().zip(heads) {
            if let Some(head) = head
                && proposal.revisions.last() != Some(&head)
            {
                proposal.revisions.push(head);
            }
        }
    }

    fn summary(&self, proposal: &MockProposal) -> serde_json::Value {
        let groups = self.groups(proposal);
        serde_json::json!({
            "number": proposal.number,
            "title": proposal.title,
            "state": proposal.state,
            "source_kind": if proposal.anonymous { "anonymous" } else { "bookmark" },
            "source_ref": proposal.source_ref,
            "to_bookmark": proposal.to_bookmark,
            "author": "alice",
            "head_commit_id": self.rest_head(proposal).map(hex::encode),
            "revision": proposal.revisions.len(),
            "group_count": groups.len(),
            "merged_groups": 0,
            "next_group_mergeable": false,
            "gate_error": null,
        })
    }

    /// The stack `to_bookmark..head` along first parents, oldest first.
    fn stack(&self, proposal: &MockProposal) -> Vec<(Vec<u8>, MockCommit)> {
        let base = self.bookmarks.get(&proposal.to_bookmark);
        let mut stack = vec![];
        let mut next = self.rest_head(proposal);
        while let Some(id) = next {
            if Some(&id) == base {
                break;
            }
            let Some(commit) = self.commit(&id) else {
                break;
            };
            next = commit.parents.first().cloned();
            stack.push((id, commit));
        }
        stack.reverse();
        stack
    }

    /// The merge groups: the stack split after every cut.
    fn groups(&self, proposal: &MockProposal) -> Vec<serde_json::Value> {
        let mut groups = vec![];
        let mut changes = vec![];
        let stack = self.stack(proposal);
        for (index, (id, commit)) in stack.iter().enumerate() {
            changes.push(commit.change_id.clone());
            if index + 1 == stack.len() || proposal.cuts.contains(&commit.change_id) {
                groups.push(serde_json::json!({
                    "title": null,
                    "state": "open",
                    "change_ids": std::mem::take(&mut changes),
                    "tip_commit_id": hex::encode(id),
                    "approved_by": [],
                    "merged_head_commit_id": null,
                }));
            }
        }
        groups
    }

    fn detail(&self, proposal: &MockProposal) -> serde_json::Value {
        let commits: Vec<_> = self
            .stack(proposal)
            .into_iter()
            .map(|(id, commit)| {
                serde_json::json!({
                    "commit_id": hex::encode(id),
                    "change_id": commit.change_id,
                    "description": commit.description,
                    "conflicted": false,
                })
            })
            .collect();
        serde_json::json!({
            "proposal": self.summary(proposal),
            "body": proposal.body,
            "commits": commits,
            "groups": self.groups(proposal),
        })
    }

    /// `POST …/-/proposals`.
    fn create_proposal(&mut self, request: &serde_json::Value) -> Result<serde_json::Value, String> {
        let number = self.rest.len() as u64 + 1;
        let source = &request["source"];
        let (anonymous, source_ref) = if let Some(anonymous) = source.get("anonymous") {
            let head = hex::decode(anonymous["head_commit_id"].as_str().unwrap()).unwrap();
            assert!(!anonymous["packs"].as_array().unwrap().is_empty());
            if !self.has_commit(&head) {
                return Err("unknown_commit".to_owned());
            }
            let name = format!("pr-{number}");
            self.proposals.insert(name.clone(), head);
            self.op_seq += 1;
            (true, name)
        } else {
            let bookmark = source["bookmark"].as_str().unwrap().to_owned();
            if !self.bookmarks.contains_key(&bookmark) {
                return Err("bookmark_not_found".to_owned());
            }
            (false, bookmark)
        };
        let draft = request["draft"].as_bool().unwrap();
        self.rest.push(MockProposal {
            number,
            title: request["title"].as_str().unwrap().to_owned(),
            body: request["body"].as_str().unwrap().to_owned(),
            state: if draft { "draft" } else { "open" }.to_owned(),
            anonymous,
            source_ref,
            to_bookmark: request["to_bookmark"].as_str().unwrap_or("main").to_owned(),
            cuts: request["cuts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|cut| cut.as_str().unwrap().to_owned())
                .collect(),
            revisions: vec![],
        });
        self.index_revisions();
        Ok(self.detail(&self.rest[number as usize - 1]))
    }

    /// The REST API under `/api/v1/projects/{PROJECT}/-/`.
    fn rest(
        &mut self,
        method: &str,
        resource: &str,
        query: &str,
        body: &[u8],
    ) -> (&'static str, serde_json::Value) {
        self.index_revisions();
        let not_found = || {
            (
                "404 Not Found",
                serde_json::json!({"code": "proposal_not_found", "message": "no such proposal"}),
            )
        };
        let segments: Vec<&str> = resource.split('/').collect();
        let find = |n: &str| n.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
        match (method, segments.as_slice()) {
            ("GET", ["proposals"]) => {
                let params: Vec<(&str, &str)> = query
                    .split('&')
                    .filter_map(|pair| pair.split_once('='))
                    .collect();
                let param = |name: &str| {
                    params
                        .iter()
                        .find(|(key, _)| *key == name)
                        .map(|(_, value)| value.replace("%40", "@"))
                };
                let proposals: Vec<_> = self
                    .rest
                    .iter()
                    .rev()
                    .filter(|p| param("state").is_none_or(|state| p.state == state))
                    .filter(|p| param("source_ref").is_none_or(|r| p.source_ref == r))
                    .filter(|_| param("author").is_none_or(|a| a == "@me" || a == "alice"))
                    .map(|p| self.summary(p))
                    .collect();
                ("200 OK", serde_json::json!({"proposals": proposals, "more": false}))
            }
            ("POST", ["proposals"]) => {
                match self.create_proposal(&serde_json::from_slice(body).unwrap()) {
                    Ok(detail) => ("201 Created", detail),
                    Err(code) => (
                        "409 Conflict",
                        serde_json::json!({"code": code, "message": "create failed"}),
                    ),
                }
            }
            ("GET", ["proposals", n]) => match find(n).and_then(|i| self.rest.get(i)) {
                Some(proposal) => ("200 OK", self.detail(proposal)),
                None => not_found(),
            },
            ("PATCH", ["proposals", n]) => {
                let Some(index) = find(n).filter(|i| *i < self.rest.len()) else {
                    return not_found();
                };
                let patch: serde_json::Value = serde_json::from_slice(body).unwrap();
                let proposal = &mut self.rest[index];
                if let Some(title) = patch["title"].as_str() {
                    proposal.title = title.to_owned();
                }
                if let Some(body) = patch["body"].as_str() {
                    proposal.body = body.to_owned();
                }
                if let Some(state) = patch["state"].as_str() {
                    proposal.state = state.to_owned();
                }
                ("200 OK", self.detail(&self.rest[index]))
            }
            ("PUT", ["proposals", n, "cuts", change_id]) => {
                let Some(index) = find(n).filter(|i| *i < self.rest.len()) else {
                    return not_found();
                };
                self.rest[index].cuts.push((*change_id).to_owned());
                ("200 OK", self.detail(&self.rest[index]))
            }
            _ => (
                "404 Not Found",
                serde_json::json!({"code": "not_found", "message": "no such resource"}),
            ),
        }
    }

    fn has_commit(&self, id: &[u8]) -> bool {
        self.objects
            .get(id)
            .is_some_and(|(kind, _)| *kind == ObjectKind::Commit)
    }

    fn refs(refs: &BTreeMap<String, Vec<u8>>) -> Vec<pb::Ref> {
        refs.iter()
            .map(|(name, id)| pb::Ref {
                name: name.clone(),
                target: Some(target(id)),
            })
            .collect()
    }

    fn view(&self) -> pb::View {
        pb::View {
            op_seq: self.op_seq,
            bookmarks: Self::refs(&self.bookmarks),
            tags: vec![],
            proposals: Self::refs(&self.proposals),
        }
    }

    fn fetch(&self, request: &pb::FetchRequest) -> Vec<u8> {
        let partial = !request.bookmarks.is_empty();
        let mut view = self.view();
        view.bookmarks
            .retain(|r| !partial || request.bookmarks.contains(&r.name));
        view.proposals.retain(|r| request.proposals.contains(&r.name));
        let mut out = pb::FetchResponseHeader {
            view: Some(view),
            partial,
        }
        .encode_length_delimited_to_vec();
        let mut writer = PackWriter::new();
        for id in &self.order {
            let (kind, payload) = &self.objects[id];
            writer.push_object(*kind, id, payload, None, 3).unwrap();
        }
        out.extend_from_slice(&writer.finish_to_vec().0);
        out
    }

    fn push(&mut self, request: &pb::PushRequest) -> pb::PushResponse {
        if !request.pack.is_empty() {
            self.ingest(&request.pack);
        }
        let mut results = vec![];
        let mut accepted = true;
        for (kind, updates) in [
            (pb::RefKind::Bookmark, &request.bookmarks),
            (pb::RefKind::Proposal, &request.proposals),
        ] {
            for update in updates {
                let refs = match kind {
                    pb::RefKind::Proposal => &self.proposals,
                    _ => &self.bookmarks,
                };
                let actual = refs.get(&update.name).map(|id| target(id));
                let new = update.new_target.as_ref().map(|t| t.terms[0].to_vec());
                let (outcome, message) = if actual != update.expected {
                    (Outcome::Stale, String::new())
                } else if new.as_ref().is_some_and(|id| !self.has_commit(id)) {
                    (Outcome::Invalid, "missing commit".to_owned())
                } else if kind == pb::RefKind::Proposal && (actual.is_none() || new.is_none()) {
                    (Outcome::Invalid, "can't create or delete".to_owned())
                } else if kind == pb::RefKind::Bookmark && update.name.starts_with("pr-") {
                    (Outcome::Invalid, "reserved name".to_owned())
                } else {
                    (Outcome::Updated, String::new())
                };
                accepted &= outcome == Outcome::Updated;
                results.push(pb::RefUpdateResult {
                    name: update.name.clone(),
                    kind: kind as i32,
                    outcome: outcome as i32,
                    actual,
                    message,
                });
            }
        }
        if accepted {
            for (kind, updates) in [
                (pb::RefKind::Bookmark, &request.bookmarks),
                (pb::RefKind::Proposal, &request.proposals),
            ] {
                let refs = match kind {
                    pb::RefKind::Proposal => &mut self.proposals,
                    _ => &mut self.bookmarks,
                };
                for update in updates {
                    match &update.new_target {
                        Some(new) => refs.insert(update.name.clone(), new.terms[0].to_vec()),
                        None => refs.remove(&update.name),
                    };
                }
            }
            self.op_seq += 1;
        }
        pb::PushResponse {
            accepted,
            op_seq: self.op_seq,
            results,
            message: String::new(),
        }
    }
}

fn target(id: &[u8]) -> pb::RefTarget {
    pb::RefTarget {
        terms: vec![Bytes::copy_from_slice(id)],
    }
}

struct MockServer {
    url: String,
    state: Arc<Mutex<ServerState>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.url.trim_start_matches("http://"));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl MockServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(ServerState::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let handle = {
            let state = state.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(mut stream) = stream else { break };
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                    let Some((method, path, body)) = read_request(&mut stream) else {
                        continue;
                    };
                    let (status, content_type, body) = handle(&state, &method, &path, &body);
                    let header = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: \
                         {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(&body);
                }
            })
        };
        Self {
            url: format!("http://{addr}"),
            state,
            stop,
            handle: Some(handle),
        }
    }

    fn project_url(&self) -> String {
        format!("{}/{PROJECT}", self.url)
    }

    /// Turns bookmark `bookmark` into proposal ref `proposal`, like the
    /// server's create (or rebase) of an anonymous proposal.
    fn move_bookmark_to_proposal(&self, bookmark: &str, proposal: &str) {
        let mut state = self.state.lock().unwrap();
        let id = state.bookmarks.remove(bookmark).unwrap();
        state.proposals.insert(proposal.to_owned(), id);
        state.op_seq += 1;
    }

    fn proposal(&self, name: &str) -> Option<String> {
        self.state.lock().unwrap().proposals.get(name).map(hex::encode)
    }

    fn delete_proposal(&self, name: &str) {
        let mut state = self.state.lock().unwrap();
        state.proposals.remove(name).unwrap();
        state.op_seq += 1;
    }

    fn rest_proposal(&self, number: u64) -> MockProposal {
        self.state.lock().unwrap().rest[number as usize - 1].clone()
    }

    fn writes(&self) -> Vec<String> {
        self.state.lock().unwrap().writes.clone()
    }
}

fn read_request(stream: &mut TcpStream) -> Option<(String, String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.lines();
    let mut request_line = lines.next()?.split_whitespace();
    let method = request_line.next()?.to_owned();
    let path = request_line.next()?.to_owned();
    let length = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = buf[header_end..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    Some((method, path, body))
}

fn handle(
    state: &Mutex<ServerState>,
    method: &str,
    target: &str,
    body: &[u8],
) -> (&'static str, &'static str, Vec<u8>) {
    const PROTOBUF: &str = "application/x-protobuf";
    let ok = |message: Vec<u8>| ("200 OK", PROTOBUF, message);
    let git_format = pb::ObjectFormat {
        name: "git".into(),
        object_id_length: 20,
        change_id_length: 16,
        root_commit_id: Bytes::from(vec![0; 20]),
        root_change_id: Bytes::from(vec![0; 16]),
        empty_tree_id: Bytes::from(
            hex::decode("4b825dc642cb6eb9a060e54bf8d69288fbee4904").unwrap(),
        ),
    };
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let project_prefix = format!("/api/shelter/v1/projects/{PROJECT}");
    let rest_prefix = format!("/api/v1/projects/{PROJECT}/-/");
    let mut state = state.lock().unwrap();
    if method != "GET" && !path.ends_with("/-/has") && !path.ends_with("/-/fetch") {
        state.writes.push(format!("{method} {path}"));
    }
    if let Some(resource) = path.strip_prefix(&rest_prefix) {
        let (status, json) = state.rest(method, resource, query, body);
        return (status, "application/json", serde_json::to_vec(&json).unwrap());
    }
    match (method, path) {
        ("GET", "/api/shelter/v1/info") => ok(pb::ServerInfo {
            server_version: "mock/0.1".into(),
            api_versions: vec![1],
            capabilities: vec!["abort-record".into()],
            max_pack_size: 1 << 30,
            max_inline_pack_size: 8 << 20,
            object_formats: vec!["git".into()],
        }
        .encode_to_vec()),
        ("GET", path) if path == project_prefix => ok(pb::ProjectInfo {
            path: PROJECT.into(),
            project_id: Bytes::from(vec![7; 16]),
            object_format: Some(git_format),
            default_bookmark: "main".into(),
            ..Default::default()
        }
        .encode_to_vec()),
        (method, path) if path.starts_with(&format!("{project_prefix}/-/")) => {
            let endpoint = &path[project_prefix.len() + 3..];
            match (method, endpoint) {
                ("GET", "view") => ok(state.view().encode_to_vec()),
                ("POST", "has") => {
                    let request = pb::HasRequest::decode(body).unwrap();
                    let mut bitmap = vec![0u8; request.commit_ids.len().div_ceil(8)];
                    for (i, id) in request.commit_ids.iter().enumerate() {
                        if state.has_commit(id) {
                            bitmap[i / 8] |= 1 << (i % 8);
                        }
                    }
                    ok(pb::HasResponse {
                        bitmap: Bytes::from(bitmap),
                    }
                    .encode_to_vec())
                }
                ("POST", "packs") => {
                    state.ingest(body);
                    state.packs += 1;
                    ok(pb::PackUploadResponse {
                        pack_id: format!("pack-{}", state.packs),
                        ..Default::default()
                    }
                    .encode_to_vec())
                }
                ("POST", "push") => {
                    let request = pb::PushRequest::decode(body).unwrap();
                    ok(state.push(&request).encode_to_vec())
                }
                ("POST", "fetch") => {
                    let request = pb::FetchRequest::decode(body).unwrap();
                    ("200 OK", "application/x-shelter-fetch", state.fetch(&request))
                }
                _ => ("404 Not Found", "text/plain", b"not found".to_vec()),
            }
        }
        _ => ("404 Not Found", "text/plain", b"not found".to_vec()),
    }
}

/// A tracked proposal is fetched as the untracked `pr-1@origin`, survives
/// full fetches, carries local descendants along when the server rewrites
/// it, never gets pushed as a bookmark, and is untracked once the server
/// deletes it.
#[test]
fn tracked_proposal_lifecycle() {
    let server = MockServer::start();
    let tmp = TempDir::new("lifecycle");
    let shl = Shl::new(&tmp);
    let url = server.project_url();

    // Alice publishes `main`.
    shl.ok(tmp.path(), &["init", "alice"]);
    let alice = tmp.path().join("alice");
    shl.ok(&alice, &["remote", "add", "origin", &url]);
    std::fs::write(alice.join("base.txt"), "base\n").unwrap();
    shl.ok(&alice, &["describe", "-m", "base"]);
    shl.ok(&alice, &["bookmark", "create", "main", "-r", "@"]);
    shl.ok(&alice, &["push", "-b", "main"]);
    shl.ok(&alice, &["new"]);

    // Bob proposes a change; the server turns it into the anonymous
    // proposal #1 (`pr-1`).
    shl.ok(tmp.path(), &["clone", &url, "bob"]);
    let bob = tmp.path().join("bob");
    shl.ok(&bob, &["new", "main", "-m", "feature"]);
    std::fs::write(bob.join("feature.txt"), "feature\n").unwrap();
    shl.ok(&bob, &["push", "--named", "tmp=@"]);
    server.move_bookmark_to_proposal("tmp", "pr-1");

    // A plain fetch doesn't see proposals; a missing proposal is an error.
    shl.ok(&alice, &["fetch"]);
    assert!(!git_refs(&alice).contains("refs/remotes/origin/pr-1"));
    let stderr = shl.fails(&alice, &["proposal", "fetch", "2"]);
    assert!(stderr.contains("has no proposal ref pr-2"), "{stderr}");
    assert_eq!(tracking_file(&alice), None);

    // Tracking the proposal brings `pr-1@origin`, untracked, without a
    // local bookmark, mirrored as a Git ref.
    let (_, stderr) = shl.ok(&alice, &["pr", "fetch", "1"]);
    assert!(stderr.contains("Tracking proposal #1 as pr-1@origin"), "{stderr}");
    assert_eq!(shl.show(&alice, "pr-1@origin", "description"), "feature\n");
    assert_eq!(
        shl.show(&alice, "untracked_remote_bookmarks(exact:\"pr-1\")", "description"),
        "feature\n"
    );
    assert_eq!(shl.show(&alice, "bookmarks(exact:\"pr-1\")", "description"), "");
    let head = server.proposal("pr-1").unwrap();
    assert!(
        git_refs(&alice).contains(&format!("{head} refs/remotes/origin/pr-1")),
        "{}",
        git_refs(&alice)
    );
    let file = tracking_file(&alice).unwrap();
    assert!(file.contains("number = 1"), "{file}");
    assert!(file.contains(&head), "{file}");

    // Alice builds on the proposal; a full fetch keeps it.
    shl.ok(&alice, &["new", "pr-1@origin", "-m", "local"]);
    shl.ok(&alice, &["fetch"]);
    assert_eq!(shl.show(&alice, "pr-1@origin", "description"), "feature\n");
    assert!(git_refs(&alice).contains("refs/remotes/origin/pr-1"));

    // The server rewrites the proposal (Bob's amended version stands in for
    // a server-side rebase); Alice's descendant follows.
    shl.ok(&bob, &["pr", "fetch", "1"]);
    shl.ok(
        &bob,
        &[
            "describe",
            "-r",
            "pr-1@origin",
            "-m",
            "feature v2",
        ],
    );
    shl.ok(
        &bob,
        &["push", "--named", "tmp2=description(substring:\"feature v2\")"],
    );
    {
        let mut state = server.state.lock().unwrap();
        let id = state.bookmarks.remove("tmp2").unwrap();
        state.proposals.insert("pr-1".to_owned(), id);
    }
    let new_head = server.proposal("pr-1").unwrap();
    assert_ne!(new_head, head);
    shl.ok(&alice, &["fetch"]);
    assert_eq!(shl.show(&alice, "pr-1@origin", "commit_id"), new_head);
    assert_eq!(shl.show(&alice, "@", "description"), "local\n");
    assert_eq!(shl.show(&alice, "@-", "description"), "feature v2\n");
    assert_eq!(shl.show(&alice, "@-", "commit_id"), new_head);
    assert!(tracking_file(&alice).unwrap().contains(&new_head));
    assert!(git_refs(&alice).contains(&format!("{new_head} refs/remotes/origin/pr-1")));

    // `pr-N` is never pushed as a bookmark, even after tracking it locally.
    let (stdout, stderr) = shl.ok(&alice, &["push", "--tracked"]);
    assert!(stderr.contains("Nothing changed."), "{stdout}{stderr}");
    shl.ok(&alice, &["bookmark", "track", "pr-1@origin"]);
    shl.ok(&alice, &["bookmark", "set", "pr-1", "-r", "@"]);
    let (_, stderr) = shl.ok(&alice, &["push", "--tracked"]);
    assert!(
        stderr.contains("Won't push bookmark pr-1: the name is reserved"),
        "{stderr}"
    );
    let stderr = shl.fails(&alice, &["push", "-b", "pr-1"]);
    assert!(stderr.contains("reserved for proposal refs"), "{stderr}");
    assert_eq!(server.proposal("pr-1").unwrap(), new_head);
    assert!(!server.state.lock().unwrap().bookmarks.contains_key("pr-1"));
    shl.ok(&alice, &["bookmark", "untrack", "pr-1@origin"]);
    shl.ok(&alice, &["bookmark", "delete", "pr-1"]);

    // `shl push` still pushes regular bookmarks.
    shl.ok(&alice, &["bookmark", "set", "main", "-r", "@"]);
    let local = shl.show(&alice, "@", "commit_id");
    shl.ok(&alice, &["push"]);
    assert_eq!(
        hex::encode(&server.state.lock().unwrap().bookmarks["main"]),
        local
    );

    // Bob untracks the proposal by hand.
    let (_, stderr) = shl.ok(&bob, &["pr", "untrack", "1"]);
    assert!(stderr.contains("Stopped tracking proposal #1"), "{stderr}");
    shl.fails(&bob, &["log", "-r", "pr-1@origin"]);
    assert!(!git_refs(&bob).contains("refs/remotes/origin/pr-1"));
    assert_eq!(tracking_file(&bob), None);

    // The server deletes the proposal (merged: its commits are on `main`
    // now): the next fetch untracks it and keeps the merged commits.
    server.delete_proposal("pr-1");
    let (_, stderr) = shl.ok(&alice, &["fetch"]);
    assert!(
        stderr.contains("Untracked proposal #1: pr-1 is gone from the server"),
        "{stderr}"
    );
    shl.fails(&alice, &["log", "-r", "pr-1@origin"]);
    assert!(!git_refs(&alice).contains("refs/remotes/origin/pr-1"));
    assert_eq!(tracking_file(&alice), None);
    assert_eq!(shl.show(&alice, "main", "description"), "local\n");
    assert_eq!(shl.show(&alice, "main-", "commit_id"), new_head);
}

/// When the server deletes a tracked proposal, local descendants of its
/// commits follow a rebase-merge onto the target bookmark (same change ID),
/// and fall back onto the proposal's base when it was closed.
#[test]
fn deleted_proposal_moves_local_descendants() {
    let server = MockServer::start();
    let tmp = TempDir::new("deleted");
    let shl = Shl::new(&tmp);
    let url = server.project_url();

    shl.ok(tmp.path(), &["init", "alice"]);
    let alice = tmp.path().join("alice");
    shl.ok(&alice, &["remote", "add", "origin", &url]);
    std::fs::write(alice.join("base.txt"), "base\n").unwrap();
    shl.ok(&alice, &["describe", "-m", "base"]);
    shl.ok(&alice, &["bookmark", "create", "main", "-r", "@"]);
    shl.ok(&alice, &["push", "-b", "main"]);
    let base = shl.show(&alice, "main", "commit_id");

    // Bob proposes #1 and #2.
    shl.ok(tmp.path(), &["clone", &url, "bob"]);
    let bob = tmp.path().join("bob");
    for (n, file) in [(1, "one.txt"), (2, "two.txt")] {
        shl.ok(&bob, &["new", "main", "-m", &format!("feature {n}")]);
        std::fs::write(bob.join(file), "x\n").unwrap();
        shl.ok(&bob, &["push", "--named", &format!("tmp{n}=@")]);
        server.move_bookmark_to_proposal(&format!("tmp{n}"), &format!("pr-{n}"));
    }

    // Alice builds on both.
    shl.ok(&alice, &["pr", "fetch", "1"]);
    shl.ok(&alice, &["pr", "fetch", "2"]);
    shl.ok(&alice, &["new", "pr-1@origin", "-m", "on one"]);
    shl.ok(&alice, &["new", "pr-2@origin", "-m", "on two"]);

    // The server rebase-merges #1 into `main` (Bob's rewritten commit stands
    // in for it) and closes #2.
    shl.ok(&bob, &["pr", "fetch", "1"]);
    shl.ok(
        &bob,
        &[
            "describe",
            "-r",
            "pr-1@origin",
            "-m",
            "feature 1 (merged)",
        ],
    );
    shl.ok(
        &bob,
        &["push", "--named", "merged=description(substring:\"feature 1 (merged)\")"],
    );
    let merged = {
        let mut state = server.state.lock().unwrap();
        let id = state.bookmarks.remove("merged").unwrap();
        state.bookmarks.insert("main".to_owned(), id.clone());
        state.proposals.clear();
        hex::encode(id)
    };

    let (_, stderr) = shl.ok(&alice, &["fetch"]);
    assert!(stderr.contains("Untracked proposal #1"), "{stderr}");
    assert!(stderr.contains("Untracked proposal #2"), "{stderr}");
    assert_eq!(tracking_file(&alice), None);
    assert_eq!(
        shl.show(&alice, "description(substring:\"on one\")-", "commit_id"),
        merged
    );
    assert_eq!(
        shl.show(&alice, "description(substring:\"on two\")-", "commit_id"),
        base
    );
    assert_eq!(
        shl.show(&alice, "description(substring:\"feature 2\")", "commit_id"),
        ""
    );
}

/// Alice's repository with `main` published and `@` a new empty change on
/// it.
fn published_repo(shl: &Shl, tmp: &TempDir, url: &str) -> PathBuf {
    shl.ok(tmp.path(), &["init", "alice"]);
    let alice = tmp.path().join("alice");
    shl.ok(&alice, &["remote", "add", "origin", url]);
    std::fs::write(alice.join("base.txt"), "base\n").unwrap();
    shl.ok(&alice, &["describe", "-m", "base"]);
    shl.ok(&alice, &["bookmark", "create", "main", "-r", "@"]);
    shl.ok(&alice, &["push", "-b", "main"]);
    alice
}

/// `shl pr` opens an anonymous proposal for a fresh stack and tracks it,
/// updates it after a rewrite (rule 1) and an extension (rule 2), opens
/// another with `--new`, and refuses an ambiguous stack (rule 4).
#[test]
fn smart_create_and_update() {
    let server = MockServer::start();
    let tmp = TempDir::new("smart");
    let shl = Shl::new(&tmp);
    let alice = published_repo(&shl, &tmp, &server.project_url());

    // Rule 3: a fresh stack opens an anonymous proposal, titled after its
    // change, and tracks it.
    shl.ok(&alice, &["describe", "-m", "feature one\n\nWhy it matters."]);
    std::fs::write(alice.join("one.txt"), "one\n").unwrap();
    let (stdout, stderr) = shl.ok(&alice, &["pr", "--web"]);
    assert!(
        stderr.contains("Created proposal #1: feature one (tracked as pr-1@origin)."),
        "{stderr}"
    );
    assert_eq!(stdout, format!("{}/-/proposals/1\n", server.project_url()));
    let proposal = server.rest_proposal(1);
    assert!(proposal.anonymous);
    assert_eq!(proposal.title, "feature one");
    assert_eq!(proposal.body, "Why it matters.");
    let head = shl.show(&alice, "@", "commit_id");
    assert_eq!(server.proposal("pr-1").unwrap(), head);
    assert_eq!(shl.show(&alice, "pr-1@origin", "commit_id"), head);
    assert!(tracking_file(&alice).unwrap().contains(&head));
    assert_eq!(
        server.state.lock().unwrap().bookmarks.keys().collect::<Vec<_>>(),
        ["main"]
    );

    // Rule 1: the proposal's commit stays mutable; amending it updates #1.
    std::fs::write(alice.join("one.txt"), "one, amended\n").unwrap();
    let (_, stderr) = shl.ok(&alice, &["pr"]);
    assert!(
        stderr.contains("Updated proposal #1: feature one (revision 2)."),
        "{stderr}"
    );
    let amended = shl.show(&alice, "@", "commit_id");
    assert_ne!(amended, head);
    assert_eq!(server.proposal("pr-1").unwrap(), amended);

    // Rule 2: a child extends #1.
    shl.ok(&alice, &["new", "-m", "feature two"]);
    std::fs::write(alice.join("two.txt"), "two\n").unwrap();
    let (_, stderr) = shl.ok(&alice, &["pr"]);
    assert!(
        stderr.contains("Updated proposal #1: feature one (revision 3)."),
        "{stderr}"
    );
    let two = shl.show(&alice, "@", "commit_id");
    assert_eq!(server.proposal("pr-1").unwrap(), two);

    // An empty `@` proposes `@-`, which is up to date.
    shl.ok(&alice, &["new"]);
    let (_, stderr) = shl.ok(&alice, &["pr"]);
    assert!(stderr.contains("Nothing changed."), "{stderr}");

    // `view` finds the proposal of `@`'s stack; `list` filters.
    let (stdout, _) = shl.ok(&alice, &["pr", "view"]);
    assert!(
        stdout.starts_with(
            "#1 feature one\nopen · alice wants to merge pr-1 into main · revision 3\n"
        ),
        "{stdout}"
    );
    assert!(stdout.contains("\n    Why it matters.\n"), "{stdout}");
    assert!(stdout.contains(" feature two\n"), "{stdout}");
    assert!(stdout.contains("  1. open   2 changes"), "{stdout}");
    let (stdout, _) = shl.ok(&alice, &["pr", "view", "1", "--web"]);
    assert_eq!(stdout, format!("{}/-/proposals/1\n", server.project_url()));
    let (stdout, _) = shl.ok(&alice, &["pr", "list", "--mine"]);
    assert_eq!(stdout, "#1     open    feature one  (pr-1 → main, by alice)\n");
    let (stdout, stderr) = shl.ok(&alice, &["pr", "list", "--state", "merged"]);
    assert_eq!(stdout, "");
    assert!(stderr.contains("No proposals."), "{stderr}");

    // `--new` opens another proposal although the stack contains #1.
    shl.ok(&alice, &["describe", "-m", "feature three"]);
    std::fs::write(alice.join("three.txt"), "three\n").unwrap();
    let (_, stderr) = shl.ok(&alice, &["pr", "--new", "-t", "Third"]);
    assert!(stderr.contains("Created proposal #2: Third"), "{stderr}");
    let three = shl.show(&alice, "@", "commit_id");
    assert_eq!(server.proposal("pr-2").unwrap(), three);
    assert_eq!(server.proposal("pr-1").unwrap(), two);
    assert_eq!(server.rest_proposal(2).body, "");

    // Rule 4: two tracked proposals in the stack are ambiguous; a number
    // picks one.
    shl.ok(&alice, &["new", "-m", "feature four"]);
    std::fs::write(alice.join("four.txt"), "four\n").unwrap();
    let stderr = shl.fails(&alice, &["pr"]);
    assert!(
        stderr.contains("Several tracked proposals are in the stack"),
        "{stderr}"
    );
    assert!(stderr.contains("#1, #2"), "{stderr}");
    assert_eq!(server.proposal("pr-2").unwrap(), three);
    let (_, stderr) = shl.ok(&alice, &["pr", "2"]);
    assert!(
        stderr.contains("Updated proposal #2: Third (revision 2)."),
        "{stderr}"
    );
    assert_eq!(
        server.proposal("pr-2").unwrap(),
        shl.show(&alice, "@", "commit_id")
    );

    // A stack without a title source needs `-t`.
    shl.ok(&alice, &["new", "main"]);
    std::fs::write(alice.join("untitled.txt"), "x\n").unwrap();
    let stderr = shl.fails(&alice, &["pr"]);
    assert!(stderr.contains("no description to use as the title"), "{stderr}");
}

/// Dry runs send nothing; `-b` pushes the bookmark and opens a proposal for
/// it, and proposing it again after moving it pushes to the same proposal.
#[test]
fn bookmark_proposal_and_dry_run() {
    let server = MockServer::start();
    let tmp = TempDir::new("bookmark");
    let shl = Shl::new(&tmp);
    let alice = published_repo(&shl, &tmp, &server.project_url());
    shl.ok(&alice, &["describe", "-m", "feature"]);
    std::fs::write(alice.join("feature.txt"), "feature\n").unwrap();
    shl.ok(&alice, &["bookmark", "create", "feat", "-r", "@"]);

    let writes = server.writes();
    let (_, stderr) = shl.ok(&alice, &["pr", "--dry-run"]);
    assert!(
        stderr.contains("Would create proposal \"feature\" (1 changes into main)."),
        "{stderr}"
    );
    let (_, stderr) = shl.ok(&alice, &["pr", "-b", "feat", "--dry-run"]);
    assert!(
        stderr.contains("Would create proposal \"feature\" (1 changes of bookmark feat into main)."),
        "{stderr}"
    );
    assert_eq!(server.writes(), writes);
    assert_eq!(tracking_file(&alice), None);
    assert!(server.state.lock().unwrap().rest.is_empty());

    let (_, stderr) = shl.ok(&alice, &["pr", "-b", "feat", "-t", "Feature"]);
    assert!(
        stderr.contains("Created proposal #1: Feature (bookmark feat)."),
        "{stderr}"
    );
    let head = shl.show(&alice, "feat", "commit_id");
    assert_eq!(
        hex::encode(&server.state.lock().unwrap().bookmarks["feat"]),
        head
    );
    let proposal = server.rest_proposal(1);
    assert!(!proposal.anonymous);
    assert_eq!(proposal.source_ref, "feat");
    assert_eq!(tracking_file(&alice), None);
    assert!(server.state.lock().unwrap().proposals.is_empty());

    shl.ok(&alice, &["new", "-m", "more"]);
    std::fs::write(alice.join("more.txt"), "more\n").unwrap();
    shl.ok(&alice, &["bookmark", "set", "feat", "-r", "@"]);
    let (_, stderr) = shl.ok(&alice, &["pr", "-b", "feat"]);
    assert!(stderr.contains("Bookmark feat is proposal #1."), "{stderr}");
    assert!(
        stderr.contains("Updated proposal #1: Feature (revision 2)."),
        "{stderr}"
    );
    assert_eq!(server.state.lock().unwrap().rest.len(), 1);
    assert_eq!(
        hex::encode(&server.state.lock().unwrap().bookmarks["feat"]),
        shl.show(&alice, "feat", "commit_id")
    );
}

/// `checkout` fetches and tracks an untracked proposal and starts a change on
/// a merge group's tip or the head; tracked proposal commits are mutable,
/// `trunk()` is not.
#[test]
fn checkout_groups() {
    let server = MockServer::start();
    let tmp = TempDir::new("checkout");
    let shl = Shl::new(&tmp);
    let url = server.project_url();
    let alice = published_repo(&shl, &tmp, &url);
    shl.ok(&alice, &["describe", "-m", "one"]);
    std::fs::write(alice.join("one.txt"), "one\n").unwrap();
    shl.ok(&alice, &["new", "-m", "two"]);
    std::fs::write(alice.join("two.txt"), "two\n").unwrap();
    let (_, stderr) = shl.ok(&alice, &["pr", "--cut", "@-"]);
    assert!(stderr.contains("Created proposal #1: one"), "{stderr}");
    let one = shl.show(&alice, "@-", "commit_id");
    let two = shl.show(&alice, "@", "commit_id");
    assert_eq!(
        server.rest_proposal(1).cuts,
        [shl.show(&alice, "@-", "change_id")]
    );

    shl.ok(tmp.path(), &["clone", &url, "bob"]);
    let bob = tmp.path().join("bob");
    let (_, stderr) = shl.ok(&bob, &["pr", "checkout", "1", "--group", "1"]);
    assert!(stderr.contains("Tracking proposal #1 as pr-1@origin"), "{stderr}");
    assert_eq!(shl.show(&bob, "@-", "commit_id"), one);
    assert!(tracking_file(&bob).unwrap().contains("number = 1"));
    shl.ok(&bob, &["pr", "checkout", "1"]);
    assert_eq!(shl.show(&bob, "@-", "commit_id"), two);
    let stderr = shl.fails(&bob, &["pr", "checkout", "1", "--group", "3"]);
    assert!(stderr.contains("Proposal #1 has 2 merge groups"), "{stderr}");

    shl.ok(&bob, &["describe", "-r", "pr-1@origin", "-m", "two, reworded"]);
    let stderr = shl.fails(&bob, &["describe", "-r", "main", "-m", "nope"]);
    assert!(stderr.contains("immutable"), "{stderr}");
}
