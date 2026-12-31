//! What a badge says, and to whom ([`crate::server::badges`]).

use serde_json::{Value, json};
use treat::axum::http::{HeaderMap, StatusCode};

use super::ci_history::{History, PATH, X86, closure, package};
use super::visibility::set_visibility;
use super::{ANONYMOUS, Reply, TestUser, create_project, execute, send};
use crate::server::enums::ProjectVisibility;
use crate::server::project::Limits;
use crate::server::proposals::rows;

const ALL: [&str; 4] = ["checks.svg", "closure.svg", "reproducible.svg", "cves.svg"];
const ARM: &str = "aarch64-linux";

/// A project with two commits whose badges are worked out each time, not once in a minute.
async fn history() -> History {
    let limits = Limits {
        cache_bytes: 0,
        ..Limits::default()
    };
    let h = History::with_limits(2, &[], limits).await;
    h.runner().await;
    h
}

async fn get(h: &History, reader: Option<&TestUser>, path: &str, badge: &str) -> Reply {
    let uri = format!("/api/v1/projects/{path}/badges/{badge}");
    let bearer = reader.map(TestUser::bearer);
    let header = match &bearer {
        Some(bearer) => ("authorization", bearer.as_str()),
        None => (ANONYMOUS, "1"),
    };
    send(&h.f.app, "GET", &uri, &[header], Vec::new()).await
}

/// The title of the badge for `reader`.
async fn says_to(h: &History, reader: Option<&TestUser>, badge: &str) -> String {
    let reply = get(h, reader, PATH, badge).await;
    let svg = String::from_utf8(reply.expect(StatusCode::OK).to_vec()).unwrap();
    let (_, title) = svg.split_once("<title>").unwrap();
    title.split_once("</title>").unwrap().0.to_owned()
}

/// What the owner sees.
async fn says(h: &History, badge: &str) -> String {
    says_to(h, Some(&h.f.alice), badge).await
}

async fn rebuilt(h: &History, name: &str, derivation: &str, status: &str) {
    let project = rows::project_id(&*h.f.project().await);
    let derivation = package(name, derivation)["derivation"].clone();
    execute(
        &h.f.state.db,
        "INSERT INTO shelter_reproducibility_results (project_id, commit_id, system, output_name,
             drv_path, status, checked_at, expires_at)
         VALUES (?, ?, ?, ?, ?, ?, 0, 0)",
        [
            project.as_str().into(),
            h.commits[1].as_str().into(),
            X86.into(),
            name.into(),
            derivation.as_str().unwrap().into(),
            status.into(),
        ],
    )
    .await;
}

fn on_arm(name: &str) -> Value {
    json!({ "kind": "packages", "system": ARM, "name": name,
            "derivation": format!("/nix/store/{}-{name}.drv", "1".repeat(32)) })
}

async fn arm_runner(h: &History, enabled: bool) {
    execute(
        &h.f.state.db,
        "INSERT INTO ci_runners (id, name, token_hash, systems, created_at, owner_id, enabled)
         VALUES ('arm', 'arm', 'arm', '[\"aarch64-linux\"]', 0, 'server', ?)",
        [enabled.into()],
    )
    .await;
}

/// Gives each badge something to say.
async fn full(h: &History) {
    h.job(1, "trunk", "passed", X86, &[package("default", "a")])
        .await;
    h.built(1, "default", closure("app-1.0", &["openssl-3.0.1"], 3))
        .await;
    h.advisories(&[("CVE-2026-1", "openssl", "3.0.9")]);
    rebuilt(h, "default", "a", "reproducible").await;
}

