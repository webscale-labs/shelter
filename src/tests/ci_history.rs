//! A project whose trunk commits have recorded CI results, for the tests of CVE reports and
//! bisects ([`crate::server::ci_cve`], [`crate::server::ci_bisect`]), and those tests.

use std::time::Duration;

use bytes::Bytes;
use sea_orm::ConnectionTrait as _;
use serde_json::{Value, json};
use treat::axum::http::StatusCode;

use super::ci_debug::vm;
use super::fixture::{ProjectFixture, stored_manifest};
use super::objects::Objects;
use super::{TestUser, update};
use crate::server::ci_bisect;
use crate::server::ci_cve::{CveComparison, CveScanState, trunk_cves};
use crate::server::ci_evaluations::{
    ProposalNixImpact, flake_evaluation_inner, proposal_nix_impact_inner,
};
use crate::server::enums::{ProjectRole, ProjectVisibility};
use crate::server::lock_diff::LockChangeKind;
use crate::server::nix_diff::{ClosureEntry, ClosureSnapshot};
use crate::server::proposals::rows;
use crate::server::query::statement;
use crate::server::storage::now_millis;
use crate::server::vuln_db;

const PATH: &str = "alice/history";
const X86: &str = "x86_64-linux";

fn store_path(name: &str) -> String {
    let hash = hex::encode(blake3::hash(name.as_bytes()).as_bytes());
    format!("/nix/store/{}-{name}", &hash[..32].replace('e', "0"))
}

fn drv(name: &str) -> String {
    store_path(&format!("{name}.drv"))
}

/// A closure of `name` and the packages `deps` (`name-version`), each of `mib` MiB.
fn closure(name: &str, deps: &[&str], mib: u64) -> String {
    let entry = |name: &str, references: Vec<String>| ClosureEntry {
        path: store_path(name),
        nar_size: mib << 20,
        references,
    };
    let paths = deps.iter().map(|dep| store_path(dep)).collect();
    let mut entries = vec![entry(name, paths)];
    entries.extend(deps.iter().map(|dep| entry(dep, Vec::new())));
    let snapshot = ClosureSnapshot {
        version: 1,
        path: store_path(name),
        closure: entries,
        selected: Vec::new(),
    };
    snapshot.to_json().unwrap()
}

fn package(name: &str, derivation: &str) -> Value {
    json!({ "kind": "packages", "system": X86, "name": name, "derivation": drv(derivation) })
}

fn check(name: &str, derivation: &str) -> Value {
    json!({ "kind": "checks", "system": X86, "name": name, "derivation": drv(derivation) })
}

struct History {
    f: ProjectFixture,
    /// Trunk's commits, oldest first.
    commits: Vec<String>,
}

impl History {
    /// `count` commits on trunk, the last with the files `last` too.
    async fn new(count: u8, last: &[(&str, &str)]) -> Self {
        let f = ProjectFixture::new(PATH).await;
        let mut objects = Objects::new();
        let mut commits = Vec::new();
        for seed in 1..=count {
            let version = seed.to_string();
            let mut files = vec![("v", version.as_str())];
            if seed == count {
                files.extend_from_slice(last);
            }
            let parents: Vec<_> = commits.last().into_iter().collect();
            commits.push(objects.commit_files(seed, &parents, &format!("c{seed}"), &files));
        }
        f.push(objects, vec![update("main", None, commits.last())])
            .await;
        Self {
            f,
            commits: commits.into_iter().map(hex::encode).collect(),
        }
    }

    /// Records a finished job of the commit `at`.
    async fn job(&self, at: usize, kind: &str, status: &str, system: &str, outputs: &[Value]) {
        self.job_with_log(at, kind, status, system, outputs, "")
            .await;
    }

    async fn job_with_log(
        &self,
        at: usize,
        kind: &str,
        status: &str,
        system: &str,
        outputs: &[Value],
        log: &str,
    ) {
        let project = rows::project_id(&*self.f.project().await);
        let manifest = json!({ "eval_status": "complete", "outputs": outputs });
        let manifest = (!outputs.is_empty()).then(|| stored_manifest(&manifest));
        self.f
            .state
            .db
            .execute_raw(statement(
                "INSERT INTO sandbox_jobs
                     (project_id, kind, job_key, commit_id, status, target_system, manifest, log)
                 VALUES (?, ?, 'job-' || (SELECT count(*) FROM sandbox_jobs), ?, ?, ?, ?, ?)",
                [
                    project.as_str().into(),
                    kind.into(),
                    self.commits[at].as_str().into(),
                    status.into(),
                    system.into(),
                    manifest.into(),
                    log.into(),
                ],
            ))
            .await
            .unwrap();
    }

