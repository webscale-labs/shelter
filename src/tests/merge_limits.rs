//! Histories whose merges take very much work: within the limits they are merged exactly as jj does
//! it, and past them the server stops counting early, says so, and goes on with everything else.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use jj_lib::backend::{CommitId, FileId, TreeId};
use jj_lib::commit::Commit;
use jj_lib::fileset::FilesetExpression;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::revset::{DiffMatchSide, ResolvedRevsetExpression, RevsetFilterPredicate};
use jj_lib::rewrite;
use jj_lib::str_util::{StringExpression, StringPattern};
use sea_orm::ActiveValue::Set;
use serde_json::{Value, json};
use shelter_proto::ObjectKind;
use shelter_proto::git;
use shelter_proto::pb::RefKind;
use treat::axum::http::StatusCode;

use super::fixture::ProjectFixture;
use super::objects::{COMMIT_TIME, Objects, commit_body, object_id};
use super::{router, update};
use crate::server::project::Limits;
use crate::server::reads;
use crate::server::repo::job::{self, LargeMerge, LargeMerges};
use crate::server::repo::merges::{self, TooComplex};
use crate::server::repo::snapshot::Snapshot;
use crate::server::storage::ProjectId;
use crate::server::visitors::{self, ReadPermit};

const PATH: &str = "alice/wide";

/// Builds a history: each commit has its own change ID.
struct History {
    objects: Objects,
    commits: u32,
}

impl History {
    fn new() -> Self {
        Self::from(0)
    }

    /// Change IDs after the first `commits`.
    fn from(commits: u32) -> Self {
        Self {
            objects: Objects::new(),
            commits,
        }
    }

    fn commit(&mut self, parents: &[&Bytes], tree: &[u8], headers: &str) -> Bytes {
        self.commits += 1;
        let mut change = [7; 16];
        change[12..].copy_from_slice(&self.commits.to_be_bytes());
        let headers = format!("change-id {}\n{headers}", git::encode_reverse_hex(&change));
        let message = format!("change {}\n", self.commits);
        let body = commit_body(tree, parents, COMMIT_TIME, &headers, &message);
        self.objects.raw(ObjectKind::Commit, &body)
    }

    /// A commit whose only file `f` is `content`.
    fn file(&mut self, parents: &[&Bytes], content: &str) -> Bytes {
        let tree = self.objects.tree(&[("f", content.as_bytes())]);
        self.commit(parents, &tree, "")
    }

    /// A commit that is a conflict of the trees of the versions `contents` of `f`.
    fn conflict(&mut self, parents: &[&Bytes], contents: &[String]) -> Bytes {
        let trees: Vec<Bytes> = contents
            .iter()
            .map(|text| self.objects.tree(&[("f", text.as_bytes())]))
            .collect();
        let ids: Vec<String> = trees.iter().map(hex::encode).collect();
        self.commit(parents, &trees[0], &format!("jj:trees {}\n", ids.join(" ")))
    }

    /// `width` commits on `base`, then `levels` times as many merges of all of the level before.
    fn crossing(&mut self, base: &Bytes, width: usize, levels: usize) -> Vec<Bytes> {
        let mut level: Vec<Bytes> = (0..width)
            .map(|n| self.file(&[base], &format!("side {n}\n")))
            .collect();
        for at in 0..levels {
            let parents: Vec<&Bytes> = level.iter().collect();
            level = (0..width)
                .map(|n| self.file(&parents, &format!("{at} {n}\n")))
                .collect();
        }
        level
    }

    /// `width` - 1 commits on `base`, and on them `levels` merges, each of the one before and all of
    /// them.
    fn stacked(&mut self, base: &Bytes, width: usize, levels: usize) -> Vec<Bytes> {
        let mut all = vec![base.clone()];
        all.extend((1..width).map(|n| self.file(&[base], &format!("side {n}\n"))));
        for level in 0..levels {
            let parents: Vec<&Bytes> = all.iter().collect();
            all[0] = self.file(&parents, &format!("merge {level}\n"));
        }
        all
    }

    /// `width` commits on `base`, each a conflict of `sides` sides.
    fn conflicts(&mut self, base: &Bytes, width: usize, sides: usize) -> Vec<Bytes> {
        (0..width)
            .map(|n| {
                let versions: Vec<String> = (0..2 * sides - 1)
                    .map(|side| format!("{n} {side}\n"))
                    .collect();
                self.conflict(&[base], &versions)
            })
            .collect()
    }

    fn merge(&mut self, parents: &[Bytes], content: &str) -> Bytes {
        self.file(&parents.iter().collect::<Vec<_>>(), content)
    }
}

/// The project after a push of `history` with `bookmark` at `head`.
async fn pushed(history: History, bookmark: &str, head: &Bytes) -> ProjectFixture {
    let f = ProjectFixture::new(PATH).await;
    f.push(history.objects, vec![update(bookmark, None, Some(head))])
        .await;
    f
}

/// The current state of the project on a server with other limits.
async fn snapshot(f: &ProjectFixture, edit: impl FnOnce(&mut Limits)) -> Snapshot {
    let mut limits = Limits::default();
    edit(&mut limits);
    f.store
        .state(limits)
        .await
        .registry
        .snapshot(&f.project_path())
        .await
        .unwrap()
}

/// Merges the parents of `commit` in a job; gives the refusal, and the steps through the history,
/// the most bytes read for one path and for all, and the most steps of comparing lines.
async fn measure(
    snapshot: &Snapshot,
    commit: &Bytes,
) -> (Result<(), TooComplex>, (usize, u64, u64, u64)) {
    let id = CommitId::from_bytes(commit);
    snapshot
        .with_repo(move |repo| {
            let commit = repo.store().get_commit(&id).unwrap();
            let merged = pollster::block_on(merges::parent_tree(repo.as_ref(), &commit));
            let merged = merged
                .map(drop)
                .map_err(|err| TooComplex::of(&err).expect("a refusal"));
            let (path, all, lines) = job::counted();
            (merged, (job::merge_steps(), path, all, lines))
        })
        .await
        .unwrap()
}

