//! A mock of the Shelter protocol and of the REST API of proposals.
//!
//! It keeps every object it receives and answers `info`, the project, `view`,
//! `has`, `packs`, `push` (compare-and-swap of bookmarks and existing proposal
//! refs) and `fetch` (the requested refs and every object as one pack). Tests
//! stand in for the server's own proposal writes (create, rebase, delete) by
//! editing its refs directly.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc::Receiver;
use std::sync::mpsc::Sender;
use std::sync::mpsc::channel;
use std::time::Duration;
use std::time::Instant;

use bytes::Bytes;
use prost::Message as _;
use shelter_proto::ObjectKind;
use shelter_proto::pack;
use shelter_proto::pack::PackReader;
use shelter_proto::pack::PackWriter;
use shelter_proto::pb;
use shelter_proto::pb::ref_update_result::Outcome;
use tempfile::TempDir;

use super::Answer;
use super::Response;
use super::Shl;
use super::TOKEN;
use super::git;

pub const PROJECT: &str = "alice/demo";
/// Another project of the server, of which it knows only the proposals in
/// [`ServerState::others`].
pub const OTHER: &str = "bob/api";

impl Shl {
    /// The template `template` for the single revision `revset`.
    pub fn show(&self, cwd: &Path, revset: &str, template: &str) -> String {
        self.ok(cwd, &["log", "--no-graph", "-r", revset, "-T", template])
            .0
    }
}

pub fn git_refs(repo: &Path) -> String {
    String::from_utf8_lossy(&git(repo, &["show-ref"]).stdout).into_owned()
}

/// The tracked proposals of `repo`, by their Git refs, with their heads.
pub fn tracked(repo: &Path) -> BTreeMap<u64, String> {
    let refs = git_refs(repo);
    refs.lines()
        .filter_map(|line| {
            let (id, name) = line.split_once(' ')?;
            let number = name.strip_prefix("refs/remotes/origin/pr-")?.parse().ok()?;
            Some((number, id.to_owned()))
        })
        .collect()
}