#[tokio::test]
async fn only_readers_learn_anything() {
    let h = history().await;
    full(&h).await;
    let (f, state) = (&h.f, &h.f.state);
    create_project(&f.app, "alice/empty").await;
    set_visibility(state, "alice/empty", ProjectVisibility::Public).await;
    let known = [
        "checks: passing",
        "closure: 6.0 MiB",
        "reproducible: 1 of 1",
        "CVEs: 1 known",
    ];
    let seen = |reply: Reply| {
        let headers: HeaderMap = reply.headers;
        (reply.status, headers, reply.body)
    };
    for (visibility, visitors, users) in [
        (ProjectVisibility::Private, false, false),
        (ProjectVisibility::Members, false, true),
        (ProjectVisibility::Public, true, true),
    ] {
        set_visibility(state, PATH, visibility).await;
        for (reader, reads) in [
            (None, visitors),
            (Some(&f.bob), users),
            (Some(&f.alice), true),
        ] {
            for (badge, known) in ALL.iter().zip(known) {
                let place = format!(
                    "{visibility:?} {badge} {:?}",
                    reader.map(|user| &user.username)
                );
                let missing = seen(get(&h, reader, "alice/absent", badge).await);
                assert_eq!(missing.0, StatusCode::OK, "{place}");
                let empty = seen(get(&h, reader, "alice/empty", badge).await);
                assert_eq!(empty, missing, "{place}");
                let shown = seen(get(&h, reader, PATH, badge).await);
                assert_eq!(shown == missing, !reads, "{place}");
                if reads {
                    assert_eq!(says_to(&h, reader, badge).await, known, "{place}");
                }
            }
        }
    }

    // Its jobs read a source that only contributors may see: others know no more than the status.
    let project = rows::project_id(&*f.project().await);
    let restricted = "INSERT INTO ci_restricted_inputs (project_id, commit_id, input)
                      VALUES (?, ?, 'source_fetch')";
    let commit = h.commits[1].as_str();
    execute(
        &state.db,
        restricted,
        [project.as_str().into(), commit.into()],
    )
    .await;
    for reader in [None, Some(&f.bob)] {
        assert_eq!(says_to(&h, reader, "checks.svg").await, known[0]);
        assert_eq!(says_to(&h, reader, "closure.svg").await, "closure: unknown");
        assert_eq!(
            says_to(&h, reader, "reproducible.svg").await,
            "reproducible: unknown"
        );
        assert_eq!(says_to(&h, reader, "cves.svg").await, "CVEs: unknown");
    }
    assert_eq!(says(&h, "closure.svg").await, known[1]);
    assert_eq!(says(&h, "cves.svg").await, known[3]);
}

/// Readers with different rights ask within the minute for which the server keeps a value.
#[tokio::test]
async fn a_kept_value_goes_to_nobody_else() {
    let h = History::with_limits(2, &[], Limits::default()).await;
    full(&h).await;
    set_visibility(&h.f.state, PATH, ProjectVisibility::Public).await;
    let project = rows::project_id(&*h.f.project().await);
    let restricted = "INSERT INTO ci_restricted_inputs (project_id, commit_id, input)
                      VALUES (?, ?, 'source_fetch')";
    let values = [project.as_str().into(), h.commits[1].as_str().into()];
    execute(&h.f.state.db, restricted, values).await;
    for _ in 0..2 {
        assert_eq!(says(&h, "closure.svg").await, "closure: 6.0 MiB");
        assert_eq!(says_to(&h, None, "closure.svg").await, "closure: unknown");
    }
    assert_eq!(
        says(&h, "closure.svg?package=other").await,
        "other closure: unknown"
    );
}

#[tokio::test]
async fn checks_are_those_of_the_tip() {
    let h = history().await;
    let outputs = [package("a", "a")];
    assert_eq!(says(&h, "checks.svg").await, "checks: unknown");
    h.job(0, "trunk", "passed", X86, &outputs).await;
    assert_eq!(says(&h, "checks.svg").await, "checks: not run");
    // For a system without a runner, which would never end.
    h.job(1, "trunk", "queued", ARM, &[]).await;
    assert_eq!(says(&h, "checks.svg").await, "checks: not run");
    for (status, shown) in [
        ("failed", "failing"),
        ("queued", "queued"),
        ("running", "running"),
        ("superseded", "error"),
        ("error", "error"),
        ("timed_out", "failing"),
        ("passed", "passing"),
    ] {
        h.job(1, "trunk", status, X86, &outputs).await;
        assert_eq!(
            says(&h, "checks.svg").await,
            format!("checks: {shown}"),
            "{status}"
        );
    }
    // Other jobs don't count, and one system is not enough.
    h.job(1, "scratch", "failed", X86, &outputs).await;
    assert_eq!(says(&h, "checks.svg").await, "checks: passing");
    h.job(1, "trunk", "failed", ARM, &outputs).await;
    assert_eq!(says(&h, "checks.svg").await, "checks: failing");
    // Without a flake, a job passes with nothing to do.
    let h = history().await;
    h.job(1, "trunk", "passed", X86, &[]).await;
    assert_eq!(says(&h, "checks.svg").await, "checks: none");
}