/// The number of trees that jj merges for the parents of `commit`.
async fn terms(snapshot: &Snapshot, commit: &Bytes) -> usize {
    let id = CommitId::from_bytes(commit);
    snapshot
        .with_repo(move |repo| {
            let commit = repo.store().get_commit(&id).unwrap();
            let parents = commit.parent_ids().to_vec();
            let found = rewrite::find_recursive_merge_commits(repo.store(), repo.index(), parents);
            let trees = |id| {
                repo.store()
                    .get_commit(id)
                    .unwrap()
                    .tree_ids()
                    .as_slice()
                    .len()
            };
            found.unwrap().iter().map(trees).sum()
        })
        .await
        .unwrap()
}

/// What jj itself makes of the parents of `commit`, and what the server does.
async fn assert_same_merge(repo: &Arc<ReadonlyRepo>, commit: &Commit) {
    let parents = commit.parents().await.unwrap();
    let ours = merges::merge_commit_trees(repo.as_ref(), &parents)
        .await
        .unwrap();
    let theirs = rewrite::merge_commit_trees(repo.as_ref(), &parents)
        .await
        .unwrap();
    assert_eq!(ours.tree_ids(), theirs.tree_ids(), "{commit:?}");
    assert_eq!(ours.labels(), theirs.labels(), "{commit:?}");
}

fn ids(repo: &Arc<ReadonlyRepo>, expression: &Arc<ResolvedRevsetExpression>) -> Vec<CommitId> {
    use futures::StreamExt as _;
    let found = expression.clone().evaluate(repo.as_ref()).unwrap();
    pollster::block_on(found.stream().map(Result::unwrap).collect())
}

/// Random histories with merges of merges and conflicts: every merge, rebase and filter gives what
/// jj gives, labels included.
#[tokio::test]
async fn merges_within_the_limits_are_those_of_jj() {
    let mut seed = 5u64;
    let mut random = move |below: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % below as u64) as usize
    };
    let mut history = History::new();
    let mut heads = Vec::new();
    for _ in 0..12 {
        let mut commits = vec![history.file(&[], "1\n2\n3\n4\n5\n6\n")];
        for n in 1..30 {
            let mut parents: Vec<Bytes> = Vec::new();
            for _ in 0..[1, 2, 2, 3, 5][random(5)] {
                let recent = commits.len().min(7);
                let parent = &commits[commits.len() - 1 - random(recent)];
                if !parents.contains(parent) {
                    parents.push(parent.clone());
                }
            }
            let parents: Vec<&Bytes> = parents.iter().collect();
            let version = |line: usize| -> String {
                (1..7)
                    .map(|at| {
                        if at == line {
                            format!("{at} {n}\n")
                        } else {
                            format!("{at}\n")
                        }
                    })
                    .collect()
            };
            commits.push(if random(8) == 0 {
                let versions = [version(random(7)), version(0), version(random(7))];
                history.conflict(&parents, &versions)
            } else {
                history.file(&parents, &version(random(7)))
            });
        }
        heads.push(commits.pop().unwrap());
    }
    let head = history.merge(&heads, "all\n");
    let f = pushed(history, "all", &head).await;
    let snapshot = snapshot(&f, |_| {}).await;
    let merges = snapshot
        .with_repo(|repo| {
            let all = ids(repo, &ResolvedRevsetExpression::all());
            let mut merged = 0;
            let mut before: Option<Commit> = None;
            for id in &all {
                let commit = repo.store().get_commit(id).unwrap();
                if commit.parent_ids().len() > 1 {
                    pollster::block_on(assert_same_merge(repo, &commit));
                    merged += 1;
                }
                let Some(before) = before.replace(commit.clone()) else {
                    continue;
                };
                if commit.parent_ids().is_empty() {
                    continue;
                }
                pollster::block_on(async {
                    let ours = merges::rebase_to_dest_parent(repo.as_ref(), &commit, &before)
                        .await
                        .unwrap();
                    let source = std::slice::from_ref(&commit);
                    let theirs = rewrite::rebase_to_dest_parent(repo.as_ref(), source, &before)
                        .await
                        .unwrap();
                    assert_eq!(
                        (ours.tree_ids(), ours.labels()),
                        (theirs.tree_ids(), theirs.labels())
                    );

                    let onto = vec![before.id().clone()];
                    let mut one = repo.start_transaction();
                    let ours = merges::rebase(one.repo_mut(), &commit, onto.clone())
                        .await
                        .unwrap()
                        .tree();
                    let mut other = repo.start_transaction();
                    let rewriter =
                        rewrite::CommitRewriter::new(other.repo_mut(), commit.clone(), onto);
                    let theirs = rewriter.rebase().await.unwrap().tree();
                    assert_eq!(
                        (ours.tree_ids(), ours.labels()),
                        (theirs.tree_ids(), theirs.labels())
                    );
                });
            }
            let files =
                || FilesetExpression::prefix_path(RepoPathBuf::from_internal_string("f").unwrap());
            let filter = ResolvedRevsetExpression::filter;
            let ours = ids(repo, &merges::changes(repo, files()));
            assert_eq!(
                ours,
                ids(repo, &filter(RevsetFilterPredicate::File(files())))
            );
            assert!(ours.len() > 100 && ours.len() < all.len(), "{}", ours.len());
            for side in [
                DiffMatchSide::Either,
                DiffMatchSide::Left,
                DiffMatchSide::Right,
            ] {
                for text in ["1", "3 7", "6 2"] {
                    let text = StringExpression::pattern(StringPattern::substring(text));
                    let lines = filter(RevsetFilterPredicate::DiffLines {
                        text,
                        files: files(),
                        side,
                    });
                    assert_eq!(
                        ids(repo, &merges::guard(repo, &lines)),
                        ids(repo, &lines),
                        "{side:?}"
                    );
                }
            }
            merged
        })
        .await
        .unwrap();
    assert!(merges > 100, "{merges}");
}