#[derive(Default)]
pub struct ServerState {
    /// Every object received, by ID.
    pub objects: HashMap<Vec<u8>, (ObjectKind, Vec<u8>)>,
    /// Object IDs in the order they arrived (parents before children).
    pub order: Vec<Vec<u8>>,
    pub bookmarks: BTreeMap<String, Vec<u8>>,
    pub proposals: BTreeMap<String, Vec<u8>>,
    pub op_seq: u64,
    pub packs: u64,
    /// Pack IDs this server issued.
    pub uploaded: HashSet<String>,
    /// Proposals opened over REST.
    pub rest: Vec<MockProposal>,
    /// The states of other proposals, by number, for `GET proposals/{n}`.
    pub ended: BTreeMap<u64, &'static str>,
    /// The titles of the proposals of [`OTHER`], by number.
    pub others: BTreeMap<u64, String>,
    /// The project that has the proposal, by number, for those that another
    /// project of the same family has.
    pub elsewhere: BTreeMap<u64, &'static str>,
    /// The paths of the project's subprojects.
    pub subprojects: Vec<String>,
    pub links: Vec<MockLink>,
    pub tags: BTreeMap<String, Vec<u8>>,
    /// The restores from a backup ([`MockServer::restore`]).
    pub restores: Vec<pb::Restore>,
    /// The refs at the operations of the backups that it was restored from.
    pub restored_views: BTreeMap<u64, pb::View>,
    /// Lets visitors in, but not to the REST API.
    pub public: bool,
    /// The merged groups of each proposal: their changes, and where they landed.
    pub landed: BTreeMap<u64, Vec<(Vec<String>, String)>>,
    /// How many `depends_on` and `related` links each proposal has to
    /// projects that the user can't read.
    pub hidden_links: [u64; 2],
    /// The pack lists of the accepted anonymous creates.
    pub created_packs: Vec<Vec<String>>,
    /// Fail the next `POST proposals` with this error code.
    pub fail_next_create: Option<String>,
    /// Close the connection instead of answering the next successful
    /// `POST proposals` (a lost response).
    pub lose_next_create_response: bool,
    /// Close the connection without answering the current request.
    pub drop_response: bool,
    /// Has no links yet, like an older server.
    pub no_links: bool,
    /// Don't advertise the `proposals` capability.
    pub no_proposals: bool,
    /// Another project has the path by now.
    pub replaced: bool,
    /// Instead of `main`.
    pub default_bookmark: Option<String>,
    /// Instead of 1 GiB and 8 MiB.
    pub max_pack_sizes: Option<(u64, u64)>,
    /// Leave the commits below the `haves` out of a fetch, like the server.
    pub honors_haves: bool,
    /// The `haves` of each fetch.
    pub haves: Vec<Vec<Bytes>>,
    /// Close the connection after this part of the next fetch answer.
    pub cut_next_fetch: Option<f64>,
    /// End the next fetch with this abort record.
    pub abort_next_fetch: Option<(&'static str, &'static str)>,
    /// Close connections without an answer until then.
    pub down_until: Option<Instant>,
    /// Refuse fetches with an internal error.
    pub broken: bool,
    /// Refuse so many `has` requests and fetches, as others of the user run.
    pub busy: u32,
    /// Close the connection instead of answering the next push.
    pub lose_next_push_response: bool,
    /// Close the connection instead of answering the pack upload after so many.
    pub lose_upload_after: Option<u64>,
    /// The next request to this endpoint waits, once it has its answer.
    hold: Option<(&'static str, Sender<()>, Receiver<()>)>,
    /// Accept an update of a bookmark that is at its new target already.
    pub accept_unchanged: bool,
    /// The commits in each uploaded pack.
    pub pack_commits: BTreeMap<String, Vec<String>>,
    /// The packs that each push named.
    pub named_packs: Vec<Vec<String>>,
    /// The bases that each upload named.
    pub named_bases: Vec<Vec<String>>,
    /// Requests that change something (`METHOD path`).
    pub writes: Vec<String>,
    /// The descriptions of the pushes.
    pub descriptions: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct MockProposal {
    pub number: u64,
    pub title: String,
    pub body: String,
    pub state: String,
    pub anonymous: bool,
    pub source_ref: String,
    pub to_bookmark: String,
    pub cuts: Vec<String>,
    /// Heads of the recorded revisions.
    pub revisions: Vec<Vec<u8>>,
    /// How many of the merge groups are merged.
    pub merged: usize,
}

/// A link between two proposals, each a project path and a number.
pub struct MockLink {
    pub from: (String, u64),
    pub to: (String, u64),
    pub kind: String,
}

pub struct MockCommit {
    pub parents: Vec<Vec<u8>>,
    pub change_id: String,
    pub description: String,
}

impl ServerState {
    /// Stores the objects of `pack`, and gives its commits.
    pub fn ingest(&mut self, pack: &[u8]) -> Vec<String> {
        let mut commits = vec![];
        let mut reader = PackReader::new(pack).unwrap();
        while let Some(located) = reader.next_frame().unwrap() {
            let frame = located.frame;
            let base = frame.base.map(|base| self.objects[base].1.clone());
            let payload = frame.decode(base.as_deref(), 1 << 30).unwrap();
            if frame.kind == ObjectKind::Commit {
                commits.push(hex::encode(frame.id));
            }
            if self
                .objects
                .insert(frame.id.to_vec(), (frame.kind, payload))
                .is_none()
            {
                self.order.push(frame.id.to_vec());
            }
        }
        commits
    }

    pub fn commit(&self, id: &[u8]) -> Option<MockCommit> {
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

    pub fn rest_head(&self, proposal: &MockProposal) -> Option<Vec<u8>> {
        let refs = if proposal.anonymous {
            &self.proposals
        } else {
            &self.bookmarks
        };
        refs.get(&proposal.source_ref).cloned()
    }

    /// Records a revision for every proposal whose head moved.
    pub fn index_revisions(&mut self) {
        let heads: Vec<_> = self.rest.iter().map(|p| self.rest_head(p)).collect();
        for (proposal, head) in self.rest.iter_mut().zip(heads) {
            if let Some(head) = head
                && proposal.revisions.last() != Some(&head)
            {
                proposal.revisions.push(head);
            }
        }
    }

    pub fn summary(&self, proposal: &MockProposal) -> serde_json::Value {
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
            "revision": (!proposal.revisions.is_empty()).then_some(proposal.revisions.len()),
            "group_count": groups.len(),
            "merged_groups": proposal.merged.min(groups.len()),
            "next_group_mergeable": false,
            "gate_error": null,
        })
    }

    /// The stack `to_bookmark..head` along first parents, oldest first.
    pub fn stack(&self, proposal: &MockProposal) -> Vec<(Vec<u8>, MockCommit)> {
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

    /// The merge groups: the stack split after every cut; the first
    /// `proposal.merged` are merged.
    pub fn groups(&self, proposal: &MockProposal) -> Vec<serde_json::Value> {
        let landed = self.landed.get(&proposal.number).into_iter().flatten();
        let mut groups: Vec<_> = landed
            .map(|(change_ids, head)| {
                serde_json::json!({
                    "state": "merged",
                    "change_ids": change_ids,
                    "tip_commit_id": null,
                    "approved_by": [],
                    "merged_head_commit_id": head,
                })
            })
            .collect();
        let mut changes = vec![];
        let stack = self.stack(proposal);
        for (index, (id, commit)) in stack.iter().enumerate() {
            changes.push(commit.change_id.clone());
            if index + 1 == stack.len() || proposal.cuts.contains(&commit.change_id) {
                let merged = groups.len() < proposal.merged;
                groups.push(serde_json::json!({
                    "state": if merged { "merged" } else { "open" },
                    "change_ids": std::mem::take(&mut changes),
                    "tip_commit_id": (!merged).then(|| hex::encode(id)),
                    "approved_by": [],
                    "merged_head_commit_id": merged.then(|| hex::encode(id)),
                }));
            }
        }
        groups
    }

    pub fn detail(&self, proposal: &MockProposal) -> serde_json::Value {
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

    /// `POST …/proposals`. Like the server, an anonymous create accepts an
    /// empty pack list when the head is already there, and rejects pack IDs
    /// it didn't issue.
    pub fn create_proposal(
        &mut self,
        request: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        if let Some(code) = self.fail_next_create.take() {
            return Err(code);
        }
        let number = self.rest.len() as u64 + 1;
        let source = &request["source"];
        let (anonymous, source_ref) = if let Some(anonymous) = source.get("anonymous") {
            let head = hex::decode(anonymous["head_commit_id"].as_str().unwrap()).unwrap();
            let packs: Vec<String> = anonymous["packs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|pack| pack.as_str().unwrap().to_owned())
                .collect();
            if packs.iter().any(|pack| !self.uploaded.contains(pack)) {
                return Err("unknown_pack".to_owned());
            }
            if !self.has_commit(&head) {
                return Err("unknown_commit".to_owned());
            }
            self.created_packs.push(packs);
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
            merged: 0,
        });
        self.index_revisions();
        Ok(self.detail(&self.rest[number as usize - 1]))
    }

    pub fn title_of(&self, (path, number): &(String, u64)) -> Option<&str> {
        if path == OTHER {
            return self.others.get(number).map(String::as_str);
        }
        if self
            .elsewhere
            .get(number)
            .is_some_and(|holder| holder == path)
        {
            return Some("Elsewhere");
        }
        (path == PROJECT)
            .then(|| self.rest.get(*number as usize - 1))
            .flatten()
            .map(|proposal| proposal.title.as_str())
    }

    /// `GET …/proposals/{n}/links`; linked proposals with an even number
    /// have a failed check.
    pub fn links_of(&self, end: &(String, u64)) -> serde_json::Value {
        let show = |link: &MockLink, other: &(String, u64)| {
            serde_json::json!({
                "kind": link.kind,
                "path": other.0,
                "number": other.1,
                "title": self.title_of(other).unwrap(),
                "state": "open",
                "checks": other.1.is_multiple_of(2).then_some("failed"),
            })
        };
        let outgoing = self.links.iter().filter(|link| link.from == *end);
        let incoming = self.links.iter().filter(|link| link.to == *end);
        serde_json::json!({
            "outgoing": outgoing.map(|link| show(link, &link.to)).collect::<Vec<_>>(),
            "incoming": incoming.map(|link| show(link, &link.from)).collect::<Vec<_>>(),
            "hidden": { "depends_on": self.hidden_links[0], "related": self.hidden_links[1] },
        })
    }

    /// `POST …/proposals/{n}/links`, with the server's refusals.
    pub fn add_link(
        &mut self,
        from: (String, u64),
        request: &serde_json::Value,
    ) -> (&'static str, serde_json::Value) {
        let refuse = |status, code: &str| {
            let message = format!("refused by {code}");
            (
                status,
                serde_json::json!({"code": code, "message": message}),
            )
        };
        let (path, number) = request["to"].as_str().unwrap().rsplit_once('#').unwrap();
        let number = number.parse().unwrap();
        // Any project of a family finds the proposal in the one that has it.
        let path = match (path, self.elsewhere.get(&number)) {
            ("" | PROJECT, Some(holder)) => holder,
            ("", None) => PROJECT,
            (path, _) => path,
        };
        let to = (path.to_owned(), number);
        if self.title_of(&to).is_none() {
            return refuse("404 Not Found", "proposal_not_found");
        }
        if (self.links.iter()).any(|link| link.from == from && link.to == to) {
            return refuse("409 Conflict", "link_exists");
        }
        self.links.push(MockLink {
            from: from.clone(),
            to,
            kind: request["kind"].as_str().unwrap().to_owned(),
        });
        ("201 Created", self.links_of(&from))
    }

    /// The REST API under `/api/v1/projects/{PROJECT}/`.
    pub fn rest(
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
        // Like the server, it names the project that has the proposal, in the
        // answer about its links too: `pr view` asks for both at once.
        let elsewhere = self.elsewhere.clone();
        let missing = |n: &str| {
            let (status, mut error) = not_found();
            if let Some(path) = n.parse().ok().and_then(|n| elsewhere.get(&n)) {
                let message = format!("proposal #{n} is in {path}, not in {PROJECT}");
                error["message"] = message.into();
            }
            (status, error)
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
                (
                    "200 OK",
                    serde_json::json!({"proposals": proposals, "more": false}),
                )
            }
            ("POST", ["proposals"]) => {
                match self.create_proposal(&serde_json::from_slice(body).unwrap()) {
                    Ok(detail) => {
                        self.drop_response = std::mem::take(&mut self.lose_next_create_response);
                        ("201 Created", detail)
                    }
                    Err(code) => (
                        "409 Conflict",
                        serde_json::json!({"code": code, "message": "create failed"}),
                    ),
                }
            }
            ("GET", ["proposals", n]) => {
                let number: u64 = n.parse().unwrap();
                if let Some(state) = self.ended.get(&number) {
                    let proposal = MockProposal {
                        number,
                        state: (*state).to_owned(),
                        anonymous: true,
                        source_ref: format!("pr-{number}"),
                        to_bookmark: "main".to_owned(),
                        ..MockProposal::default()
                    };
                    return ("200 OK", self.detail(&proposal));
                }
                match find(n).and_then(|i| self.rest.get(i)) {
                    Some(proposal) => ("200 OK", self.detail(proposal)),
                    None => missing(n),
                }
            }
            ("GET" | "POST", ["proposals", n, "links"]) if !self.no_links => {
                let Some(index) = find(n).filter(|i| *i < self.rest.len()) else {
                    return missing(n);
                };
                let end = (PROJECT.to_owned(), index as u64 + 1);
                if method == "POST" {
                    self.add_link(end, &serde_json::from_slice(body).unwrap())
                } else {
                    ("200 OK", self.links_of(&end))
                }
            }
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

    /// The commits that the refs reach.
    pub fn published(&self) -> HashSet<Vec<u8>> {
        let mut heads: Vec<_> = (self.bookmarks.values().chain(self.proposals.values()))
            .cloned()
            .collect();
        let mut published = HashSet::new();
        while let Some(id) = heads.pop() {
            if let Some(commit) = self.commit(&id)
                && published.insert(id)
            {
                heads.extend(commit.parents);
            }
        }
        published
    }

    pub fn has_commit(&self, id: &[u8]) -> bool {
        self.objects
            .get(id)
            .is_some_and(|(kind, _)| *kind == ObjectKind::Commit)
    }

    pub fn refs(refs: &BTreeMap<String, Vec<u8>>) -> Vec<pb::Ref> {
        refs.iter()
            .map(|(name, id)| pb::Ref {
                name: name.clone(),
                target: Some(target(id)),
            })
            .collect()
    }

    pub fn view(&self) -> pb::View {
        pb::View {
            op_seq: self.op_seq,
            bookmarks: Self::refs(&self.bookmarks),
            tags: Self::refs(&self.tags),
            proposals: Self::refs(&self.proposals),
            restores: self.restores.clone(),
        }
    }

    pub fn fetch(&mut self, request: &pb::FetchRequest) -> Vec<u8> {
        self.haves.push(request.haves.clone());
        let partial = !request.bookmarks.is_empty();
        let mut view = self.view();
        view.bookmarks
            .retain(|r| !partial || request.bookmarks.contains(&r.name));
        view.proposals
            .retain(|r| request.proposals.contains(&r.name));
        let mut out = pb::FetchResponseHeader {
            view: Some(view),
            partial,
        }
        .encode_length_delimited_to_vec();
        let mut left_out = HashSet::new();
        if self.honors_haves {
            let mut known: Vec<Vec<u8>> = request.haves.iter().map(|id| id.to_vec()).collect();
            while let Some(id) = known.pop() {
                if let Some(commit) = self.commit(&id)
                    && left_out.insert(id)
                {
                    known.extend(commit.parents);
                }
            }
        }
        let mut writer = PackWriter::new();
        for id in self.order.iter().filter(|id| !left_out.contains(*id)) {
            let (kind, payload) = &self.objects[id];
            writer.push_object(*kind, id, payload, None, 3).unwrap();
        }
        if let Some((code, message)) = self.abort_next_fetch.take() {
            // In place of the first frame.
            out.extend_from_slice(&writer.finish_to_vec().0[..pack::HEADER_LEN]);
            out.extend_from_slice(&pack::abort_record(code, message));
        } else {
            out.extend_from_slice(&writer.finish_to_vec().0);
        }
        out
    }

    pub fn push(&mut self, request: &pb::PushRequest) -> pb::PushResponse {
        self.descriptions.push(request.description.clone());
        self.named_packs.push(request.packs.clone());
        self.drop_response = std::mem::take(&mut self.lose_next_push_response);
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
                let (outcome, message) = if self.accept_unchanged && actual == update.new_target {
                    (Outcome::Updated, String::new())
                } else if actual != update.expected {
                    (Outcome::Stale, String::new())
                } else if new.as_ref().is_some_and(|id| !self.has_commit(id)) {
                    (Outcome::Invalid, "missing commit".to_owned())
                } else if kind == pb::RefKind::Proposal && (actual.is_none() || new.is_none()) {
                    (Outcome::Invalid, "can't create or delete".to_owned())
                } else if kind == pb::RefKind::Bookmark
                    && shelter_proto::refs::is_reserved_bookmark_name(&update.name)
                {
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
            restores: self.restores.clone(),
        }
    }
}

/// What a server has at some time.
pub struct Backup {
    objects: HashMap<Vec<u8>, (ObjectKind, Vec<u8>)>,
    order: Vec<Vec<u8>>,
    rest: Vec<MockProposal>,
    view: pb::View,
    refs: [BTreeMap<String, Vec<u8>>; 3],
}

pub fn target(id: &[u8]) -> pb::RefTarget {
    pb::RefTarget {
        terms: vec![Bytes::copy_from_slice(id)],
    }
}

pub struct MockServer {
    pub http: super::MockServer,
    pub state: Arc<Mutex<ServerState>>,
}

impl MockServer {
    pub fn start() -> Self {
        let state = Arc::new(Mutex::new(ServerState::default()));
        let http = super::MockServer::start({
            let state = state.clone();
            move |_, request| {
                let down = state.lock().unwrap().down_until;
                if down.is_some_and(|until| Instant::now() < until) {
                    return None;
                }
                let visits = state.lock().unwrap().public
                    && !request.target.starts_with("/api/v1/")
                    && !request.target.contains("op=");
                let response = if request.authorized || visits {
                    handle(&state, &request.method, &request.target, &request.body)
                } else {
                    super::unauthorized()
                };
                let fetch = request.target.contains("/fetch");
                let (cut, hold) = {
                    let mut state = state.lock().unwrap();
                    if std::mem::take(&mut state.drop_response) {
                        return None;
                    }
                    let path = request.target.split('?').next().unwrap_or_default();
                    let hold = state.hold.take_if(|(held, ..)| path.ends_with(*held));
                    let cut = fetch.then(|| state.cut_next_fetch.take()).flatten();
                    (cut, hold)
                };
                if let Some((_, arrived, go)) = hold {
                    arrived.send(()).unwrap();
                    let _ = go.recv();
                }
                let cut = cut.map(|part| (response.2.len() as f64 * part) as usize);
                Some(Answer { response, cut })
            }
        });
        Self { http, state }
    }

    /// Makes the next fetch wait once the server has decided on its answer,
    /// until [`Held::release`].
    pub fn hold_next_fetch(&self) -> Held {
        self.hold_next("/fetch")
    }

    /// Like [`Self::hold_next_fetch`], for the endpoint `path`.
    pub fn hold_next(&self, path: &'static str) -> Held {
        let (arrived, waiting) = channel();
        let (release, go) = channel();
        self.state.lock().unwrap().hold = Some((path, arrived, go));
        Held { waiting, release }
    }

    pub fn bookmark(&self, name: &str) -> Option<String> {
        let state = self.state.lock().unwrap();
        state.bookmarks.get(name).map(hex::encode)
    }

    pub fn project_url(&self) -> String {
        format!("{}/{PROJECT}", self.http.url)
    }

    /// Turns bookmark `bookmark` into proposal ref `proposal`, like the
    /// server's create (or rebase) of an anonymous proposal.
    pub fn move_bookmark_to_proposal(&self, bookmark: &str, proposal: &str) {
        let mut state = self.state.lock().unwrap();
        let id = state.bookmarks.remove(bookmark).unwrap();
        state.proposals.insert(proposal.to_owned(), id);
        state.op_seq += 1;
    }

    pub fn proposal(&self, name: &str) -> Option<String> {
        self.state
            .lock()
            .unwrap()
            .proposals
            .get(name)
            .map(hex::encode)
    }

    /// Merges or closes proposal `#number`.
    pub fn end_proposal(&self, number: u64, end: &'static str) {
        let mut state = self.state.lock().unwrap();
        state.proposals.remove(&format!("pr-{number}")).unwrap();
        state.ended.insert(number, end);
        state.op_seq += 1;
    }

    pub fn back_up(&self) -> Backup {
        let state = self.state.lock().unwrap();
        Backup {
            objects: state.objects.clone(),
            order: state.order.clone(),
            rest: state.rest.clone(),
            view: state.view(),
            refs: [&state.bookmarks, &state.tags, &state.proposals].map(Clone::clone),
        }
    }

    /// Loses all that came after `backup`, and goes on from it.
    pub fn restore(&self, backup: Backup) {
        let mut state = self.state.lock().unwrap();
        let op_seq = backup.view.op_seq;
        let id = Bytes::from(vec![state.restores.len() as u8 + 1; 16]);
        state.restores = backup.view.restores.clone();
        state.restores.push(pb::Restore { id, op_seq });
        state.restored_views.insert(op_seq, backup.view);
        state.op_seq = op_seq;
        state.objects = backup.objects;
        state.order = backup.order;
        state.rest = backup.rest;
        [state.bookmarks, state.tags, state.proposals] = backup.refs;
    }

    pub fn rest_proposal(&self, number: u64) -> MockProposal {
        self.state.lock().unwrap().rest[number as usize - 1].clone()
    }

    pub fn writes(&self) -> Vec<String> {
        self.state.lock().unwrap().writes.clone()
    }
}

/// A request that [`MockServer::hold_next`] stops.
pub struct Held {
    waiting: Receiver<()>,
    release: Sender<()>,
}

impl Held {
    /// Waits until the server has the answer.
    pub fn wait(&self) {
        self.waiting.recv_timeout(Duration::from_secs(60)).unwrap();
    }

    pub fn release(self) {
        self.release.send(()).unwrap();
    }
}

pub fn handle(state: &Mutex<ServerState>, method: &str, target: &str, body: &[u8]) -> Response {
    const PROTOBUF: &str = "application/x-protobuf";
    let ok = |message: Vec<u8>| ("200 OK", PROTOBUF, message);
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let project_prefix = format!("/api/shelter/v1/projects/{PROJECT}");
    let rest_prefix = format!("/api/v1/projects/{PROJECT}/");
    let mut state = state.lock().unwrap();
    if method != "GET" && !path.ends_with("/has") && !path.ends_with("/fetch") {
        state.writes.push(format!("{method} {path}"));
    }
    if let Some(resource) = path.strip_prefix(&rest_prefix) {
        let (status, json) = state.rest(method, resource, query, body);
        return (
            status,
            "application/json",
            serde_json::to_vec(&json).unwrap(),
        );
    }
    let id = if state.replaced { 8 } else { 7 };
    let guard = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("project_id="));
    if path.starts_with(&project_prefix)
        && guard.is_some_and(|guard| guard != hex::encode([id; 16]))
    {
        let error = pb::Error {
            code: "project_id_mismatch".into(),
            message: "another project".into(),
        };
        return ("409 Conflict", PROTOBUF, error.encode_to_vec());
    }
    match (method, path) {
        ("GET", "/api/shelter/v1/info") => {
            let capabilities: &[&str] = if state.no_proposals {
                &["abort-record"]
            } else {
                &["abort-record", "proposals", "scheduled-deletion"]
            };
            let mut info = super::server_info(capabilities);
            if let Some((pack, inline)) = state.max_pack_sizes {
                (info.max_pack_size, info.max_inline_pack_size) = (pack, inline);
            }
            ok(info.encode_to_vec())
        }
        ("GET", path) if path == project_prefix => ok(pb::ProjectInfo {
            path: PROJECT.into(),
            project_id: Bytes::from(vec![id; 16]),
            object_format: Some(super::git_format()),
            default_bookmark: state.default_bookmark.clone().unwrap_or("main".into()),
            subprojects: state.subprojects.clone(),
            op_seq: state.op_seq,
            restores: state.restores.clone(),
            ..Default::default()
        }
        .encode_to_vec()),
        ("DELETE", path) if path == project_prefix => (
            "202 Accepted",
            PROTOBUF,
            pb::ProjectDeletion {
                delete_at_millis: 1_800_000_000_000,
            }
            .encode_to_vec(),
        ),
        (method, path) if path.starts_with(&format!("{project_prefix}/")) => {
            let endpoint = &path[project_prefix.len() + 1..];
            match (method, endpoint) {
                ("GET", "view") => {
                    let at = query.split('&').find_map(|pair| pair.strip_prefix("op="));
                    match at.map(|at| at.parse().unwrap()) {
                        None => ok(state.view().encode_to_vec()),
                        Some(at) => ok(state.restored_views[&at].encode_to_vec()),
                    }
                }
                ("POST", "fetch" | "has") if state.busy > 0 => {
                    state.busy -= 1;
                    let error = pb::Error {
                        code: "uploads_busy".into(),
                        message: "you have too many fetches running".into(),
                    };
                    (
                        "503 Service Unavailable",
                        "application/x-protobuf",
                        error.encode_to_vec(),
                    )
                }
                ("POST", "has") => {
                    let request = pb::HasRequest::decode(body).unwrap();
                    let mut bitmap = vec![0u8; request.commit_ids.len().div_ceil(8)];
                    let published = state.published();
                    for (i, id) in request.commit_ids.iter().enumerate() {
                        if published.contains(&id[..]) {
                            bitmap[i / 8] |= 1 << (i % 8);
                        }
                    }
                    ok(pb::HasResponse {
                        bitmap: Bytes::from(bitmap),
                    }
                    .encode_to_vec())
                }
                ("POST", "packs") => {
                    if state.lose_upload_after == Some(state.packs) {
                        state.lose_upload_after = None;
                        state.drop_response = true;
                    }
                    let bases = query
                        .split('&')
                        .filter_map(|pair| pair.strip_prefix("base="));
                    state.named_bases.push(bases.map(str::to_owned).collect());
                    let commits = state.ingest(body);
                    state.packs += 1;
                    let pack_id = format!("pack-{}", state.packs);
                    state.pack_commits.insert(pack_id.clone(), commits);
                    state.uploaded.insert(pack_id);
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
                ("POST", "fetch") if state.broken => (
                    "500 Internal Server Error",
                    "text/plain",
                    b"broken".to_vec(),
                ),
                ("POST", "fetch") => {
                    let request = pb::FetchRequest::decode(body).unwrap();
                    (
                        "200 OK",
                        "application/x-shelter-fetch",
                        state.fetch(&request),
                    )
                }
                _ => ("404 Not Found", "text/plain", b"not found".to_vec()),
            }
        }
        _ => ("404 Not Found", "text/plain", b"not found".to_vec()),
    }
}

/// Alice's repository with `main` published and `@` a new empty change on
/// it.
pub fn published_repo(shl: &Shl, tmp: &TempDir, url: &str) -> PathBuf {
    shl.ok(tmp.path(), &["init", "alice"]);
    let alice = tmp.path().join("alice");
    shl.ok(&alice, &["remote", "add", "origin", url]);
    std::fs::write(alice.join("base.txt"), "base\n").unwrap();
    shl.ok(&alice, &["describe", "-m", "base"]);
    shl.ok(&alice, &["bookmark", "create", "main", "-r", "@"]);
    shl.ok(&alice, &["push", "-b", "main"]);
    alice
}

/// Bob's clone of the project at `url`.
pub fn clone(shl: &Shl, tmp: &TempDir, url: &str) -> PathBuf {
    shl.ok(tmp.path(), &["clone", url, "bob"]);
    tmp.path().join("bob")
}

/// A server with [`published_repo`].
pub fn published() -> (MockServer, TempDir, Shl, PathBuf) {
    let server = MockServer::start();
    let tmp = shelter_testing::temp_dir();
    let shl = Shl::new(tmp.path(), Some(TOKEN));
    let alice = published_repo(&shl, &tmp, &server.project_url());
    (server, tmp, shl, alice)
}