#[tokio::test]
async fn checks_need_a_job_on_every_system_with_a_runner() {
    for enabled in [true, false] {
        let h = history().await;
        let outputs = [package("a", "a"), on_arm("a")];
        h.job(1, "trunk", "passed", X86, &outputs).await;
        assert_eq!(says(&h, "checks.svg").await, "checks: passing");
        arm_runner(&h, enabled).await;
        assert_eq!(
            says(&h, "checks.svg").await,
            "checks: not run on aarch64-linux"
        );
        h.job(1, "trunk", "queued", ARM, &[]).await;
        assert_eq!(says(&h, "checks.svg").await, "checks: queued");
    }
}

#[tokio::test]
async fn closures_name_their_package() {
    let h = history().await;
    let outputs = [package("default", "a"), package("a&b", "b")];
    // An unchanged package was built for an earlier commit.
    h.job(0, "trunk", "passed", X86, &outputs).await;
    h.built(0, "default", closure("app-1.0", &[], 1)).await;
    h.built(0, "a&b", closure("lib-1.0", &["dep-1.0"], 1)).await;
    h.job(1, "trunk", "passed", X86, &outputs).await;
    assert_eq!(says(&h, "closure.svg").await, "closure: 1.0 MiB");
    assert_eq!(
        says(&h, "closure.svg?package=default").await,
        "default closure: 1.0 MiB"
    );
    assert_eq!(
        says(&h, "closure.svg?package=a%26b").await,
        "a&amp;b closure: 2.0 MiB"
    );
    assert_eq!(
        says(&h, "closure.svg?package=none").await,
        "none closure: unknown"
    );

    let script = says(&h, "closure.svg?package=%3C%2Ftitle%3E%3Cscript%3E%22%27").await;
    assert_eq!(
        script,
        "&lt;/title&gt;&lt;script&gt;&quot;&#39; closure: unknown"
    );
    let named = async |package: &str, path: &str| {
        let badge = format!("closure.svg?package={package}");
        get(&h, Some(&h.f.alice), path, &badge).await.status
    };
    for path in [PATH, "alice/absent"] {
        assert_eq!(named(&"a".repeat(64), path).await, StatusCode::OK);
        for package in [&"a".repeat(65), "", "a%20b", "a%00", "%C3%A9"] {
            assert_eq!(
                named(package, path).await,
                StatusCode::BAD_REQUEST,
                "{package}"
            );
        }
    }
}

#[tokio::test]
async fn rebuilds_are_of_what_trunk_has() {
    let h = history().await;
    assert_eq!(says(&h, "reproducible.svg").await, "reproducible: unknown");
    let outputs = [package("a", "a"), package("b", "b"), on_arm("c")];
    h.job(1, "trunk", "passed", X86, &outputs).await;
    assert_eq!(says(&h, "reproducible.svg").await, "reproducible: unknown");
    for (name, status) in [("a", "differs"), ("a", "reproducible"), ("gone", "differs")] {
        rebuilt(&h, name, name, status).await;
    }
    assert_eq!(
        says(&h, "reproducible.svg").await,
        "reproducible: 1 not rebuilt"
    );
    // Of the package as it was before.
    rebuilt(&h, "b", "old", "reproducible").await;
    assert_eq!(
        says(&h, "reproducible.svg").await,
        "reproducible: 1 not rebuilt"
    );
    rebuilt(&h, "b", "b", "failed").await;
    assert_eq!(says(&h, "reproducible.svg").await, "reproducible: 1 of 2");
    rebuilt(&h, "b", "b", "reproducible").await;
    assert_eq!(says(&h, "reproducible.svg").await, "reproducible: 2 of 2");
}