/// Every hostile shape is merged as by jj with exactly the terms and steps it takes, and refused
/// with one less of either.
#[tokio::test]
async fn each_limit_holds_to_the_last_step() {
    let mut history = History::new();
    let base = history.file(&[], "base\n");
    let shapes = [
        ("one level", history.crossing(&base, 12, 1)),
        ("crossing", history.crossing(&base, 3, 4)),
        ("stacked", history.stacked(&base, 20, 6)),
        ("conflicts", history.conflicts(&base, 5, 9)),
    ]
    .map(|(name, parents)| (name, history.merge(&parents, "merge\n")));
    let heads: Vec<Bytes> = shapes.iter().map(|(_, merge)| merge.clone()).collect();
    let head = history.merge(&heads, "all\n");
    let f = pushed(history, "all", &head).await;
    let roomy = snapshot(&f, |_| {}).await;
    for (name, merge) in shapes {
        let terms = terms(&roomy, &merge).await;
        let (merged, (steps, ..)) = measure(&roomy, &merge).await;
        assert_eq!(merged, Ok(()), "{name}");
        assert!(terms > 20, "{name}: {terms}");
        let with = async |max_terms, max_steps| {
            let snapshot = snapshot(&f, |limits| {
                limits.max_merge_terms = max_terms;
                limits.max_merge_steps = max_steps;
            });
            measure(&snapshot.await, &merge).await.0
        };
        assert_eq!(
            with(terms, steps).await,
            Ok(()),
            "{name}: {terms} terms, {steps} steps"
        );
        assert_eq!(
            with(terms - 1, steps).await,
            Err(TooComplex::Terms),
            "{name}"
        );
        assert_eq!(
            with(terms, steps - 1).await,
            Err(TooComplex::History),
            "{name}"
        );
    }
}

/// Shapes that took jj minutes are refused after a counted number of steps, before a file is read.
#[tokio::test]
async fn hostile_histories_are_refused_early() {
    let mut history = History::new();
    let base = history.file(&[], "base\n");
    let shapes = [
        ("one level", history.crossing(&base, 100, 1)),
        ("crossing", history.crossing(&base, 3, 40)),
        ("stacked", history.stacked(&base, 1000, 16)),
        ("conflicts", history.conflicts(&base, 5, 500)),
    ]
    .map(|(name, parents)| (name, history.merge(&parents, "merge\n")));
    let heads: Vec<Bytes> = shapes.iter().map(|(_, merge)| merge.clone()).collect();
    let head = history.merge(&heads, "all\n");
    let f = pushed(history, "all", &head).await;
    let snapshot = snapshot(&f, |_| {}).await;
    for (name, merge) in shapes {
        let (merged, (steps, _, bytes, _)) = measure(&snapshot, &merge).await;
        // The stacked merges have few terms, but every one of their parents is an ancestor of the rest.
        let (reason, most) = match name {
            "stacked" => (
                TooComplex::History,
                Limits::default().max_merge_steps + 2_000,
            ),
            _ => (TooComplex::Terms, 2_000_000),
        };
        assert_eq!(merged, Err(reason), "{name}");
        assert!(steps < most, "{name}: {steps} steps");
        assert_eq!(bytes, 0, "{name}");
    }
}

/// The bytes of all versions of one file, and of all files of a merge, are counted before they are
/// read, and the lines before they are compared.
#[tokio::test]
async fn versions_are_counted_before_they_are_merged() {
    let mut history = History::new();
    let text = |n: usize| -> String {
        (0..2000)
            .map(|line| {
                if line == 100 * n {
                    format!("side {n}\n")
                } else {
                    format!("{line}\n")
                }
            })
            .collect()
    };
    let base = history.file(&[], &text(1000));
    let sides: Vec<Bytes> = (0..10).map(|n| history.file(&[&base], &text(n))).collect();
    let large = history.merge(&sides, "merge\n");
    let reversed = [
        (0..2000).rev().collect::<Vec<_>>(),
        (0..2000).map(|n| n ^ 1).collect(),
    ];
    let sides = reversed.map(|lines| {
        let text: String = lines.into_iter().map(|line| format!("{line}\n")).collect();
        history.file(&[&base], &text)
    });
    let turned = history.merge(&sides, "merge\n");
    let head = history.merge(&[large.clone(), turned.clone()], "all\n");
    let f = pushed(history, "all", &head).await;
    let roomy = snapshot(&f, |_| {}).await;
    let (merged, (_, path, all, _)) = measure(&roomy, &large).await;
    assert_eq!(merged, Ok(()));
    // Ten sides, and between them nine times their base, of about 9 kB each.
    assert!(
        path > 19 * 8_000 && path < 19 * 10_000 && all > path,
        "{path} {all}"
    );
    let with = async |edit: fn(&mut Limits, u64), limit: u64, merge: &Bytes| {
        measure(&snapshot(&f, |limits| edit(limits, limit)).await, merge).await
    };
    let of_path = |limits: &mut Limits, limit| limits.max_merge_path_bytes = limit;
    assert_eq!(with(of_path, path, &large).await.0, Ok(()));
    let (refused, (_, read, ..)) = with(of_path, path / 2, &large).await;
    assert_eq!(refused, Err(TooComplex::Bytes));
    assert!(read < path / 2 + 10_000, "{read}");

    let (merged, (.., lines)) = measure(&roomy, &turned).await;
    assert_eq!(merged, Ok(()));
    assert!(lines > 2_000 * 2_000 / 2, "{lines}");
    let of_lines = |limits: &mut Limits, limit| limits.max_line_steps = limit;
    assert_eq!(with(of_lines, lines, &turned).await.0, Ok(()));
    let (refused, (.., counted)) = with(of_lines, lines / 2, &turned).await;
    assert_eq!(refused, Err(TooComplex::Lines));
    assert!(counted < lines / 2 + 4_000 * 32, "{counted}");
}

