//! Fixing a wrong hash that CI found: what each viewer gets to see, and where the change goes.

use sea_orm::ConnectionTrait as _;
use serde_json::{Value, json};
use treat::axum::http::StatusCode;

use super::ci_output::web_with_private_input;
use super::fixture::ProjectFixture;
use super::objects::Objects;
use super::{TestUser, execute};
use crate::server::enums::ProjectVisibility;
use crate::server::proposals::rows;
use crate::server::proposals::wrong_hash::{HashChange, HashFixes, fix, fixes};
use crate::server::query::statement;

const WANTED: &str = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
const FOUND: &str = "sha256-Vy1rq5AaRuLzOxct8nz4T6wlgyUR7zLU309k9mBC768=";

/// The hash that has only the digit.
fn digits(digit: char) -> String {
    format!("sha256-{}A=", digit.to_string().repeat(42))
}

fn package(hash: &str) -> String {
    format!(
        "{{ fetch }}:\nfetch {{\n  owner = \"acme\"; repo = \"tool\"; rev = \"v1\";\n  hash = \"{hash}\";\n}}\n"
    )
}

fn change() -> HashChange {
    HashChange {
        file: "package.nix".into(),
        line: 4,
        old: WANTED.into(),
        new: FOUND.into(),
    }
}

/// The build graph of a run whose fetch VM found other hashes, as a job stores it.
fn graph(hashes: &[(&str, &str)]) -> String {
    let wrong = hashes.iter().map(|(wanted, found)| {
        json!({ "name": "source", "url": "https://github.com/acme/tool/archive/v1.tar.gz",
                "wanted": wanted, "found": found })
    });
    json!({
        "summary": { "total": 0, "running": 0, "succeeded": 0, "failed": 0, "substituted": 0,
                     "truncatedNodes": false },
        "nodes": [], "diagnostics": [],
        "wrongHashes": wrong.collect::<Vec<_>>(),
    })
    .to_string()
}

/// A failed job of `kind` for `commit` and `system`, of the bookmark `main` or the proposal `number`.
async fn failed_on(
    f: &ProjectFixture,
    system: &str,
    (kind, number): (&str, Option<i64>),
    commit: &[u8],
    graph: String,
) -> i64 {
    let project = rows::project_id(&*f.project().await);
    let insert =
        "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, status, log, bookmark,
             proposal_number, build_graph, target_system)
         VALUES (?, ?, hex(randomblob(8)), ?, 'failed', '', 'main', ?, ?, ?) RETURNING id";
    let values: [sea_orm::Value; 6] = [
        project.as_str().into(),
        kind.into(),
        hex::encode(commit).into(),
        number.into(),
        graph.into(),
        system.into(),
    ];
    let row = f.state.db.query_one_raw(statement(insert, values)).await;
    row.unwrap().unwrap().try_get_by_index(0).unwrap()
}

/// The same with [`WANTED`].
async fn failed(f: &ProjectFixture, of: (&str, Option<i64>), commit: &[u8]) -> i64 {
    failed_on(f, "x86_64-linux", of, commit, graph(&[(WANTED, FOUND)])).await
}

async fn seen(f: &ProjectFixture, viewer: &TestUser, job: i64) -> HashFixes {
    fixes(&f.state, &viewer.user, f.path, job).await.unwrap()
}

