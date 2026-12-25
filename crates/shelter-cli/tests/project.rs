//! End-to-end tests of `shl project` against an in-process mock server that
//! keeps the state the commands change.

mod common;

use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;

use common::MockServer;
use common::Request;
use common::Response;
use common::Shl;
use common::TOKEN;
use prost::Message as _;
use serde_json::Value;
use serde_json::json;

const PROJECT: &str = "alice/web";
const HIDDEN: &str = "alice/secret";

#[derive(Default)]
struct State {
    /// Username, role, and whether the invite is open.
    people: Vec<(String, String, bool)>,
    /// The caller maintains the project, but is no admin.
    maintainer: bool,
    /// The caller owns the project.
    owner: bool,
    /// The projects the caller is invited to.
    invites: Vec<String>,
    /// The changes requested over the REST API.
    writes: Vec<String>,
}

struct Mock {
    server: MockServer,
    state: Arc<Mutex<State>>,
}

impl Mock {
    fn start(state: State) -> Self {
        let state = Arc::new(Mutex::new(state));
        let server = MockServer::start({
            let state = state.clone();
            move |_, request| Some(handle(&mut state.lock().unwrap(), request))
        });
        Self { server, state }
    }

    fn url(&self, project: &str) -> String {
        format!("{}/{project}", self.server.url)
    }

    fn writes(&self) -> Vec<String> {
        std::mem::take(&mut self.state.lock().unwrap().writes)
    }
}

fn reply(status: &'static str, body: &Value) -> Response {
    (status, "application/json", serde_json::to_vec(body).unwrap())
}

fn refuse(status: &'static str, code: &str) -> Response {
    reply(status, &json!({ "code": code, "message": code.replace('_', " ") }))
}

fn person((username, role, pending): &(String, String, bool)) -> Value {
    json!({
        "id": "collab_1",
        "username": username,
        "displayName": username.to_uppercase(),
        "avatarUrl": null,
        "role": role,
        "pendingInvite": pending,
    })
}

fn handle(state: &mut State, request: &Request) -> Response {
    assert!(request.authorized, "{} {}", request.method, request.target);
    let (method, path) = (request.method.as_str(), request.target.as_str());
    if path == "/api/shelter/v1/info" {
        let info = common::server_info(&[]);
        return ("200 OK", "application/x-protobuf", info.encode_to_vec());
    }
    let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
    if method != "GET" {
        state.writes.push(format!("{method} {path} {body}"));
    }
    if let Some(id) = path.strip_prefix("/api/v1/user/project-invites") {
        if method == "GET" {
            let invites = state.invites.iter().enumerate().map(|(at, path)| {
                json!({
                    "id": format!("invite_{at}"),
                    "path": path,
                    "role": "maintainer",
                    "createdAt": "2026-12-01T10:00:00Z",
                })
            });
            return reply("200 OK", &invites.collect());
        }
        let at: usize = id.strip_prefix("/invite_").unwrap().parse().unwrap();
        state.invites.remove(at);
        return ("204 No Content", "text/plain", Vec::new());
    }
    let Some(resource) = path.strip_prefix(&format!("/api/v1/projects/{PROJECT}/collaborators"))
    else {
        return refuse("404 Not Found", "project_not_found");
    };
    if resource == "/@me" {
        return if state.owner {
            refuse("409 Conflict", "is_owner")
        } else {
            ("204 No Content", "text/plain", Vec::new())
        };
    }
    if method == "GET" {
        let owner = json!({ "username": "alice", "displayName": "Alice\u{1b}[31m", "avatarUrl": null });
        let people: Vec<_> = state.people.iter().map(person).collect();
        return reply("200 OK", &json!({ "owner": owner, "people": people, "canManage": true }));
    }
    if state.maintainer {
        return refuse("403 Forbidden", "forbidden");
    }
    let role = || body["role"].as_str().unwrap().to_owned();
    if method == "POST" {
        let username = body["username"].as_str().unwrap().to_owned();
        state.people.push((username, role(), true));
        return reply("201 Created", &person(state.people.last().unwrap()));
    }
    let Some(at) = state.people.iter().position(|(name, ..)| resource[1..] == **name) else {
        return refuse("404 Not Found", "collaborator_not_found");
    };
    match method {
        "PATCH" => {
            state.people[at].1 = role();
            reply("200 OK", &person(&state.people[at]))
        }
        "DELETE" => reply("200 OK", &person(&state.people.remove(at))),
        _ => refuse("404 Not Found", "not_found"),
    }
}

fn shl(dir: &Path) -> Shl {
    Shl::new(dir, Some(TOKEN))
}