/// Merges that hold much memory wait for each other; the others don't.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn large_merges_wait_for_memory() {
    let mut history = History::new();
    let base = history.file(&[], &"base\n".repeat(4000));
    let sides: Vec<Bytes> = (0..3)
        .map(|n| history.file(&[&base], &format!("{n}\n{}", "base\n".repeat(4000))))
        .collect();
    let large = history.merge(&sides, "merge\n");
    let small = history.file(&[&large], "small\n");
    let f = pushed(history, "all", &small).await;
    let snapshot = snapshot(&f, |limits| limits.large_merge_bytes = 50_000).await;
    let all = snapshot.project().caches().large_merges.clone();
    let count = Limits::default().large_merges as u8;
    let of = |n, visitor| LargeMerge {
        project: ProjectId::new([n; 16]),
        visitor,
    };
    let others: Vec<LargeMerge> = (0..count).map(|n| of(n, false)).collect();
    others.iter().for_each(|&of| all.take(of, || true).unwrap());
    let small = CommitId::from_bytes(&small);
    assert_eq!(snapshot.commit_diff(&small).await.unwrap().files.len(), 1);
    let large = CommitId::from_bytes(&large);
    let mut waiting = std::pin::pin!(snapshot.commit_diff(&large));
    let waited = tokio::time::timeout(Duration::from_millis(300), &mut waiting).await;
    assert!(waited.is_err(), "a large merge ran without a permit");
    // One that waited too long says that the server is busy, which nothing remembers.
    let limits = Limits {
        large_merge_bytes: 50_000,
        large_merges: 1,
        revset_timeout: Duration::from_secs(4),
        ..Limits::default()
    };
    let state = f.store.state(limits).await;
    let project = state.registry.get(&f.project_path()).await.unwrap();
    project
        .caches()
        .large_merges
        .take(others[0], || true)
        .unwrap();
    let id = large.hex();
    let refused = reads::diff(&state, &f.project_path(), &id)
        .await
        .unwrap_err();
    assert_eq!(
        (refused.status, refused.code),
        (StatusCode::SERVICE_UNAVAILABLE, "merges_busy")
    );
    project.caches().large_merges.give_back(others[0]);
    let view = reads::diff(&state, &f.project_path(), &id).await.unwrap();
    assert!(!view.too_complex && view.files.len() == 1);

    others.iter().for_each(|&of| all.give_back(of));
    assert_eq!(waiting.await.unwrap().files.len(), 1);
    // It gave its permit back.
    others.iter().for_each(|&of| all.take(of, || true).unwrap());
    assert!(all.take(others[0], || true).is_err());
    // The last one is for other projects.
    others.iter().for_each(|&of| all.give_back(of));
    (1..count).for_each(|_| all.take(others[0], || true).unwrap());
    assert!(all.take(others[0], || true).is_err());
    all.take(others[1], || true).unwrap();

    // Visitors leave one to users, in all and in each project.
    let all = LargeMerges::new(count.into());
    all.take(of(0, true), || true).unwrap();
    assert!(all.take(of(0, true), || true).is_err());
    all.take(of(1, true), || true).unwrap();
    assert!(all.take(of(2, true), || true).is_err());
    all.take(of(0, false), || true).unwrap();
    all.give_back(of(0, false));
    all.take(of(2, false), || true).unwrap();

    // The diff of a visitor waits for that of another in the project, and a user's doesn't.
    let state = f.store.state(Limits {
        large_merge_bytes: 50_000,
        ..Limits::default()
    });
    let state = state.await;
    let path = f.project_path();
    let project = state.registry.get(&path).await.unwrap();
    let all = &project.caches().large_merges;
    let other = LargeMerge {
        project: project.id,
        visitor: true,
    };
    all.take(other, || true).unwrap();
    let permit = Some(ReadPermit::for_test());
    let of_visitor = visitors::within(&permit, reads::diff(&state, &path, &id));
    let mut of_visitor = std::pin::pin!(of_visitor);
    let waited = tokio::time::timeout(Duration::from_millis(300), &mut of_visitor).await;
    assert!(
        waited.is_err(),
        "the diff of a visitor took the room of users"
    );
    let of_user = tokio::time::timeout(Duration::from_secs(4), reads::diff(&state, &path, &id));
    let of_user = of_user.await.expect("a user waits for visitors").unwrap();
    assert_eq!(of_user.files.len(), 1);
    all.give_back(other);
    assert_eq!(of_visitor.await.unwrap().files.len(), 1);
}

/// A project with the bookmark `hostile`, a merge of crossing merges, which changes `f` itself, with
/// one commit on it.
async fn hostile_project() -> (ProjectFixture, Bytes, Bytes, Bytes) {
    let mut history = History::new();
    let base = history.file(&[], "base\n");
    let f = pushed(history, "main", &base).await;
    let mut history = History::from(1);
    let parents = history.crossing(&base, 3, 14);
    let merge = history.merge(&parents, "needle\n");
    let top = history.file(&[&merge], "top\n");
    f.push(history.objects, vec![update("hostile", None, Some(&top))])
        .await;
    (f, base, merge, top)
}