    /// Records the closure that the job of the commit `at` built for the package `attr`.
    async fn built(&self, at: usize, attr: &str, closure: String) {
        let project = self.f.project().await;
        let snapshot = [(attr.to_owned(), X86.to_owned(), closure)];
        project
            .storage
            .record_closure_snapshots(project.id, &self.commits[at], &snapshot, now_millis())
            .await
            .unwrap();
    }

    /// Gives the server a database from NVD criteria: `(CVE, product, versionEndExcluding)`.
    fn advisories(&self, advisories: &[(&str, &str, &str)]) {
        let cve = |(id, product, end): &(&str, &str, &str)| {
            json!({ "cve": {
                "id": id, "vulnStatus": "Analyzed",
                "configurations": [{ "nodes": [{ "operator": "OR", "cpeMatch": [{
                    "vulnerable": true,
                    "criteria": format!("cpe:2.3:a:vendor:{product}:*:*:*:*:*:*:*:*"),
                    "versionEndExcluding": end
                }] }] }]
            } })
        };
        let feed = json!({ "vulnerabilities": advisories.iter().map(cve).collect::<Vec<_>>() });
        let read = vuln_db::parse_document(feed.to_string().as_bytes()).unwrap();
        vuln_db::save(self.f.state.vuln_db.path(), &read.advisories).unwrap();
    }

    /// Registers a remote runner for x86_64, so that this is what CI builds.
    async fn runner(&self) {
        self.f
            .state
            .db
            .execute_unprepared(
                "INSERT INTO ci_runners (id, name, token_hash, systems, created_at, owner_id)
                 VALUES ('r', 'r', 'r', '[\"x86_64-linux\"]', 0, 'server')",
            )
            .await
            .unwrap();
    }

    async fn impact(&self, at: usize) -> ProposalNixImpact {
        let user = &self.f.alice.user.id;
        proposal_nix_impact_inner(&self.f.state, user, PATH, &self.commits[at])
            .await
            .unwrap()
    }

    async fn start(&self, user: &TestUser, bisect: Value) -> (StatusCode, Value) {
        let mut body = json!({
            "goodRev": self.commits[0],
            "badRev": self.commits.last(),
            "predicateKind": "check",
            "predicateValue": "",
        });
        body.as_object_mut()
            .unwrap()
            .extend(bisect.as_object().unwrap().clone());
        self.f
            .rest(user, "POST", "ci/bisect", &[], Some(body))
            .await
    }

    /// Runs a bisect to its end.
    async fn bisect(&self, bisect: Value) -> Value {
        let (status, mut run) = self.start(&self.f.alice, bisect).await;
        assert_eq!(status, StatusCode::CREATED, "{run}");
        for _ in 0..3_000 {
            if run["status"] != "running" {
                return run;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            let resource = format!("ci/bisect/{}", run["id"]);
            run = self
                .f
                .rest(&self.f.alice, "GET", &resource, &[], None)
                .await
                .1;
        }
        panic!("still running: {run}");
    }
}

/// `(commit index, outcome)` of the steps of `run`.
fn steps(history: &History, run: &Value) -> Vec<(usize, String)> {
    run["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| {
            let commit = step["commitId"].as_str().unwrap();
            let at = history.commits.iter().position(|known| known == commit);
            (at.unwrap(), step["outcome"].as_str().unwrap().to_owned())
        })
        .collect()
}

#[tokio::test]
async fn what_landed_on_trunk_since_is_no_change_of_the_proposal() {
    let h = History::new(1, &[]).await;
    let base = hex::decode(&h.commits[0]).unwrap().into();
    let mut objects = Objects::new();
    // Trunk's next commit has a lock file, and the proposal only another version.
    let lock = r#"{"version":7,"root":"root","nodes":{"root":{"inputs":{"a":"a"}},"a":{"locked":{"type":"path","path":"/a"}}}}"#;
    let trunk = objects.commit_files(2, &[&base], "t", &[("v", "1"), ("flake.lock", lock)]);
    let head = objects.commit_files(3, &[&base], "p", &[("v", "2")]);
    let moves = vec![
        update("main", Some(&base), Some(&trunk)),
        update("feature", None, Some(&head)),
    ];
    h.f.push(objects, moves).await;
    let commits = vec![h.commits[0].clone(), hex::encode(trunk), hex::encode(head)];
    let h = History { f: h.f, commits };
    let both = |tool: &str, other: &str| [package("tool", tool), package("other", other)];
    h.job(0, "trunk", "passed", X86, &both("tool-1", "other-1"))
        .await;
    h.job(1, "trunk", "passed", X86, &both("tool-2", "other-1"))
        .await;
    h.job(2, "eval", "passed", X86, &both("tool-1", "other-2"))
        .await;
    let impact = h.impact(2).await;
    assert_eq!(impact.base_commit.as_ref(), Some(&h.commits[0]));
    assert_eq!(impact.lock_diffs, []);
    let changes = impact.output_changes.unwrap();
    let names: Vec<_> = changes.iter().map(|change| &*change.name).collect();
    assert_eq!(names, ["other"]);
}