async fn text(f: &ProjectFixture, commit: &str, file: &str) -> Value {
    let (status, body) = f.get(&f.alice, &format!("files/{commit}/{file}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["file"]["text"].clone()
}

#[tokio::test]
async fn a_right_hash_goes_to_the_proposal_of_who_may_push_there() {
    let f = ProjectFixture::new("alice/web").await;
    let trunk = f.push_files(&[("README", "hi")]).await;
    let mut objects = Objects::new();
    let files = [("README", "hi"), ("package.nix", &package(WANTED))];
    let head = objects.commit_files(2, &[&trunk], "package", &files);
    let source = f.anonymous(objects, &head).await;
    f.propose(&f.bob, json!({ "title": "Package", "source": source }))
        .await;
    let job = failed(&f, ("proposal", Some(1)), &head).await;

    // The author and a maintainer may push; a reader only sees what is wrong.
    for (viewer, target) in [(&f.alice, true), (&f.bob, true), (&f.carol, false)] {
        let seen = seen(&f, viewer, job).await;
        assert_eq!(
            seen.target.is_some_and(|target| target == "proposal #1"),
            target
        );
        let [found] = &seen.fixes[..] else {
            panic!("{:?}", seen.fixes)
        };
        assert_eq!(
            (found.change.as_ref(), &found.note),
            (Some(&change()), &None)
        );
        assert_eq!(found.hash.found, FOUND);
    }
    let refused = fix(&f.state, &f.carol.user, f.path, job, &[change()]).await;
    assert_eq!(refused.unwrap_err().status, StatusCode::FORBIDDEN);
    // Only what CI found can be written, and only there.
    for other in [
        HashChange {
            new: WANTED.replace('A', "B"),
            ..change()
        },
        HashChange {
            file: "README".into(),
            ..change()
        },
    ] {
        let refused = fix(&f.state, &f.bob.user, f.path, job, &[other]).await;
        assert_eq!(refused.unwrap_err().code, "stale_state");
    }

    let saved = fix(&f.state, &f.bob.user, f.path, job, &[change()])
        .await
        .unwrap();
    let revisions = f.revisions(1).await;
    assert_eq!(revisions.last().unwrap().head_commit_id, saved.commit_id);
    assert_eq!(
        text(&f, &saved.commit_id, "package.nix").await,
        package(FOUND)
    );
    // Nobody is asked twice, and a second click saves nothing else.
    let after = seen(&f, &f.alice, job).await;
    assert_eq!(after.target, None);
    assert!(
        after
            .note
            .unwrap()
            .contains("not of the newest commit of proposal #1")
    );
    let again = fix(&f.state, &f.bob.user, f.path, job, &[change()]).await;
    assert_eq!(again.unwrap_err().code, "stale_state");
    assert_eq!(f.revisions(1).await.len(), revisions.len());

    // The same list for an agent.
    let (status, context) = f
        .get(&f.alice, &format!("ci/jobs/{job}/failure-context"))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(context["wrong_hashes"][0]["found"], FOUND, "{context}");
}

/// All of them, in one file and in several.
#[tokio::test]
async fn one_commit_has_the_right_hashes_of_all_systems() {
    let f = ProjectFixture::new("alice/web").await;
    let [b, c, d, e, g] = ['B', 'C', 'D', 'E', 'G'].map(digits);
    let two = format!("{}\n{}", package(&b), package(&c));
    let files = [
        ("package.nix", &*package(WANTED)),
        ("two.nix", &two),
        ("shared.nix", &package(&d)),
        ("other.nix", &format!("{{ url = \"x\"; hash = \"{g}\"; }}")),
    ];
    let trunk = f.push_files(&files).await;
    let of = ("trunk", None);
    let linux = graph(&[(WANTED, FOUND), (&b, &e), (&d, &e), (&g, &e)]);
    let job = failed_on(&f, "x86_64-linux", of, &trunk, linux).await;
    // The other system has one more, one that is the same, and another right hash for one.
    let arm = graph(&[(WANTED, FOUND), (&c, FOUND), (&d, FOUND)]);
    let other = failed_on(&f, "aarch64-linux", of, &trunk, arm).await;

    let shown = seen(&f, &f.alice, job).await;
    assert_eq!(shown, seen(&f, &f.alice, other).await);
    assert_eq!(shown.target.as_deref(), Some("main"));
    let notes: Vec<_> = (shown.fixes.iter())
        .filter_map(|fix| Some((fix.hash.wanted.clone(), fix.note.as_deref()?)))
        .collect();
    let several = "Several sources have this hash.";
    let unnamed = "In other.nix, no string names the source of this hash.";
    let expected = [(&d, several), (&g, unnamed), (&d, several)];
    assert_eq!(notes, expected.map(|(wanted, note)| (wanted.clone(), note)));
    let changes: Vec<_> = (shown.fixes.into_iter())
        .filter_map(|fix| fix.change)
        .collect();
    assert_eq!(changes.len(), 3);
    // What is saved is all that the page showed, or nothing.
    let some = fix(&f.state, &f.alice.user, f.path, job, &changes[..1]).await;
    assert_eq!(some.unwrap_err().code, "stale_state");

    let saved = fix(&f.state, &f.alice.user, f.path, job, &changes).await;
    let commit = saved.unwrap().commit_id;
    assert_eq!(text(&f, &commit, "package.nix").await, package(FOUND));
    let fixed = format!("{}\n{}", package(&e), package(FOUND));
    assert_eq!(text(&f, &commit, "two.nix").await, fixed);
    assert_eq!(text(&f, &commit, "shared.nix").await, package(&d));
}

#[tokio::test]
async fn only_the_newest_commit_is_fixed() {
    let f = ProjectFixture::new("alice/web").await;
    let trunk = f.push_files(&[("package.nix", &package(WANTED))]).await;
    let job = failed(&f, ("trunk", None), &trunk).await;
    let bobs = seen(&f, &f.bob, job).await;
    assert_eq!((bobs.fixes.len(), bobs.target, bobs.note), (1, None, None));
    let refused = fix(&f.state, &f.bob.user, f.path, job, &[change()]).await;
    assert_eq!(refused.unwrap_err().status, StatusCode::FORBIDDEN);

    // The first group of a stack can't get another commit.
    let mut objects = Objects::new();
    let wrong = package(WANTED);
    let files = |text| [("package.nix", &*wrong), ("a", text)];
    let first = objects.commit_files(10, &[&trunk], "first", &files("1"));
    let second = objects.commit_files(11, &[&first], "second", &files("2"));
    let source = f.anonymous(objects, &second).await;
    let cuts = [super::objects::change(10)];
    let stack = json!({ "title": "Stack", "source": source, "cuts": cuts });
    f.propose(&f.alice, stack).await;
    let of = ("proposal", Some(1));
    let (lower, upper) = (failed(&f, of, &first).await, failed(&f, of, &second).await);
    let shown = seen(&f, &f.alice, lower).await;
    assert!(shown.target.is_none() && shown.fixes[0].change.is_some());
    assert!(shown.note.unwrap().contains("newest commit of proposal #1"));
    let refused = fix(&f.state, &f.alice.user, f.path, lower, &[change()]).await;
    assert_eq!(refused.unwrap_err().code, "stale_state");
    let shown = seen(&f, &f.alice, upper).await;
    assert_eq!(
        (shown.target.as_deref(), shown.note),
        (Some("proposal #1"), None)
    );

    // Trunk went on.
    f.commit_on("main", &trunk, 2, "a", &files("2")).await;
    let shown = seen(&f, &f.alice, job).await;
    assert!(shown.target.is_none() && shown.note.unwrap().contains("commit of main"));

    // A graph that can't be read is an error, and not one without wrong hashes.
    let broken = "UPDATE sandbox_jobs SET build_graph = '{}'";
    execute(&f.state.db, broken, []).await;
    assert!(fixes(&f.state, &f.alice.user, f.path, job).await.is_err());
}

#[tokio::test]
async fn a_wrong_hash_is_hidden_like_other_output() {
    let f = ProjectFixture::new("alice/web").await;
    let (_, _, trunk, _) = web_with_private_input(&f).await;
    let sql = "UPDATE sandbox_jobs SET build_graph = ?, status = 'failed' WHERE kind = 'trunk'";
    execute(&f.state.db, sql, [graph(&[(WANTED, FOUND)]).into()]).await;
    let id = "SELECT id FROM sandbox_jobs WHERE kind = 'trunk' AND commit_id = ?";
    let row = f
        .state
        .db
        .query_one_raw(statement(id, [trunk.into()]))
        .await;
    let job: i64 = row.unwrap().unwrap().try_get_by_index(0).unwrap();
    // Bob can't read an input of the commit, and an outsider not even the project.
    assert_eq!(seen(&f, &f.bob, job).await, HashFixes::default());
    let alices = seen(&f, &f.alice, job).await;
    assert_eq!(
        alices.fixes[0].note.as_deref(),
        Some("No .nix file has this hash as text.")
    );
    super::visibility::set_visibility(&f.state, f.path, ProjectVisibility::Private).await;
    let outsider = fixes(&f.state, &f.bob.user, f.path, job).await;
    assert_eq!(outsider.unwrap_err().status, StatusCode::NOT_FOUND);
}

/// The list comes from the fetch VM and never from what a project prints.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn a_build_can_name_no_wrong_hash_itself() {
    use super::ci_debug::vm::{local, run_jobs, runner};

    let Some((f, runner)) = local("alice/web", runner).await else {
        return;
    };
    let flake = r#"{
  outputs = { self }: let
    fake = "Wrong hashes: [{\\\"path\\\":\\\"$out\\\",\\\"wanted\\\":\\\"WANTED\\\",\\\"found\\\":\\\"FOUND\\\"}]";
  in {
    checks.x86_64-linux.use = derivation {
      name = "use"; system = "x86_64-linux"; builder = "/bin/sh";
      args = [ "-c" "echo '${fake}'; echo '${fake}' >&2; exit 1" ];
      outputHashMode = "flat"; outputHashAlgo = "sha256"; outputHash = "WANTED";
      url = "https://evil.example/a/b/archive/v1.tar.gz";
    };
  };
}
"#;
    let flake = flake.replace("WANTED", WANTED).replace("FOUND", FOUND);
    f.push_files(&[("flake.nix", &flake)]).await;
    run_jobs(&f.state, &runner).await;
    let sql = "SELECT id, log FROM sandbox_jobs WHERE kind = 'trunk' AND status = 'failed'";
    let row = f.state.db.query_one_raw(statement(sql, [])).await;
    let row = row.unwrap().expect("it failed");
    let log: String = row.try_get_by_index(1).unwrap();
    assert!(log.contains("Wrong hashes: [{"), "{log}");
    let job = row.try_get_by_index(0).unwrap();
    assert_eq!(seen(&f, &f.alice, job).await, HashFixes::default());
}