/// What reads the merge says it is too complex, and everything beside it works.
#[tokio::test]
async fn a_merge_past_the_limits_is_named_and_the_rest_is_read() {
    let (f, base, merge, top) = hostile_project().await;
    let read = async |resource: &str, query: &[(&str, &str)]| {
        f.rest(&f.alice, "GET", resource, query, None).await
    };
    let id = hex::encode(&merge);
    let (status, body) = read(&format!("diff/{id}"), &[]).await;
    assert_eq!(
        (status, &body["code"]),
        (StatusCode::UNPROCESSABLE_ENTITY, &json!("too_complex")),
        "{body}"
    );
    assert!(
        body["message"].as_str().unwrap().contains("jj diff"),
        "{body}"
    );
    let (status, body) = read(&format!("diff/{}", hex::encode(&top)), &[]).await;
    assert_eq!(
        (status, &body["files"][0]["path"]),
        (StatusCode::OK, &json!("f")),
        "{body}"
    );
    // The page gets the commit, and that its diff is missing.
    let view = reads::diff(&f.state, &f.project_path(), &id).await.unwrap();
    assert!(view.too_complex && view.files.is_empty());
    assert_eq!(view.commit.commit_id, id);
    // A comparison merges nothing.
    let range = format!("compare/{}/{id}", hex::encode(&base));
    let (status, body) = read(&range, &[]).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Logs: as in Git, a merge changes a path if it differs from every parent.
    let commits = |body: &Value| -> Vec<String> {
        let commits = body["commits"].as_array().unwrap();
        commits
            .iter()
            .map(|commit| commit["commitId"].as_str().unwrap().to_owned())
            .collect()
    };
    for (query, listed) in [
        (vec![("revset", "::hostile")], true),
        (vec![("revset", "::hostile ~ empty()")], true),
        (vec![("revset", "diff_lines(\"needle\")")], false),
    ] {
        let (status, body) = read("log", &query).await;
        assert_eq!(status, StatusCode::OK, "{query:?} {body}");
        let found = commits(&body);
        assert_eq!(found.contains(&id), listed, "{query:?} {found:?}");
        assert!(found.contains(&hex::encode(&top)), "{query:?} {found:?}");
    }
    let page = reads::path_log(&f.state, &f.project_path(), Some("::hostile"), "f", 0, None).await;
    let found: Vec<String> = (page.unwrap().commits.into_iter())
        .map(|commit| commit.commit_id)
        .collect();
    assert!(found.contains(&id), "{found:?}");
    let (status, _) = read("files/hostile/f", &[]).await;
    assert_eq!(status, StatusCode::OK);
}