#[tokio::test]
async fn a_merge_adds_no_inputs_that_its_parents_have() {
    let f = ProjectFixture::new("alice/merge-lock").await;
    let mut objects = Objects::new();
    let lock = |revs: [&str; 2]| {
        let node = |rev: &str| json!({ "locked": { "type": "github", "owner": "o", "repo": "r", "rev": rev.repeat(40) } });
        let inputs = json!({ "inputs": { "a": "a", "b": "b" } });
        let nodes = json!({ "root": inputs, "a": node(revs[0]), "b": node(revs[1]) });
        json!({ "version": 7, "root": "root", "nodes": nodes }).to_string()
    };
    let [old, new, other] = [lock(["1", "1"]), lock(["2", "1"]), lock(["2", "3"])];
    let base = objects.commit_files(1, &[], "base", &[("flake.lock", &old)]);
    let left = objects.commit_files(2, &[&base], "left", &[("flake.lock", &new)]);
    let right = objects.commit_files(3, &[&base], "right", &[("flake.lock", &old), ("x", "")]);
    let files = [("flake.lock", &*other), ("x", "")];
    let merge = objects.commit_files(4, &[&left, &right], "merge", &files);
    f.push(objects, vec![update("main", None, Some(&merge))])
        .await;
    let diff = async |commit: &[u8]| {
        let (path, commit) = (f.project_path(), hex::encode(commit));
        let diff = crate::server::reads::diff(&f.state, &path, &commit).await;
        let entries = diff.unwrap().lock_diffs.remove(0).entries;
        let entries = entries.into_iter().map(|entry| (entry.name, entry.kind));
        entries.collect::<Vec<_>>()
    };
    assert_eq!(diff(&merge).await, [("b".into(), LockChangeKind::Updated)]);
    // The first commit does add them.
    assert_eq!(diff(&base).await.len(), 2);
}

#[tokio::test]
async fn a_proposal_is_compared_with_the_commit_that_built_trunks_package() {
    // Trunk is commit 1, which changed no package; commit 2 is the proposal.
    let h = History::new(3, &[]).await;
    h.runner().await;
    h.f.push(
        Objects::new(),
        vec![update(
            "main",
            Some(&hex::decode(&h.commits[2]).unwrap().into()),
            Some(&hex::decode(&h.commits[1]).unwrap().into()),
        )],
    )
    .await;
    h.advisories(&[
        ("CVE-2024-1", "openssl", "3.5.0"),
        ("CVE-2024-2", "curl", "8.11.0"),
        ("CVE-2024-3", "zlib", "1.3.1"),
    ]);
    let old = [package("tool", "tool-1"), package("other", "other-1")];
    let new = [package("tool", "tool-2"), package("other", "other-1")];
    h.job(0, "trunk", "passed", X86, &old).await;
    h.built(
        0,
        "tool",
        closure("tool-1", &["openssl-3.4.0", "zlib-1.2.13"], 1),
    )
    .await;
    h.job(1, "trunk", "passed", X86, &old).await;
    h.job(2, "eval", "passed", X86, &new).await;

    // The proposal's check hasn't built the package yet.
    let impact = h.impact(2).await;
    assert!(!impact.cve_scanned);
    assert_eq!(impact.cve_diffs[0].comparison, CveComparison::NotScanned);

    h.built(
        2,
        "tool",
        closure("tool-2", &["openssl-3.4.1", "curl-8.10.1"], 2),
    )
    .await;
    let impact = h.impact(2).await;
    assert!(impact.cve_scanned, "{:?}", impact.cve_note);
    let [diff] = &impact.cve_diffs[..] else {
        panic!("{:?}", impact.cve_diffs);
    };
    assert_eq!(diff.comparison, CveComparison::Compared);
    assert_eq!(diff.baseline_commit.as_ref(), Some(&h.commits[0]));
    let ids = |findings: &[crate::server::ci_cve::CveFinding]| -> Vec<String> {
        findings.iter().map(|f| f.cve_id.clone()).collect()
    };
    // OpenSSL keeps its CVE in the new version, which neither adds nor removes it.
    assert_eq!(ids(&diff.added), ["CVE-2024-2"]);
    assert_eq!(ids(&diff.removed), ["CVE-2024-3"]);
    assert_eq!(diff.total, Some(2));
    let changes = impact.output_changes.unwrap();
    assert_eq!(
        changes[0].closure_diff.as_ref().unwrap().size_delta,
        3 << 20
    );

    // Without a database there is no scan, whatever was built.
    std::fs::remove_file(h.f.state.vuln_db.path()).unwrap();
    let impact = h.impact(2).await;
    assert!(!impact.cve_scanned && impact.cve_diffs.is_empty());
    assert!(
        impact
            .cve_note
            .unwrap()
            .contains("no vulnerability database")
    );
}