#[test]
fn collaborators_are_listed_invited_changed_and_removed() {
    let mock = Mock::start(State {
        people: vec![("bob".into(), "maintainer".into(), false)],
        ..State::default()
    });
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let shl = shl(dir);
    let url = mock.url(PROJECT);
    let run = |args: &[&str]| shl.ok(dir, &[&["project", "collaborators"], args].concat()).1;

    let stderr = run(&["invite", "@carol", &url]);
    assert!(stderr.contains("Invited @carol to alice/web as contributor"), "{stderr}");
    assert!(stderr.contains(&format!("shl project invites accept {url}")), "{stderr}");
    let stderr = run(&["role", "carol", "admin", &url]);
    assert!(stderr.contains("The invite of @carol is now admin on alice/web"), "{stderr}");

    let (stdout, _) = shl.ok(dir, &["project", "collaborators", "list", &url]);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines,
        [
            "USER   ROLE             NAME",
            "alice  owner            Alice[31m",
            "bob    maintainer       BOB",
            "carol  admin (invited)  CAROL",
        ]
    );

    let stderr = run(&["remove", "@carol", &url]);
    assert!(stderr.contains("Cancelled the invite of @carol to alice/web"), "{stderr}");
    let stderr = run(&["remove", "bob", &url]);
    assert!(stderr.contains("Removed @bob from alice/web"), "{stderr}");
    let resource = "/api/v1/projects/alice/web/collaborators";
    assert_eq!(
        mock.writes(),
        [
            format!("POST {resource} {}", json!({ "username": "carol", "role": "contributor" })),
            format!("PATCH {resource}/carol {}", json!({ "role": "admin" })),
            format!("DELETE {resource}/carol null"),
            format!("DELETE {resource}/bob null"),
        ]
    );

    let stderr = shl.fails(dir, &["project", "collaborators", "remove", "bob", &url]);
    assert!(stderr.contains("collaborator_not_found"), "{stderr}");
    let stderr = shl.fails(dir, &["project", "collaborators", "role", "bob", "owner", &url]);
    assert!(stderr.contains("maintainer"), "{stderr}");
}

#[test]
fn refusals_reach_the_user() {
    let mock = Mock::start(State {
        people: vec![("bob".into(), "maintainer".into(), false)],
        maintainer: true,
        owner: true,
        ..State::default()
    });
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let shl = shl(dir);
    let fails = |args: &[&str], project: &str| {
        let url = mock.url(project);
        shl.fails(dir, &[&["project", "collaborators"], args, &[&url]].concat())
    };
    let commands: [&[&str]; 5] = [
        &["list"],
        &["invite", "carol"],
        &["role", "bob", "admin"],
        &["remove", "bob"],
        &["leave", "--yes"],
    ];
    for args in &commands[1..4] {
        let stderr = fails(args, PROJECT);
        assert!(stderr.contains("`forbidden`, HTTP 403"), "{args:?}: {stderr}");
    }
    let stderr = fails(commands[4], PROJECT);
    assert!(stderr.contains("is_owner"), "{stderr}");
    for args in commands {
        let stderr = fails(args, HIDDEN);
        assert!(stderr.contains("alice/secret does not exist"), "{args:?}: {stderr}");
    }
}

#[test]
fn leaving_asks_first() {
    let mock = Mock::start(State::default());
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let shl = shl(dir);
    let url = mock.url(PROJECT);
    let leave = ["project", "collaborators", "leave", &url];

    let stderr = shl.fails(dir, &leave);
    assert!(stderr.contains("pass --yes"), "{stderr}");
    let refused = shl.interactive().run_with_stdin(dir, &leave, "n\n");
    assert!(!refused.status.success());
    assert!(mock.writes().is_empty());

    let left = "DELETE /api/v1/projects/alice/web/collaborators/@me null";
    let (_, stderr) = shl.interactive().ok_with_stdin(dir, &leave, "y\n");
    assert!(stderr.contains("Left alice/web"), "{stderr}");
    assert_eq!(mock.writes(), [left]);
    shl.ok(dir, &["project", "collaborators", "leave", &url, "--yes"]);
    assert_eq!(mock.writes(), [left]);
}

#[test]
fn invites_are_listed_accepted_and_declined() {
    let mock = Mock::start(State {
        invites: vec![HIDDEN.into(), "nea/api".into()],
        ..State::default()
    });
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let shl = shl(dir);
    let list = ["project", "invites", "list", "--server", &mock.server.url];

    let (stdout, _) = shl.ok(dir, &list);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines[1..], [
        "alice/secret  maintainer  2026-12-01",
        "nea/api       maintainer  2026-12-01",
    ]);
    let (_, stderr) = shl.ok(dir, &["project", "invites", "decline", &mock.url("nea/api")]);
    assert!(stderr.contains("Declined the invite to nea/api"), "{stderr}");
    let (_, stderr) = shl.ok(dir, &["project", "invites", "accept", &mock.url(HIDDEN)]);
    assert!(stderr.contains("Joined alice/secret as maintainer"), "{stderr}");
    assert_eq!(
        mock.writes(),
        [
            r#"POST /api/v1/user/project-invites/invite_1 {"accept":false}"#,
            r#"POST /api/v1/user/project-invites/invite_0 {"accept":true}"#,
        ]
    );
    let stderr = shl.fails(dir, &["project", "invites", "accept", &mock.url(HIDDEN)]);
    assert!(stderr.contains("no open invite"), "{stderr}");
    let (_, stderr) = shl.ok(dir, &list);
    assert!(stderr.contains("No open invites"), "{stderr}");
}