/// A proposal that the server can't rebase says so in its gates and is refused, and another one in
/// the project merges.
#[tokio::test]
async fn a_proposal_past_the_limits_blocks_only_itself() {
    let (f, base, merge, top) = hostile_project().await;
    f.configure(|row| {
        row.trunk_merge_approvals_required = Set(0);
        row.trunk_merge_no_conflicts = Set(false);
    })
    .await;
    let mut history = History::from(1000);
    let tree = history
        .objects
        .tree(&[("f", b"base\n"), ("trunk", b"trunk\n")]);
    let trunk = history.commit(&[&base], &tree, "");
    let tree = history
        .objects
        .tree(&[("f", b"base\n"), ("good", b"good\n")]);
    let good = history.commit(&[&base], &tree, "");
    let updates = vec![
        update("main", Some(&base), Some(&trunk)),
        update("good", None, Some(&good)),
    ];
    f.push(history.objects, updates).await;
    for bookmark in ["hostile", "good"] {
        let body = json!({ "title": bookmark, "source": { "bookmark": bookmark } });
        let (status, body) = f.rest(&f.alice, "POST", "proposals", &[], Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let (status, detail) = f.rest(&f.dave, "GET", "proposals/1", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    let gates = &detail["groups"][0]["gates"];
    assert_eq!(gates["mergeable"], false, "{detail}");
    assert_eq!(gates["complexity"]["satisfied"], false, "{detail}");
    let changes = gates["complexity"]["complex_change_ids"]
        .as_array()
        .unwrap();
    let commits = detail["commits"].as_array().unwrap();
    let merge = commits
        .iter()
        .find(|commit| commit["commit_id"] == hex::encode(&merge))
        .unwrap();
    assert!(changes.contains(&merge["change_id"]), "{gates}");
    let (status, list) = f.rest(&f.dave, "GET", "proposals", &[], None).await;
    assert_eq!(
        (status, list["proposals"].as_array().unwrap().len()),
        (StatusCode::OK, 2),
        "{list}"
    );

    let land = async |number: u32, head: &Bytes, strategy: &str| {
        let body = json!({ "head_commit_id": hex::encode(head), "strategy": strategy });
        f.rest(
            &f.dave,
            "POST",
            &format!("proposals/{number}/merge"),
            &[],
            Some(body),
        )
        .await
    };
    for strategy in ["rebase", "squash"] {
        let (status, refused) = land(1, &top, strategy).await;
        assert_eq!(
            (status, &refused["code"]),
            (StatusCode::CONFLICT, &json!("not_mergeable")),
            "{refused}"
        );
        assert!(
            refused["message"].as_str().unwrap().contains("too complex"),
            "{refused}"
        );
    }
    let (status, merged) = land(2, &good, "rebase").await;
    assert_eq!(status, StatusCode::OK, "{merged}");
    assert_ne!(f.target(RefKind::Bookmark, "main").await.unwrap(), trunk);
    // Moving on, the refused one can be closed.
    let body = json!({ "state": "closed" });
    let (status, closed) = f
        .rest(&f.alice, "PATCH", "proposals/1", &[], Some(body))
        .await;
    assert_eq!(status, StatusCode::OK, "{closed}");
}

/// That files are too large to merge only shows when it is tried: nothing lands, with the reason. A
/// squash doesn't merge the versions in between, so it may still work.
#[tokio::test]
async fn a_rebase_that_turns_out_too_large_leaves_the_squash() {
    let mut history = History::new();
    let base = history.file(&[], &"base\n".repeat(1000));
    let f = pushed(history, "main", &base).await;
    let mut history = History::from(1);
    let large = history.file(
        &[&base],
        &format!("{}{}", "side\n".repeat(4000), "base\n".repeat(1000)),
    );
    let side = history.file(&[&large], &format!("side\n{}", "base\n".repeat(1000)));
    let trunk = history.file(&[&base], &format!("{}trunk\n", "base\n".repeat(1000)));
    let updates = vec![
        update("main", Some(&base), Some(&trunk)),
        update("side", None, Some(&side)),
    ];
    f.push(history.objects, updates).await;
    f.configure(|row| row.trunk_merge_approvals_required = Set(0))
        .await;
    let body = json!({ "title": "Side", "source": { "bookmark": "side" } });
    let (status, detail) = f.rest(&f.alice, "POST", "proposals", &[], Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");
    let limits = Limits {
        max_merge_path_bytes: 20_000,
        ..Limits::default()
    };
    let app = router(f.store.state(limits).await);
    let merge = async |strategy: &str, dry_run: &str| {
        let body = json!({ "head_commit_id": hex::encode(&side), "strategy": strategy });
        let query = [("dry_run", dry_run)];
        let resource = "proposals/1/merge";
        super::rest(&app, &f.dave, "POST", PATH, resource, &query, Some(body)).await
    };
    // The dialog previews the rebase first. The second time, nobody tries it again.
    for dry_run in ["true", "false"] {
        let reply = merge("rebase", dry_run).await;
        assert_eq!(
            reply.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{:?}",
            reply.body
        );
        assert_eq!(reply.json()["code"], "too_complex");
    }
    assert_eq!(f.target(RefKind::Bookmark, "main").await.unwrap(), trunk);
    for dry_run in ["true", "false"] {
        let reply = merge("squash", dry_run).await;
        assert_eq!(reply.status, StatusCode::OK, "{:?}", reply.body);
    }
    assert_ne!(f.target(RefKind::Bookmark, "main").await.unwrap(), trunk);
}

/// jj starts reads of trees ahead and leaves them alone while it waits for a file. They must not keep
/// the database connections that the file needs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trees_read_ahead_do_not_hold_up_a_file() {
    let mut objects = Objects::new();
    let trees: Vec<Bytes> = (0..200)
        .map(|n| objects.tree(&[("f", format!("{n}\n").as_bytes())]))
        .collect();
    let folders: Vec<String> = (0..trees.len()).map(|n| format!("{n:03}")).collect();
    let entries: Vec<(&str, &str, &[u8])> = folders
        .iter()
        .zip(&trees)
        .map(|(name, id)| ("40000", name.as_str(), &id[..]))
        .collect();
    let root = objects.tree_entries(&entries);
    let commit = objects.commit(1, &[], &root, "all");
    let f = ProjectFixture::new(PATH).await;
    f.push(objects, vec![update("main", None, Some(&commit))])
        .await;
    // Nothing is cached, and every read goes to the store.
    let snapshot = snapshot(&f, |limits| {
        limits.whole_pack_cache_limit = 0;
        limits.cache_bytes = 0;
    })
    .await;
    let read = snapshot.with_repo(move |repo| {
        let backend = repo.store().backend();
        let root = jj_lib::repo_path::RepoPath::root();
        let trees: Vec<TreeId> = trees.iter().map(|id| TreeId::from_bytes(id)).collect();
        futures::executor::block_on(async {
            let mut ahead: Vec<_> = trees.iter().map(|id| backend.read_tree(root, id)).collect();
            for tree in &mut ahead {
                let _ = futures::poll!(tree);
            }
            let file = FileId::from_bytes(&object_id(ObjectKind::File, b"7\n"));
            let read = tokio::time::timeout(Duration::from_secs(5), backend.read_file(root, &file));
            read.await.map(|file| file.is_ok())
        })
    });
    assert_eq!(read.await.unwrap(), Ok(true));
}

/// The deadline of a log passes while a filter looks at a merge that is too complex. The job ends
/// there, and jj doesn't merge the parents after all, which would overflow the stack.
#[tokio::test(flavor = "multi_thread")]
async fn a_filter_ends_with_its_job() {
    let mut history = History::new();
    let base = history.file(&[], "base\n");
    let crossing = history.crossing(&base, 3, 3_000);
    let tops: Vec<Bytes> = (0..20)
        .map(|n| history.merge(&crossing, &format!("top {n}\n")))
        .collect();
    let head = history.merge(&tops, "all\n");
    let f = pushed(history, "hostile", &head).await;
    let limits = Limits {
        revset_timeout: Duration::from_millis(50),
        max_merge_steps: usize::MAX,
        ..Limits::default()
    };
    let app = router(f.store.state(limits).await);
    let query = [("revset", "diff_lines(\"nothing\")")];
    let read = super::rest(&app, &f.alice, "GET", PATH, "log", &query, None);
    let reply = tokio::time::timeout(Duration::from_secs(60), read)
        .await
        .expect("the job stops");
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.json()["code"], "timeout");
}

/// Conflicts of many sides cost each reader as many times as much, so they are counted first.
#[tokio::test]
async fn wide_conflicts_of_many_files_are_refused() {
    let mut history = History::new();
    let base = history.file(&[], "base\n");
    let names: Vec<String> = (0..2_000).map(|n| format!("{n:04}")).collect();
    let trees: Vec<Bytes> = (0..6)
        .map(|n| {
            let blob = (history.objects).raw(ObjectKind::File, format!("{n}\n").as_bytes());
            let entries: Vec<(&str, &str, &[u8])> = names
                .iter()
                .map(|name| ("100644", name.as_str(), &blob[..]))
                .collect();
            let files = history.objects.tree_entries(&entries);
            history
                .objects
                .tree_entries(&[("40000", "folder", &files[..])])
        })
        .collect();
    let mut wide = |sides: usize, shift: usize| {
        let ids: Vec<String> = (0..2 * sides - 1)
            .map(|at| hex::encode(&trees[(at / 2 + shift) % 3 + 3 * (at % 2)]))
            .collect();
        let headers = format!("jj:trees {}\n", ids.join(" "));
        history.commit(&[&base], &trees[0], &headers)
    };
    let (one, two, few) = (wide(1000, 0), wide(1000, 1), wide(3, 0));
    let merge = history.file(&[&one, &two], "merge\n");
    let head = history.file(&[&merge, &few], "head\n");
    let f = pushed(history, "all", &head).await;
    let started = std::time::Instant::now();
    for (resource, commit) in [("diff", &one), ("conflicts", &one), ("diff", &merge)] {
        let resource = format!("{resource}/{}", hex::encode(commit));
        let (status, body) = f.rest(&f.alice, "GET", &resource, &[], None).await;
        assert_eq!(
            (status, &body["code"]),
            (StatusCode::UNPROCESSABLE_ENTITY, &json!("too_complex")),
            "{resource}"
        );
    }
    assert!(started.elapsed() < Duration::from_secs(5));
    let resource = format!("conflicts/{}", hex::encode(&few));
    let (status, body) = f.rest(&f.alice, "GET", &resource, &[], None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A patch shows whole lines, so nothing compares the words in them.
#[tokio::test]
async fn long_lines_of_hostile_words_are_shown() {
    let words = |words: Vec<usize>| -> String {
        let words: Vec<String> = words.iter().map(usize::to_string).collect();
        words.join(" ") + "\n"
    };
    let mut history = History::new();
    let old = words((0..20_000).flat_map(|n| [n + 1, n]).collect());
    let new = words((0..20_000).collect());
    let base = history.file(&[], &old);
    let top = history.file(&[&base], &new);
    let f = pushed(history, "main", &top).await;
    let resource = format!("diff/{}", hex::encode(&top));
    let (status, body) = f.rest(&f.alice, "GET", &resource, &[], None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let file = &body["files"][0];
    assert_eq!(
        (&file["additions"], &file["deletions"]),
        (&json!(1), &json!(1))
    );
    assert!(file["patch"].as_str().unwrap().contains(&format!("+{new}")));
}

/// Blame passes over a merge that changes nothing, and compares the versions on both sides of it.
#[tokio::test]
async fn blame_counts_the_versions_it_compares() {
    let lines =
        |lines: Vec<usize>| -> String { lines.iter().map(|line| format!("{line}\n")).collect() };
    let (up, down) = (
        lines((0..5_000).collect()),
        lines((0..5_000).rev().collect()),
    );
    let mut history = History::new();
    let base = history.file(&[], &format!("x\n-\n{up}"));
    let one = history.file(&[&base], &format!("a\n-\n{up}"));
    let two = history.file(&[&base], "x\n-\nb\n");
    let merge = history.file(&[&one, &two], "a\n-\nb\n");
    let text = format!("a\n-\n{down}");
    let top = history.file(&[&merge], &text);
    let f = pushed(history, "main", &top).await;
    let blame = async |max_line_steps: u64| {
        let snapshot = snapshot(&f, |limits| limits.max_line_steps = max_line_steps).await;
        let root = snapshot.repo().store().root_commit_id().clone();
        let path = RepoPathBuf::from_internal_string("f").unwrap();
        let top = CommitId::from_bytes(&top);
        let origin = snapshot.line_origin(&root, &top, &path, Bytes::from(text.clone()), 0);
        origin.await.unwrap()
    };
    let origin = blame(Limits::default().max_line_steps).await;
    assert_eq!(origin, Some((CommitId::from_bytes(&one), 0)));
    assert_eq!(blame(1_000_000).await, None);
}

/// Terms of a conflicted parent that cancel each other don't count as a change of a path.
#[tokio::test]
async fn filters_simplify_a_conflicted_parent() {
    let mut history = History::new();
    let base = history.file(&[], "base\n");
    let blob = history.objects.raw(ObjectKind::File, b"file\n");
    let inner = ["1\n", "2\n", "3\n"].map(|text| history.objects.tree(&[("q", text.as_bytes())]));
    let file = history.objects.tree_entries(&[("100644", "n", &blob[..])]);
    let folders = inner.map(|id| history.objects.tree_entries(&[("40000", "n", &id[..])]));
    let terms = [&folders[0], &folders[1], &file, &file, &folders[2]].map(hex::encode);
    let headers = format!("jj:trees {}\n", terms.join(" "));
    let conflict = history.commit(&[&base], &folders[0], &headers);
    let top = history.commit(&[&conflict], &folders[0], "");
    let f = pushed(history, "side", &top).await;
    let snapshot = snapshot(&f, |_| {}).await;
    let same = snapshot.with_repo(|repo| {
        let files = FilesetExpression::file_path(RepoPathBuf::from_internal_string("n").unwrap());
        let filter = ResolvedRevsetExpression::filter(RevsetFilterPredicate::File(files));
        (ids(repo, &filter), ids(repo, &merges::guard(repo, &filter)))
    });
    let (theirs, ours) = same.await.unwrap();
    assert_eq!(ours, theirs);
    assert!(!ours.contains(&CommitId::from_bytes(&top)));
}

/// What jj keeps in memory for one file is counted: the tables of areas nested in each other, and the
/// markers and labels that it writes at each conflict.
#[tokio::test]
async fn one_file_takes_bounded_memory() {
    let mut history = History::new();
    let base = history.file(&[], "base\n");
    let lines = |tag: &str| -> String { (0..60_000).map(|n| format!("{tag}{n:x}\n")).collect() };
    let nested: String = (0..60).map(|n| format!("{}\n{n}\n", n + 1)).collect();
    let one = history.file(&[&base], &(nested + &lines("a")));
    let flat: String = (0..60).map(|n| format!("{n}\n")).collect();
    let two = history.file(&[&one], &(flat + &lines("b")));
    let hunks = |tag: &str| -> String { (0..500).map(|n| format!("{tag}\ns{n:x}\n")).collect() };
    let marked = |tag: &str| "<".repeat(100_000) + "\n" + &hunks(tag);
    let [old, left, right] = ["b", "c", "d"].map(marked);
    let marker = history.conflict(&[&two], &[left, old, right]);
    let trees = ["c", "b", "d"].map(|tag| history.objects.tree(&[("f", hunks(tag).as_bytes())]));
    let labels = ["x", "y", "z"].map(|label| label.repeat(100_000));
    let headers = format!(
        "jj:trees {}\njj:conflict-labels {}\n",
        trees.each_ref().map(hex::encode).join(" "),
        labels.join("\n ")
    );
    let labeled = history.commit(&[&marker], &trees[0], &headers);
    let f = pushed(history, "side", &labeled).await;
    for commit in [&two, &marker, &labeled] {
        let resource = format!("diff/{}", hex::encode(commit));
        let (status, body) = f.rest(&f.alice, "GET", &resource, &[], None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["files"][0]["tooLarge"], true, "{resource}");
    }
    let resource = format!("conflicts/{}/f", hex::encode(&labeled));
    let reply = f.rest_reply(&f.alice, "GET", &resource, &[], None).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.body.len() < 20 << 20, "{}", reply.body.len());
}

/// The patches of a diff share one budget. Those after it are only counted.
#[tokio::test]
async fn a_diff_carries_a_bounded_answer() {
    let mut history = History::new();
    let base = history.file(&[], "base\n");
    let text = "0123456789\n".repeat(1_000);
    let names: Vec<String> = (0..10).map(|n| n.to_string()).collect();
    let files: Vec<(&str, &[u8])> = names
        .iter()
        .map(|name| (name.as_str(), text.as_bytes()))
        .collect();
    let tree = history.objects.tree(&files);
    let top = history.commit(&[&base], &tree, "");
    let f = pushed(history, "main", &top).await;
    let snapshot = snapshot(&f, |limits| limits.max_diff_bytes = 40_000).await;
    let diff = snapshot.commit_diff(&CommitId::from_bytes(&top)).await;
    let files = diff.unwrap().files;
    let patches = files.iter().filter(|file| file.patch.is_some()).count();
    assert!((2..5).contains(&patches), "{patches}");
    let added: Vec<_> = files
        .iter()
        .filter(|file| file.additions == 1_000)
        .collect();
    assert_eq!(added.len(), 10);
    assert!(
        added
            .iter()
            .all(|file| file.patch.is_some() != file.patch_too_large)
    );
}

/// Few objects can make very many folders, whose paths jj all holds at once.
#[tokio::test]
async fn folders_count_with_their_paths() {
    let mut history = History::new();
    let base = history.file(&[], "base\n");
    let mut tree = history.objects.tree(&[("f", b"x\n")]);
    let names: Vec<String> = (0..10).map(|n| n.to_string()).collect();
    for _ in 0..3 {
        let entries: Vec<(&str, &str, &[u8])> = names
            .iter()
            .map(|name| ("40000", name.as_str(), &tree[..]))
            .collect();
        tree = history.objects.tree_entries(&entries);
    }
    for n in 0..15 {
        let name = format!("{n:x}").repeat(250);
        tree = (history.objects).tree_entries(&[("40000", name.as_str(), &tree[..])]);
    }
    let top = history.commit(&[&base], &tree, "");
    let f = pushed(history, "main", &top).await;
    let top = CommitId::from_bytes(&top);
    let diff = snapshot(&f, |_| {}).await.commit_diff(&top).await.unwrap();
    assert_eq!(diff.changed, 1_001);
    let little = snapshot(&f, |limits| limits.max_merge_bytes = 1 << 20).await;
    let refused = little.commit_diff(&top).await.unwrap_err();
    assert_eq!(refused.code, "too_complex");
    for refused in [
        little.archive(&top, "x").await.map(drop),
        little.pages(&top).await.map(drop),
    ] {
        assert_eq!(refused.unwrap_err().code, "too_complex");
    }
}

/// jj compares each pair of commits for these functions.
#[tokio::test]
async fn point_functions_take_few_commits() {
    let mut history = History::new();
    let mut head = history.file(&[], "base\n");
    let tree = history.objects.tree(&[("f", b"base\n")]);
    for _ in 0..110 {
        head = history.commit(&[&head], &tree, "");
    }
    let f = pushed(history, "main", &head).await;
    for function in ["fork_point", "merge_point"] {
        for (of, expected) in [
            ("all()", StatusCode::BAD_REQUEST),
            ("latest(all(), 3)", StatusCode::OK),
        ] {
            let revset = format!("{function}({of})");
            let query = [("revset", revset.as_str())];
            let (status, body) = f.rest(&f.alice, "GET", "log", &query, None).await;
            assert_eq!(status, expected, "{revset} {body}");
        }
    }
}

/// Jobs of a project that wait for each other leave the server's permits to other projects.
#[tokio::test(flavor = "multi_thread")]
async fn a_busy_project_leaves_room_for_others() {
    let mut history = History::new();
    let base = history.file(&[], "base\n");
    let f = pushed(history, "main", &base).await;
    let snapshot = Arc::new(snapshot(&f, |_| {}).await);
    let (stop, stopped) = std::sync::mpsc::channel::<()>();
    let stopped = Arc::new(std::sync::Mutex::new(stopped));
    let jobs: Vec<_> = (0..Limits::default().jj_jobs)
        .map(|_| {
            let (snapshot, stopped) = (snapshot.clone(), stopped.clone());
            tokio::spawn(async move {
                let wait = move |_: &Arc<ReadonlyRepo>| stopped.lock().unwrap().recv().is_err();
                snapshot.with_repo(wait).await
            })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let limits = Limits::default();
    let free = snapshot.project().caches().jj_jobs.available_permits();
    assert_eq!(free, limits.jj_jobs - limits.jj_project_jobs);
    drop(stop);
    for job in jobs {
        job.await.unwrap().unwrap();
    }
}