#[tokio::test]
async fn the_flake_page_compares_a_package_with_the_commit_that_built_it() {
    let h = History::new(3, &[]).await;
    h.job(
        0,
        "trunk",
        "passed",
        X86,
        &[package("app", "app-1"), package("lib", "lib")],
    )
    .await;
    h.built(0, "app", closure("app-1", &[], 1)).await;
    h.built(0, "lib", closure("lib", &[], 1)).await;
    // Nothing changed, so CI built nothing.
    h.job(
        1,
        "trunk",
        "passed",
        X86,
        &[package("app", "app-1"), package("lib", "lib")],
    )
    .await;
    h.job(
        2,
        "trunk",
        "passed",
        X86,
        &[package("app", "app-2"), package("lib", "lib")],
    )
    .await;
    h.built(2, "app", closure("app-2", &[], 3)).await;
    let changes = json!([
        { "kind": "packages", "system": X86, "name": "app", "change": "modified",
          "closureDiff": null, "drvDiff": null, "drvDiffNote": null }
    ]);
    h.f.state
        .db
        .execute_raw(statement(
            "UPDATE sandbox_jobs SET before_commit = ?, changes = ? WHERE commit_id = ?",
            [
                h.commits[1].as_str().into(),
                changes.to_string().into(),
                h.commits[2].as_str().into(),
            ],
        ))
        .await
        .unwrap();
    let user = &h.f.alice.user.id;
    let evaluation = flake_evaluation_inner(&h.f.state, user, PATH, &h.commits[2])
        .await
        .unwrap()
        .unwrap();
    let changes = evaluation.changes.unwrap();
    let diff = changes[0].closure_diff.as_ref().unwrap();
    assert_eq!(diff.size_delta, 2 << 20);

    let compare = format!("compare/{}/{}/closures", h.commits[1], h.commits[2]);
    let (status, diffs) = h.f.rest(&h.f.alice, "GET", &compare, &[], None).await;
    assert_eq!(status, StatusCode::OK, "{diffs}");
    let diffs = diffs.as_array().unwrap();
    assert_eq!(diffs.len(), 1, "an unchanged package: {diffs:?}");
    assert_eq!(diffs[0]["attr"], "app");
}

#[tokio::test]
async fn outputs_that_ci_never_builds_are_unknown_but_leave_the_built_ones_judged() {
    let h = History::new(4, &[]).await;
    h.f.push(
        Objects::new(),
        vec![update(
            "main",
            Some(&hex::decode(&h.commits[3]).unwrap().into()),
            Some(&hex::decode(&h.commits[0]).unwrap().into()),
        )],
    )
    .await;
    h.advisories(&[("CVE-2024-1", "openssl", "3.5.0")]);
    let output = |kind: &str, system: &str, name: &str, at: u8| json!({ "kind": kind, "system": system, "name": name, "derivation": drv(&format!("{name}-{at}")) });
    let outputs = |tool: u8, host: u8, arm: u8| {
        [
            output("packages", X86, "tool", tool),
            output("packages", "aarch64-linux", "arm", arm),
            output("nixosConfigurations", X86, "web", host),
        ]
    };
    h.job(0, "trunk", "passed", X86, &outputs(1, 1, 1)).await;
    h.built(0, "tool", closure("tool-1", &[], 1)).await;
    h.job(1, "eval", "passed", X86, &outputs(1, 2, 1)).await;
    h.job(2, "eval", "passed", X86, &outputs(2, 2, 2)).await;
    h.built(2, "tool", closure("tool-2", &[], 1)).await;
    h.job(3, "eval", "passed", X86, &outputs(2, 1, 1)).await;
    h.built(3, "tool", closure("tool-2", &[], 1)).await;

    // Nothing builds here yet, whatever was recorded.
    assert!(!h.impact(3).await.cve_built_scanned);
    h.runner().await;

    // Only a host changed, so nothing was scanned.
    let host = h.impact(1).await;
    assert!(!host.cve_scanned && !host.cve_built_scanned);
    let note = host.cve_note.unwrap();
    assert!(note.contains("nixosConfigurations.web"), "{note}");

    // The package is judged, and the note names the rest.
    let mixed = h.impact(2).await;
    assert!(!mixed.cve_scanned && mixed.cve_built_scanned);
    let note = mixed.cve_note.unwrap();
    assert!(
        note.contains("nixosConfigurations.web") && note.contains("packages.arm (aarch64-linux)"),
        "{note}"
    );
    assert_eq!(mixed.cve_diffs.len(), 1);

    let built = h.impact(3).await;
    assert!(built.cve_scanned && built.cve_built_scanned && built.cve_note.is_none());
}