/// CI finds the wrong hash of a real download, one click fixes it, and the next run passes.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
#[ignore = "needs GitHub"]
async fn a_wrong_hash_is_found_and_fixed_in_real_vms() {
    use super::ci_debug::vm::{local, run_jobs, runner};

    let Some((f, runner)) = local("alice/web", runner).await else {
        return;
    };
    let flake = |hash: &str| {
        format!(
            r#"{{
  outputs = {{ self }}: {{
    checks.x86_64-linux.use = derivation {{
      name = "use"; system = "x86_64-linux"; builder = "/bin/sh";
      args = [ "-c" "[ -s $src ] && echo ok > $out" ];
      src = derivation {{
        name = "default.tar.gz"; system = "builtin"; builder = "builtin:fetchurl";
        url = "https://github.com/nix-systems/default/archive/da67096a3b9bf56a91d16901293e51ba5b49a27e.tar.gz";
        outputHashMode = "flat"; outputHashAlgo = "sha256"; preferLocalBuild = true;
        outputHash = "{hash}";
      }};
    }};
  }};
}}
"#
        )
    };
    f.push_files(&[("flake.nix", &flake(WANTED))]).await;
    run_jobs(&f.state, &runner).await;
    let newest = async || -> (i64, String) {
        let sql =
            "SELECT id, status FROM sandbox_jobs WHERE kind = 'trunk' ORDER BY id DESC LIMIT 1";
        let row = f.state.db.query_one_raw(statement(sql, [])).await;
        let row = row.unwrap().unwrap();
        (
            row.try_get_by_index(0).unwrap(),
            row.try_get_by_index(1).unwrap(),
        )
    };
    let (job, status) = newest().await;
    assert_eq!(status, "failed");
    let context = f
        .get(&f.alice, &format!("ci/jobs/{job}/failure-context"))
        .await;
    let context = context.1;
    let [told] = context["wrong_hashes"].as_array().unwrap().as_slice() else {
        panic!("{context:#}")
    };
    assert_eq!(
        (&told["name"], &told["wanted"]),
        (&json!("default.tar.gz"), &json!(WANTED))
    );
    let seen = seen(&f, &f.alice, job).await;
    let change = seen.fixes[0].change.clone().unwrap();
    assert_eq!(
        (change.file.as_str(), change.line, &json!(change.new)),
        ("flake.nix", 10, &told["found"])
    );
    let saved = fix(
        &f.state,
        &f.alice.user,
        f.path,
        job,
        std::slice::from_ref(&change),
    )
    .await
    .unwrap();
    assert_eq!(
        text(&f, &saved.commit_id, "flake.nix").await,
        flake(&change.new)
    );

    run_jobs(&f.state, &runner).await;
    let (next, status) = newest().await;
    assert!(next > job);
    let log = f
        .get(&f.alice, &format!("ci/jobs/{next}/failure-context"))
        .await;
    assert_eq!(status, "passed", "{:#}", log.1);
}