#[tokio::test]
async fn no_cves_are_claimed_only_after_a_full_scan() {
    let h = history().await;
    let says = async || says(&h, "cves.svg").await;
    let shell = json!({ "kind": "devShells", "system": X86, "name": "default", "derivation": "/nix/store/00000000000000000000000000000000-s.drv" });
    let outputs = [package("a", "a"), package("b", "b"), on_arm("a"), shell];
    h.job(1, "trunk", "passed", X86, &outputs).await;
    assert_eq!(says().await, "CVEs: 2 not scanned");
    h.advisories(&[("CVE-2026-1", "openssl", "3.0.9")]);
    h.built(1, "a", closure("app-1.0", &["zlib-1.3"], 1)).await;
    assert_eq!(says().await, "CVEs: 1 not scanned");
    h.built(1, "b", closure("lib-1.0", &[], 1)).await;
    assert_eq!(says().await, "CVEs: none known");
    // The dev shell isn't part of what the project ships.
    let shell = closure("shell-1.0", &["openssl-3.0.1"], 1);
    h.built(1, "devShells.default", shell).await;
    assert_eq!(says().await, "CVEs: none known");
    // The package for ARM failed to build there, or its runner is new.
    arm_runner(&h, true).await;
    assert_eq!(says().await, "CVEs: 1 not scanned");
    h.built(1, "b", closure("lib-1.0", &["openssl-3.0.1"], 1))
        .await;
    assert_eq!(says().await, "CVEs: 1 known");
}

#[tokio::test]
async fn a_package_that_does_not_evaluate_is_not_scanned() {
    let h = history().await;
    let broken = json!({ "kind": "packages", "system": X86, "name": "b", "error": "recursion" });
    h.job(1, "trunk", "failed", X86, &[package("a", "a"), broken])
        .await;
    h.built(1, "a", closure("app-1.0", &[], 1)).await;
    h.advisories(&[("CVE-2026-1", "openssl", "3.0.9")]);
    assert_eq!(says(&h, "cves.svg").await, "CVEs: 1 not scanned");
    assert_eq!(
        says(&h, "closure.svg?package=b").await,
        "b closure: not recorded"
    );
}

#[tokio::test]
async fn an_older_commit_does_not_stand_for_the_tip() {
    let h = history().await;
    h.job(0, "trunk", "passed", X86, &[package("default", "a")])
        .await;
    h.built(0, "default", closure("app-1.0", &[], 1)).await;
    h.advisories(&[("CVE-2026-1", "openssl", "3.0.9")]);
    rebuilt(&h, "default", "a", "reproducible").await;
    for (badge, label) in [
        ("closure.svg", "closure"),
        ("reproducible.svg", "reproducible"),
        ("cves.svg", "CVEs"),
    ] {
        assert_eq!(says(&h, badge).await, format!("{label}: not evaluated"));
    }
    // The tip has the same package, which nothing had to build again.
    h.job(1, "trunk", "passed", X86, &[package("default", "a")])
        .await;
    assert_eq!(says(&h, "closure.svg").await, "closure: 1.0 MiB");
    assert_eq!(says(&h, "reproducible.svg").await, "reproducible: 1 of 1");
    assert_eq!(says(&h, "cves.svg").await, "CVEs: none known");
}

#[tokio::test]
async fn badges_are_images_that_can_do_nothing() {
    let h = history().await;
    full(&h).await;
    let alice = Some(&h.f.alice);
    let first = get(&h, alice, PATH, "checks.svg").await;
    let header = |reply: &Reply, name: &str| reply.headers[name].to_str().unwrap().to_owned();
    assert_eq!(header(&first, "content-type"), "image/svg+xml");
    assert_eq!(
        header(&first, "content-security-policy"),
        "default-src 'none'; sandbox"
    );
    assert_eq!(header(&first, "x-content-type-options"), "nosniff");
    assert_eq!(header(&first, "cache-control"), "private, max-age=60");

    let etag = header(&first, "etag");
    let uri = format!("/api/v1/projects/{PATH}/badges/checks.svg");
    let bearer = h.f.alice.bearer();
    let again = async || {
        let headers = [
            ("authorization", bearer.as_str()),
            ("if-none-match", etag.as_str()),
        ];
        send(&h.f.app, "GET", &uri, &headers, Vec::new()).await
    };
    let same = again().await;
    assert_eq!(
        (same.status, same.body.len()),
        (StatusCode::NOT_MODIFIED, 0)
    );
    assert_eq!(header(&same, "etag"), etag);
    assert_eq!(header(&same, "cache-control"), "private, max-age=60");
    h.job(1, "trunk", "failed", X86, &[]).await;
    assert_eq!(again().await.status, StatusCode::OK);

    for unknown in ["other.svg", "checks"] {
        let reply = get(&h, alice, PATH, unknown).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{unknown}");
    }
}