#[tokio::test]
async fn an_unbuilt_trunk_package_is_no_baseline_and_a_new_package_adds_all_its_cves() {
    let h = History::new(3, &[]).await;
    h.runner().await;
    h.f.push(
        Objects::new(),
        vec![update(
            "main",
            Some(&hex::decode(&h.commits[2]).unwrap().into()),
            Some(&hex::decode(&h.commits[1]).unwrap().into()),
        )],
    )
    .await;
    h.advisories(&[("CVE-2024-1", "openssl", "3.5.0")]);
    // The build of trunk's own derivation failed; an older one is no stand-in.
    h.job(0, "trunk", "passed", X86, &[package("tool", "tool-0")])
        .await;
    h.built(0, "tool", closure("tool-0", &[], 1)).await;
    h.job(1, "trunk", "failed", X86, &[package("tool", "tool-1")])
        .await;
    let new = [package("tool", "tool-2"), package("added", "added-1")];
    h.job(2, "eval", "passed", X86, &new).await;
    h.built(2, "tool", closure("tool-2", &["openssl-3.4.1"], 1))
        .await;
    h.built(2, "added", closure("added-1", &["openssl-3.4.1"], 1))
        .await;

    let impact = h.impact(2).await;
    assert!(!impact.cve_scanned);
    let diff = |attr: &str| {
        impact
            .cve_diffs
            .iter()
            .find(|diff| diff.attr == attr)
            .unwrap()
    };
    assert_eq!(diff("tool").comparison, CveComparison::NoBaseline);
    assert!(diff("tool").added.is_empty());
    assert_eq!(diff("tool").total, Some(1));
    assert_eq!(diff("added").comparison, CveComparison::NewPackage);
    assert_eq!(diff("added").added.len(), 1);
}

#[tokio::test]
async fn the_trunk_report_tells_scanned_outputs_from_the_others() {
    let whitelist = "[\"zlib\"]\ncve = [\"CVE-2024-3\"]\nuntil = 2999-01-31\n\n\
                     [\"openssl\"]\ncve = \"CVE-2024-1\"\n";
    let h = History::new(2, &[(".vulnix.toml", whitelist)]).await;
    let outputs = [
        package("tool", "tool-1"),
        package("same", "same-1"),
        package("broken", "broken-1"),
    ];
    let path = h.f.project_path();
    let report = async || trunk_cves(&h.f.state, None, &path).await.unwrap();
    h.f.configure(|project| {
        project.visibility = sea_orm::ActiveValue::Set(ProjectVisibility::Public);
    })
    .await;
    assert_eq!(report().await.state, CveScanState::NothingBuilt);

    h.job(0, "trunk", "passed", X86, &outputs).await;
    let deps = ["openssl-3.4.1", "openssl-3.4.1-dev", "zlib-1.3"];
    h.built(0, "tool", closure("tool-1", &deps, 1)).await;
    h.built(0, "same", closure("same-1", &deps, 1)).await;
    // Trunk's newest commit isn't evaluated yet.
    let early = report().await;
    assert_eq!(early.state, CveScanState::NoDatabase);
    assert_eq!((early.behind, early.total_cves), (true, None));

    h.job(1, "trunk", "passed", X86, &outputs).await;
    h.advisories(&[
        ("CVE-2024-1", "openssl", "3.5.0"),
        ("CVE-2024-3", "zlib", "1.3.1"),
    ]);
    let full = report().await;
    assert_eq!(full.state, CveScanState::Scanned);
    assert_eq!(full.commit_id.as_ref(), Some(&h.commits[1]));
    assert!(!full.behind && full.database_updated_at.is_some());
    let outputs: Vec<_> = full
        .outputs
        .iter()
        .map(|o| {
            (
                o.attr.as_str(),
                o.built_commit.clone(),
                o.findings.len(),
                o.whitelisted_count,
            )
        })
        .collect();
    let built = Some(h.commits[0].clone());
    assert_eq!(
        outputs,
        [
            ("broken", None, 0, 0),
            ("same", built.clone(), 1, 1),
            ("tool", built, 1, 1)
        ]
    );
    // One CVE in two outputs.
    assert_eq!(full.total_cves, Some(1));
    let [problem] = &full.whitelist_problems[..] else {
        panic!("{:?}", full.whitelist_problems);
    };
    assert!(problem.contains(".vulnix.toml") && problem.contains("`cve` is not a list"));

    std::fs::write(h.f.state.vuln_db.path(), "{}").unwrap();
    assert_eq!(report().await.state, CveScanState::DatabaseUnreadable);
}

#[tokio::test]
async fn bisect_counts_only_checks_of_one_system_and_steps_over_the_rest() {
    let h = History::new(9, &[]).await;
    // Commit 5 broke the checks. Commit 4 could not be tested, and commit 3 timed out.
    for (at, status) in [
        "passed",
        "passed",
        "passed",
        "timed_out",
        "error",
        "failed",
        "failed",
        "failed",
        "failed",
    ]
    .into_iter()
    .enumerate()
    {
        h.job(at, "trunk", status, X86, &[]).await;
    }
    // Newer jobs that say nothing about it.
    for good in [0, 1, 2] {
        h.job(good, "effect", "failed", X86, &[]).await;
        h.job(good, "reproducibility", "failed", X86, &[]).await;
        h.job(good, "trunk", "failed", "aarch64-linux", &[]).await;
    }
    for bad in [6, 8] {
        h.job(bad, "eval", "passed", X86, &[]).await;
    }
    let run = h.bisect(json!({})).await;
    assert_eq!(run["status"], "not_found", "{run}");
    assert_eq!(run["culpritCommit"], Value::Null);
    assert_eq!(run["lastGood"], h.commits[2].as_str());
    assert_eq!(run["firstBad"], h.commits[5].as_str());
    let skipped = steps(&h, &run)
        .into_iter()
        .filter(|(_, outcome)| outcome == "skip");
    assert_eq!(skipped.map(|(at, _)| at).collect::<Vec<_>>().len(), 2);

    // Once they were tested, the run finds the commit.
    h.job(3, "proposal", "passed", X86, &[]).await;
    h.job(4, "trunk", "passed", X86, &[]).await;
    let run = h.bisect(json!({})).await;
    assert_eq!(run["status"], "found", "{run}");
    assert_eq!(run["culpritCommit"], h.commits[5].as_str());
    assert_eq!(run["culpritParent"], h.commits[4].as_str());
    assert_eq!(
        steps(&h, &run)[..2],
        [(0, "good".into()), (8, "bad".into())]
    );

    // On the other system, the known-good commit fails.
    let run = h.bisect(json!({ "system": "aarch64-linux" })).await;
    assert_eq!(run["status"], "failed", "{run}");
    assert!(
        run["summary"]
            .as_str()
            .unwrap()
            .starts_with("The good revision is bad")
    );
}

#[tokio::test]
async fn bisect_of_a_check_ignores_other_failures() {
    let h = History::new(6, &[]).await;
    let mark = |name: &str| {
        format!("playpen-nix: the check {name} has nix-support/failed, so it counts as failed\n")
    };
    // `unit` exists since commit 1 and breaks at commit 4; `lint` fails from commit 2 on.
    h.job(0, "trunk", "passed", X86, &[check("lint", "lint")])
        .await;
    let outputs = [
        check("lint", "lint"),
        check("unit", "unit"),
        package("unit", "p"),
    ];
    h.job(1, "trunk", "passed", X86, &outputs).await;
    for at in [2, 3] {
        h.job_with_log(at, "trunk", "failed", X86, &outputs, &mark("lint"))
            .await;
    }
    for at in [4, 5] {
        let log = mark("lint") + &mark("unit");
        h.job_with_log(at, "trunk", "failed", X86, &outputs, &log)
            .await;
    }
    let good = h.commits[1].clone();
    let run = h
        .bisect(json!({ "goodRev": good, "predicateValue": "checks.unit" }))
        .await;
    // Whether `unit` passed in a job that failed isn't recorded, and this server has no VMs.
    assert_eq!(run["status"], "not_found", "{run}");
    assert_eq!(run["lastGood"], h.commits[1].as_str());
    assert_eq!(run["firstBad"], h.commits[4].as_str());

    let run = h.bisect(json!({ "predicateValue": "unit" })).await;
    assert_eq!(run["status"], "failed", "{run}");
    assert!(
        run["summary"]
            .as_str()
            .unwrap()
            .contains("no check or package `unit`")
    );
}

#[tokio::test]
async fn bisect_compares_each_package_with_itself() {
    let h = History::new(5, &[]).await;
    let outputs = |tool: &str| [package("tool", tool), package("big", "big-1")];
    // Later commits build only `tool`, which grows by 4 MiB at commit 3.
    for (at, tool) in ["tool-1", "tool-1", "tool-2", "tool-3", "tool-3"]
        .into_iter()
        .enumerate()
    {
        h.job(at, "trunk", "passed", X86, &outputs(tool)).await;
    }
    h.built(0, "big", closure("big-1", &[], 500)).await;
    h.built(0, "tool", closure("tool-1", &["zlib-1.3"], 1))
        .await;
    h.built(2, "tool", closure("tool-2", &["zlib-1.3", "a-1"], 1))
        .await;
    h.built(3, "tool", closure("tool-3", &["zlib-1.2", "a-1"], 2))
        .await;
    let run = h
        .bisect(json!({ "predicateKind": "closure_delta", "predicateValue": "2" }))
        .await;
    assert_eq!(run["status"], "found", "{run}");
    assert_eq!(run["culpritCommit"], h.commits[3].as_str());
    let [change] = &run["culpritChanges"].as_array().unwrap()[..] else {
        panic!("{run}");
    };
    assert_eq!(change["name"], "tool");
    assert_eq!(change["closureDiff"]["sizeDelta"], 3 << 20);

    // An advisory from after all the builds. The tip still has zlib 1.2, commit 2 has not.
    h.advisories(&[("CVE-2024-3", "zlib", "1.3")]);
    let cve = |id: &str| json!({ "predicateKind": "no_cve", "predicateValue": id });
    for id in ["cve-2024-3", ""] {
        let run = h.bisect(cve(id)).await;
        assert_eq!(run["culpritCommit"], h.commits[3].as_str(), "{run}");
    }
    let run = h.bisect(cve("CVE-2024-33")).await;
    assert_eq!(run["status"], "failed", "{run}");
    assert!(
        run["summary"]
            .as_str()
            .unwrap()
            .starts_with("The bad revision is good")
    );

    std::fs::remove_file(h.f.state.vuln_db.path()).unwrap();
    let (status, error) = h.start(&h.f.alice, cve("CVE-2024-3")).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "no_vulnerability_database");
}

#[tokio::test]
async fn runs_end_at_a_restart_and_only_their_owner_or_a_maintainer_cancels_them() {
    let h = History::new(2, &[]).await;
    let project = rows::project_id(&*h.f.project().await);
    // Runs whose search is waiting for the CI slot.
    let running = async |user: &TestUser| {
        let row =
            h.f.state
                .db
                .query_one_raw(statement(
                    "INSERT INTO ci_bisect_runs (project_id, created_by_user_id, good_commit,
                     bad_commit, predicate_kind, target_system, status, created_at)
                 VALUES (?, ?, ?, ?, 'check', 'x86_64-linux', 'running', 0) RETURNING id",
                    [
                        project.as_str().into(),
                        user.user.id.as_str().into(),
                        h.commits[0].as_str().into(),
                        h.commits[1].as_str().into(),
                    ],
                ))
                .await
                .unwrap()
                .unwrap();
        row.try_get_by_index::<i64>(0).unwrap()
    };
    let (first, second) = (running(&h.f.bob).await, running(&h.f.bob).await);
    let (status, error) = h.start(&h.f.bob, json!({})).await;
    assert_eq!(
        (status, &error["code"]),
        (StatusCode::CONFLICT, &json!("too_many_bisects"))
    );

    let cancel = async |user: &TestUser, run: i64| {
        h.f.rest(user, "DELETE", &format!("ci/bisect/{run}"), &[], None)
            .await
    };
    h.f.collaborate(&h.f.carol.user, ProjectRole::Contributor, false)
        .await;
    assert_eq!(cancel(&h.f.carol, first).await.0, StatusCode::FORBIDDEN);
    assert_eq!(cancel(&h.f.bob, first).await.1["status"], "cancelled");
    let third = running(&h.f.bob).await;
    assert_eq!(cancel(&h.f.alice, third).await.1["status"], "cancelled");

    ci_bisect::mark_interrupted(&h.f.state.db).await.unwrap();
    let (_, runs) = h.f.rest(&h.f.bob, "GET", "ci/bisect", &[], None).await;
    let run = runs
        .as_array()
        .unwrap()
        .iter()
        .find(|run| run["id"] == second)
        .unwrap();
    assert_eq!(run["status"], "failed");
    assert!(run["finishedAt"].is_string() && run["canCancel"] == false);
    assert!(run["summary"].as_str().unwrap().contains("restarted"));
    // The interrupted run no longer counts.
    assert_eq!(h.start(&h.f.bob, json!({})).await.0, StatusCode::CREATED);
}

#[tokio::test]
async fn results_of_a_private_input_are_hidden_from_who_cannot_read_it() {
    let rev = "1".repeat(40);
    let locked = json!({
        "type": "git", "url": "http://localhost:7070/alice/secret.git", "rev": rev,
        "narHash": "sha256-5AIVFLRcx8YAwbFTVPTs7YhwJH7JyHfAQsvXmpovcXI=", "lastModified": 1
    });
    let lock = json!({
        "version": 7, "root": "root",
        "nodes": {
            "root": { "inputs": { "secret": "secret" } },
            "secret": { "locked": locked, "original": { "type": "git", "url": locked["url"] } }
        }
    })
    .to_string();
    let h = History::new(2, &[("flake.lock", &lock)]).await;
    super::create_project(&h.f.app, "alice/secret").await;
    super::set_owner(&h.f.state, "alice/secret", &h.f.alice).await;
    h.f.state
        .db
        .execute_unprepared(
            "UPDATE projects SET visibility = 'private' WHERE path = 'alice/secret'",
        )
        .await
        .unwrap();
    h.job(0, "trunk", "passed", X86, &[package("tool", "tool-1")])
        .await;
    h.job(1, "trunk", "failed", X86, &[package("tool", "tool-2")])
        .await;

    let (status, error) = h.start(&h.f.bob, json!({})).await;
    assert_eq!(
        (status, &error["code"]),
        (StatusCode::FORBIDDEN, &json!("ci_output_hidden"))
    );
    let run = h.bisect(json!({})).await;
    assert_eq!(run["status"], "found", "{run}");
    assert!(run["culpritChanges"].is_array() && run["detailsHidden"] == false);

    let resource = format!("ci/bisect/{}", run["id"]);
    let (_, seen) = h.f.rest(&h.f.bob, "GET", &resource, &[], None).await;
    assert_eq!(
        (&seen["status"], &seen["detailsHidden"]),
        (&json!("found"), &json!(true))
    );
    assert_eq!(
        (&seen["summary"], &seen["culpritChanges"]),
        (&Value::Null, &Value::Null)
    );
    assert_eq!(seen["steps"][1]["detail"], "");
    for (user, expected) in [
        (&h.f.alice, StatusCode::OK),
        (&h.f.bob, StatusCode::FORBIDDEN),
    ] {
        let reply = h.f.rest_reply(user, "GET", "trunk/cves", &[], None).await;
        assert_eq!(reply.status, expected);
    }
}

/// No commit has a result yet, so every probe builds in a VM. It needs what the tests of
/// playpen-nix need, and skips itself without it.
#[tokio::test(flavor = "multi_thread")]
async fn bisect_tests_unknown_commits_in_vms() {
    if vm::guest_image().is_none() {
        return;
    }
    let finds = async |h: &History, bisect, culprit: usize, changed| {
        let run = h.bisect(bisect).await;
        assert_eq!(run["culpritCommit"], h.commits[culprit].as_str(), "{run}");
        assert!(run["steps"][0]["reusedCache"] == false, "{run}");
        let changes = run["culpritChanges"].as_array().unwrap();
        let change = changes.iter().find(|change| change["name"] == changed);
        assert!(
            change.is_some_and(|change| change["drvDiff"].is_object()),
            "{run}"
        );
    };
    let checks = async {
        let h = history_of_flakes().await;
        finds(&h, json!({}), 2, "lint").await;
        // What the first run built is no result of a job.
        let unit = json!({ "predicateValue": "checks.unit" });
        finds(&h, unit, 4, "unit").await;
    };
    let closures = async {
        let h = history_of_flakes().await;
        let cve = json!({ "predicateKind": "no_cve", "predicateValue": "CVE-2024-1" });
        finds(&h, cve, 3, "tool").await;
        // Every build of `tool` has the same size.
        let growth = json!({ "predicateKind": "closure_delta", "predicateValue": "0" });
        let run = h.bisect(growth).await;
        assert_eq!(run["status"], "failed", "{run}");
        let summary = run["summary"].as_str().unwrap();
        assert!(
            summary.starts_with("The bad revision is good: Largest growth"),
            "{summary}"
        );
    };
    tokio::join!(checks, closures);
}

/// Seven commits that nothing built yet, on a server whose CI runs in VMs of its own.
async fn history_of_flakes() -> History {
    let mut h = History::new(1, &[]).await;
    let base = Bytes::from(hex::decode(&h.commits[0]).unwrap());
    let mut objects = Objects::new();
    let mut commits: Vec<Bytes> = Vec::new();
    // `lint` breaks at commit 2, OpenSSL is downgraded at 3, and `unit` breaks at 4.
    for at in 0..7u8 {
        let result = |broken| if broken { "exit 1" } else { "echo ok > $out" };
        let (lint, unit) = (result(at >= 2), result(at >= 4));
        let openssl = if at >= 3 { "3.4.1" } else { "3.6.0" };
        let flake = format!(
            r#"{{
  outputs = _: let
    build = name: script: derivation {{
      inherit name; system = "x86_64-linux"; builder = "/bin/sh"; args = [ "-c" script ];
    }};
    openssl = build "openssl-{openssl}" "echo {openssl} > $out";
  in {{
    packages.x86_64-linux.tool = build "tool-1.{at}" "echo ${{openssl}} > $out";
    checks.x86_64-linux.lint = build "lint" "{lint}";
    checks.x86_64-linux.unit = build "unit" "{unit}";
  }};
}}"#
        );
        let parent = commits.last().unwrap_or(&base).clone();
        commits.push(objects.commit_files(50 + at, &[&parent], "x", &[("flake.nix", &flake)]));
    }
    h.f.push(objects, vec![update("main", Some(&base), commits.last())])
        .await;
    h.commits = commits.iter().map(hex::encode).collect();
    h.advisories(&[("CVE-2024-1", "openssl", "3.5.0")]);
    h.f.state.ci = vm::runner(&h.f.state);
    h.f.app = super::router(h.f.state.clone());
    h
}
