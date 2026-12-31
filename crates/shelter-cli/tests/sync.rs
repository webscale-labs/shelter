//! End-to-end tests of what `shl fetch`, `shl push` and `shl pr` do when
//! other commands run at the same time, connections are slow or break, or the
//! server has changed: no local work may move or get lost.

mod common;

use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Output;
use std::time::Duration;
use std::time::Instant;

use common::Pace;
use common::Shl;
use common::git;
use common::git_ok;
use common::shelter::*;
use shelter_testing::assert_contains;
use tempfile::TempDir;

const COMMIT: &str = "commit_id";
const TEXT: &str = "description.first_line()";

struct Fixture {
    server: MockServer,
    tmp: TempDir,
    shl: Shl,
    /// Alice's repository, with `main` published, and `@` a new change on it.
    alice: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let (server, tmp, shl, alice) = published();
        Self {
            server,
            tmp,
            shl,
            alice,
        }
    }

    /// [`Self::shl`] as Bob.
    fn bob(&self) -> Shl {
        self.shl
            .with_env("JJ_USER", "Bob")
            .with_env("JJ_EMAIL", "bob@example.com")
    }

    /// A clone named `name`.
    fn clone(&self, shl: &Shl, name: &str, args: &[&str]) -> PathBuf {
        let url = self.server.project_url();
        shl.ok(self.tmp.path(), &[&["clone", &url, name], args].concat());
        self.tmp.path().join(name)
    }

    /// A clone by Git of the last commit of Alice's `main`, with the Shelter remote `shelter`.
    fn shallow_clone(&self, name: &str) -> PathBuf {
        let source = format!("file://{}", self.alice.display());
        let args = ["clone", "-q", "--depth", "1", "-b", "main", &source, name];
        git_ok(self.tmp.path(), &args);
        let repo = self.tmp.path().join(name);
        self.shl.ok(&repo, &["init"]);
        let url = self.server.project_url();
        self.shl.ok(&repo, &["remote", "add", "shelter", &url]);
        repo
    }

    /// Adds `file` as a new change on `on` in Alice's repository, and gives its commit ID.
    fn change(&self, on: &str, file: &str) -> String {
        self.shl.ok(&self.alice, &["new", on, "-m", file]);
        std::fs::write(self.alice.join(file), format!("{file}\n")).unwrap();
        self.shl.show(&self.alice, "@", COMMIT)
    }
}

fn spawn(shl: &Shl, cwd: &Path, args: &[&str]) -> Child {
    shl.command(cwd, args).spawn().unwrap()
}

fn finish(child: Child) -> String {
    let Output { status, stderr, .. } = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&stderr).into_owned();
    assert!(status.success(), "{stderr}");
    stderr
}

/// Bytes that don't compress.
fn noise(len: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let words = std::iter::repeat_with(move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state.to_le_bytes()
    });
    words.flatten().take(len).collect()
}

/// The server decides on the answer of a fetch, then a push finishes, and then the fetch does.
#[test]
fn a_fetch_overtaken_by_a_push_moves_nothing_back() {
    for colocate in [true, false] {
        let f = Fixture::new();
        let shl = f
            .shl
            .with_config("colocate.toml", &format!("[git]\ncolocate = {colocate}\n"));
        let repo = f.clone(&shl, "repo", &[]);
        shl.ok(&repo, &["new", "main", "-m", "two"]);
        std::fs::write(repo.join("two.txt"), "two\n").unwrap();
        shl.ok(&repo, &["bookmark", "set", "main", "-r", "@"]);
        shl.ok(&repo, &["pr", "--new"]);

        let held = f.server.hold_next_fetch();
        let fetch = spawn(&shl, &repo, &["fetch"]);
        held.wait();
        shl.ok(&repo, &["push", "-b", "main"]);
        let pushed = f.server.bookmark("main").unwrap();
        // `pr-1` moves too, and its new head is not to be forgotten.
        shl.ok(
            &repo,
            &[
                "describe",
                "-r",
                "main",
                "--ignore-immutable",
                "-m",
                "two again",
            ],
        );
        shl.ok(&repo, &["pr", "1", "-r", "main"]);
        let proposed = f.server.proposal("pr-1").unwrap();
        shl.ok(&repo, &["push", "-b", "main"]);
        let amended = f.server.bookmark("main").unwrap();
        assert_ne!(pushed, amended);
        held.release();
        finish(fetch);

        let (_, status) = shl.ok(&repo, &["st"]);
        assert!(!status.contains("Abandoned"), "{status}");
        for rev in ["main", "main@origin", "pr-1@origin"] {
            assert_eq!(shl.show(&repo, rev, COMMIT), amended, "{rev}");
        }
        assert_eq!(proposed, amended);
        assert!(repo.join("two.txt").exists());
        let git_dir = if colocate {
            ".git"
        } else {
            ".jj/repo/store/git"
        };
        let on_git = git_ok(
            &repo.join(git_dir),
            &["rev-parse", "refs/remotes/origin/main"],
        );
        assert_eq!(on_git.trim(), amended);

        // The repository is in order: the next commands work at once.
        shl.ok(&repo, &["new", "main", "-m", "three"]);
        shl.ok(&repo, &["bookmark", "set", "main", "-r", "@"]);
        shl.ok(&repo, &["push", "-b", "main"]);
        shl.ok(&repo, &["remote", "remove", "origin"]);
    }
}

/// Two fetches of a rewritten bookmark rebase local work once, and keep edits made meanwhile.
#[test]
fn overlapping_fetches_rebase_local_work_once() {
    let f = Fixture::new();
    let bob = f.bob();
    let repo = f.clone(&bob, "bob", &[]);
    f.change("main", "feature");
    f.shl.ok(&f.alice, &["push", "--named", "feature=@"]);
    bob.ok(&repo, &["fetch"]);
    bob.ok(&repo, &["new", "feature@origin", "-m", "local"]);
    std::fs::write(repo.join("local.txt"), "1\n").unwrap();
    bob.ok(&repo, &["st"]);
    std::fs::write(f.alice.join("feature"), "changed by Alice\n").unwrap();
    f.shl.ok(&f.alice, &["push", "-b", "feature"]);
    let feature = f.server.bookmark("feature").unwrap();

    let held = f.server.hold_next_fetch();
    let first = spawn(&bob, &repo, &["fetch"]);
    held.wait();
    bob.ok(&repo, &["fetch"]);
    // Bob goes on while the first one still loads.
    std::fs::write(repo.join("local.txt"), "2\n").unwrap();
    held.release();
    finish(first);

    let local = "description(exact:\"local\\n\")";
    assert_eq!(
        bob.show(&repo, local, "if(divergent, 'divergent', 'one')"),
        "one"
    );
    assert_eq!(bob.show(&repo, "@", TEXT), "local");
    assert_eq!(bob.show(&repo, "@-", COMMIT), feature);
    let read = |name: &str| std::fs::read_to_string(repo.join(name)).unwrap();
    assert_eq!(
        (read("local.txt"), read("feature")),
        ("2\n".into(), "changed by Alice\n".into())
    );
}

/// A fetch that moves the working copy keeps what was edited while it loaded.
#[test]
fn edits_during_a_fetch_stay() {
    let f = Fixture::new();
    let bob = f.bob();
    let repo = f.clone(&bob, "bob", &[]);
    f.change("main", "feature");
    f.shl.ok(&f.alice, &["push", "--named", "feature=@"]);
    bob.ok(&repo, &["fetch"]);
    bob.ok(&repo, &["new", "feature@origin", "-m", "local"]);
    std::fs::write(f.alice.join("other"), "x\n").unwrap();
    std::fs::write(f.alice.join("feature"), "changed by Alice\n").unwrap();
    f.shl.ok(&f.alice, &["push", "-b", "feature"]);

    let held = f.server.hold_next_fetch();
    let fetch = spawn(&bob, &repo, &["fetch"]);
    held.wait();
    std::fs::write(repo.join("feature"), "feature\nBob's line\n").unwrap();
    held.release();
    finish(fetch);
    assert!(
        repo.join("other").exists(),
        "the fetch moved the working copy"
    );
    let feature = std::fs::read_to_string(repo.join("feature")).unwrap();
    assert_contains(&feature, "Bob's line");
}

/// The limit on the time without data from the server doesn't count for uploads that move.
#[test]
fn an_upload_may_take_longer_than_the_timeout() {
    let f = Fixture::new();
    let large = "[snapshot]\nmax-new-file-size = 0\n";
    let shl = (f.shl.with_env("SHELTER_TIMEOUT", "0.5")).with_config("large.toml", large);
    *f.server.http.pace.lock().unwrap() = Some(Pace {
        bytes: 1 << 20,
        pause: Duration::from_millis(100),
    });
    // Uploaded as a pack, and sent with the push itself.
    for (name, mib) in [("large", 12), ("inline", 7)] {
        shl.ok(&f.alice, &["new", "main", "-m", name]);
        std::fs::write(f.alice.join(name), noise(mib << 20)).unwrap();
        let start = Instant::now();
        shl.ok(&f.alice, &["push", "--named", &format!("{name}=@")]);
        assert!(
            start.elapsed() > Duration::from_millis(600),
            "the test is too fast"
        );
        assert!(f.server.bookmark(name).is_some());
    }
    assert_eq!(f.server.state.lock().unwrap().packs, 1);
}

/// An answer may take longer than an upload may stall, once the connection has all of the upload.
#[test]
fn the_answer_to_an_upload_may_take_longer_than_the_timeout() {
    let f = Fixture::new();
    let shl = f.shl.with_env("SHELTER_TIMEOUT", "0.5");
    // The system buffers all of it, so it is sent long before the server reads it.
    *f.server.http.pace.lock().unwrap() = Some(Pace {
        bytes: 150 << 10,
        pause: Duration::from_secs(2),
    });
    shl.ok(&f.alice, &["new", "main", "-m", "late"]);
    std::fs::write(f.alice.join("file"), noise(200 << 10)).unwrap();
    let start = Instant::now();
    shl.ok(&f.alice, &["push", "--named", "late=@"]);
    assert!(start.elapsed() > Duration::from_secs(2), "too fast");
    assert!(f.server.bookmark("late").is_some());
}

/// But one that the server stops reading fails.
#[test]
fn a_stalled_upload_fails() {
    let f = Fixture::new();
    let shl = f
        .shl
        .with_env("SHELTER_TIMEOUT", "0.5")
        .with_config("large.toml", "[snapshot]\nmax-new-file-size = 0\n");
    *f.server.http.pace.lock().unwrap() = Some(Pace {
        bytes: 1 << 20,
        pause: Duration::from_secs(600),
    });
    // More than the system buffers for a connection.
    std::fs::write(f.alice.join("large"), noise(60 << 20)).unwrap();
    f.shl.ok(
        &f.alice,
        &["describe", "-m", "large", "--ignore-working-copy"],
    );
    let push = spawn(&shl, &f.alice, &["push", "--named", "large=@"]);
    let output = push.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && stderr.contains("stalled"),
        "{stderr}"
    );
}

/// Other requests of the same user may take all of their places.
#[test]
fn clones_fetches_and_pushes_wait_for_a_busy_server() {
    let f = Fixture::new();
    f.server.state.lock().unwrap().busy = 1;
    let bob = f.bob();
    let repo = f.clone(&bob, "bob", &[]);
    f.server.state.lock().unwrap().busy = 1;
    bob.ok(&repo, &["fetch"]);
    f.change("main", "a file");
    f.server.state.lock().unwrap().busy = 1;
    f.shl.ok(&f.alice, &["push", "--named", "late=@"]);
    assert!(f.server.bookmark("late").is_some());
    assert_eq!(f.server.state.lock().unwrap().busy, 0);
}

/// A clone survives an outage, and goes on from what it has.
#[test]
fn a_clone_waits_out_an_outage() {
    let f = Fixture::new();
    for n in 0..5 {
        f.change("main", &format!("file {n}"));
        f.shl.ok(&f.alice, &["push", "--named", &format!("b{n}=@")]);
    }
    {
        let mut state = f.server.state.lock().unwrap();
        state.cut_next_fetch = Some(0.9);
        state.haves.clear();
    }
    let url = f.server.project_url();
    let clone = spawn(&f.shl, f.tmp.path(), &["clone", &url, "bob"]);
    while f.server.state.lock().unwrap().haves.is_empty() {
        std::thread::sleep(Duration::from_millis(5));
    }
    f.server.state.lock().unwrap().down_until = Some(Instant::now() + Duration::from_secs(2));
    let stderr = finish(clone);
    assert_contains(&stderr, "resuming in 2 s (2/6)");
    let haves = f.server.state.lock().unwrap().haves.clone();
    assert_eq!(haves[0].len(), 0);
    assert!(!haves.last().unwrap().is_empty(), "it started all over");
    git_ok(&f.tmp.path().join("bob"), &["fsck", "--strict"]);
}

/// After a fetch has failed for good, the next one doesn't load everything again.
#[test]
fn the_next_fetch_goes_on_from_a_failed_one() {
    let f = Fixture::new();
    let repo = f.clone(&f.shl, "bob", &[]);
    let id = f.change("main", "feature");
    f.shl.ok(&f.alice, &["push", "--named", "feature=@"]);
    {
        let mut state = f.server.state.lock().unwrap();
        state.cut_next_fetch = Some(0.999);
        state.haves.clear();
    }
    let fetch = spawn(&f.shl, &repo, &["fetch"]);
    while f.server.state.lock().unwrap().haves.is_empty() {
        std::thread::sleep(Duration::from_millis(5));
    }
    f.server.state.lock().unwrap().broken = true;
    let output = fetch.wait_with_output().unwrap();
    assert!(!output.status.success());
    f.shl.fails(&repo, &["log", "-r", "feature@origin"]);

    f.server.state.lock().unwrap().broken = false;
    f.shl.ok(&repo, &["fetch"]);
    let haves = f.server.state.lock().unwrap().haves.clone();
    let sent = haves.last().unwrap().iter().map(hex::encode);
    assert!(sent.collect::<Vec<_>>().contains(&id), "{haves:?}");
    assert_eq!(f.shl.show(&repo, "feature@origin", COMMIT), id);
}

/// A bookmark that forks below the cut of a shallow clone.
#[test]
fn a_shallow_clone_gets_the_history_it_lacks() {
    let f = Fixture::new();
    f.server.state.lock().unwrap().honors_haves = true;
    let below = f.shl.show(&f.alice, "main", COMMIT);
    f.change("main", "second");
    f.shl.ok(&f.alice, &["bookmark", "set", "main", "-r", "@"]);
    f.shl.ok(&f.alice, &["push", "-b", "main"]);
    let repo = f.shallow_clone("shallow");
    f.change(&below, "fork");
    f.shl.ok(&f.alice, &["push", "--named", "fork=@"]);

    let (_, stderr) = f.shl.ok(&repo, &["fetch"]);
    assert_contains(&stderr, "is shallow");
    assert_eq!(f.shl.show(&repo, "fork@shelter", TEXT), "fork");
    assert_eq!(f.shl.show(&repo, "fork@shelter-", COMMIT), below);
    git_ok(&repo, &["gc", "-q"]);
    // From then on it is a fetch like any other.
    f.change("main", "third");
    f.shl.ok(&f.alice, &["bookmark", "set", "main", "-r", "@"]);
    f.shl.ok(&f.alice, &["push", "-b", "main"]);
    let (_, stderr) = f.shl.ok(&repo, &["fetch"]);
    assert!(!stderr.contains("is shallow"), "{stderr}");
    assert_eq!(f.shl.show(&repo, "main@shelter", TEXT), "third");
}

/// Refs and wanted commits below the cut of a shallow clone, for which the server sends nothing.
#[test]
fn a_shallow_clone_gets_older_commits() {
    let f = Fixture::new();
    f.server.state.lock().unwrap().honors_haves = true;
    let below = f.shl.show(&f.alice, "main", COMMIT);
    f.change("main", "second");
    f.shl.ok(&f.alice, &["bookmark", "set", "main", "-r", "@"]);
    f.shl.ok(&f.alice, &["push", "-b", "main"]);
    let check = |name: &str, args: &[&str]| {
        let repo = f.shallow_clone(name);
        let (_, stderr) = f.shl.ok(&repo, args);
        assert!(stderr.contains("is shallow"), "{name}: {stderr}");
        assert_eq!(f.shl.show(&repo, &below, COMMIT), below);
        git_ok(&repo, &["gc", "-q"]);
        let (_, stderr) = f.shl.ok(&repo, args);
        assert!(!stderr.contains("is shallow"), "{name}: {stderr}");
    };
    check("commit", &["fetch", "--commit", &below]);
    let id = hex::decode(&below).unwrap();
    let mut state = f.server.state.lock().unwrap();
    state.tags.insert("v1.0".to_owned(), id.clone());
    drop(state);
    check("tag", &["fetch"]);
    let mut state = f.server.state.lock().unwrap();
    state.tags.clear();
    state.bookmarks.insert("old".to_owned(), id);
    drop(state);
    check("bookmark", &["fetch"]);
}

/// A tag that moves to a new version of its commit together with a bookmark doesn't keep local work
/// from following.
#[test]
fn local_work_follows_a_rewrite_that_a_tag_follows_too() {
    let f = Fixture::new();
    let tag_main = || {
        let mut state = f.server.state.lock().unwrap();
        let main = state.bookmarks["main"].clone();
        state.tags.insert("v1".to_owned(), main);
    };
    f.change("main", "second");
    f.shl.ok(&f.alice, &["bookmark", "set", "main", "-r", "@"]);
    f.shl.ok(&f.alice, &["push", "-b", "main"]);
    tag_main();
    let bob = f.clone(&f.bob(), "bob", &[]);
    f.bob().ok(&bob, &["new", "main", "-m", "work"]);
    let args = ["describe", "--ignore-immutable", "main", "-m", "reworded"];
    f.shl.ok(&f.alice, &args);
    f.shl.ok(&f.alice, &["push", "-b", "main"]);
    tag_main();
    f.bob().ok(&bob, &["fetch"]);
    assert_eq!(f.shl.show(&bob, "@-", TEXT), "reworded");
}

/// An author keeps the commits of a proposal that is untracked or closed, also the working copy.
#[test]
fn an_author_keeps_what_was_proposed() {
    let f = Fixture::new();
    let propose = |n: u64| {
        let id = f.change("main", &format!("feature {n}"));
        f.shl.ok(&f.alice, &["pr"]);
        assert_eq!(tracked(&f.alice)[&n], id);
        id
    };
    let stays = |n: u64, id: &str| {
        assert!(!tracked(&f.alice).contains_key(&n));
        assert_eq!(f.shl.show(&f.alice, "@", COMMIT), id);
        assert!(f.alice.join(format!("feature {n}")).exists());
    };
    let id = propose(1);
    let (_, stderr) = f.shl.ok(&f.alice, &["pr", "untrack", "1"]);
    assert_contains(&stderr, "Your commits in it stay here.");
    stays(1, &id);

    let id = propose(2);
    f.server.end_proposal(2, "closed");
    let (_, stderr) = f.shl.ok(&f.alice, &["fetch"]);
    assert_contains(&stderr, "it was closed. Its commits stay here.");
    stays(2, &id);

    // Also when they are not checked out.
    let id = propose(3);
    f.shl.ok(&f.alice, &["new", "main"]);
    f.shl.ok(&f.alice, &["pr", "untrack", "3"]);
    let visible = format!("{id} & ::visible_heads()");
    assert_eq!(f.shl.show(&f.alice, &visible, COMMIT), id);
}

/// Another project took the path. Nothing goes there, and nothing comes from it.
#[test]
fn a_replaced_project_is_left_alone() {
    let f = Fixture::new();
    let id = f.change("main", "secret");
    let (log, _) = f.shl.ok(&f.alice, &["log", "-r", "all()", "-T", COMMIT]);
    let known = {
        let mut state = f.server.state.lock().unwrap();
        state.replaced = true;
        state.bookmarks.clear();
        state.op_seq = 1;
        state.writes.clear();
        state.order.len()
    };
    let commands: [&[&str]; 8] = [
        &["pr", "list"],
        &["pr", "view", "1"],
        &["pr", "checkout", "1"],
        &["fetch"],
        &["push", "--named", "x=@"],
        &["pr"],
        &["pr", "fetch", "1"],
        &[
            "fetch",
            "--commit",
            "0123456789012345678901234567890123456789",
        ],
    ];
    for args in commands {
        let stderr = f.shl.fails(&f.alice, args);
        assert!(
            stderr.contains("is now a different project"),
            "{args:?}: {stderr}"
        );
    }
    let state = f.server.state.lock().unwrap();
    assert!(state.writes.is_empty(), "{:?}", state.writes);
    assert_eq!(state.order.len(), known);
    drop(state);
    assert_eq!(
        f.shl.ok(&f.alice, &["log", "-r", "all()", "-T", COMMIT]).0,
        log
    );
    assert_eq!(f.shl.show(&f.alice, "@", COMMIT), id);

    // Whoever wants the new project says so.
    let url = f.server.project_url();
    f.shl.ok(&f.alice, &["remote", "set-url", "origin", &url]);
    f.shl.ok(&f.alice, &["fetch"]);
}

/// An admin changed the default bookmark on the web.
#[test]
fn a_new_default_bookmark_is_noticed() {
    let f = Fixture::new();
    f.change("main", "develop");
    f.shl.ok(&f.alice, &["push", "--named", "develop=@"]);
    f.server.state.lock().unwrap().default_bookmark = Some("develop".into());
    f.change("develop", "feature");
    let (_, stderr) = f.shl.ok(&f.alice, &["pr", "--dry-run"]);
    assert_contains(&stderr, "The default bookmark of origin is now develop.");
    assert_contains(&stderr, "(1 changes into develop)");
    f.shl.ok(&f.alice, &["pr"]);
    assert_eq!(f.server.rest_proposal(1).to_bookmark, "develop");
    // `trunk()` follows.
    assert_eq!(f.shl.show(&f.alice, "trunk()", TEXT), "develop");
    let remotes = f.alice.join(".jj/repo/shelter/remotes.toml");
    let remotes = std::fs::read_to_string(remotes).unwrap();
    assert_contains(&remotes, "default-bookmark = \"develop\"");
    // The bookmark is named even if the server changes its default at the last moment.
    f.shl
        .ok(&f.alice, &["bookmark", "create", "side", "-r", "@"]);
    f.shl.ok(&f.alice, &["pr", "-b", "side", "--to", "main"]);
    assert_eq!(f.server.rest_proposal(2).to_bookmark, "main");
}

/// The head of a proposal was squashed into the change below it.
#[test]
fn squashing_the_head_updates_the_proposal() {
    let f = Fixture::new();
    f.change("main", "a");
    f.change("@", "b");
    f.shl.ok(&f.alice, &["pr"]);
    f.shl.ok(&f.alice, &["squash", "--use-destination-message"]);
    let (_, stderr) = f.shl.ok(&f.alice, &["pr", "-r", "@-"]);
    assert_contains(&stderr, "Updated proposal #1");
    let head = f.shl.show(&f.alice, "@-", COMMIT);
    assert_eq!(f.server.proposal("pr-1").unwrap(), head);

    // A stack beside the head shares a change with the proposal, but isn't it.
    f.change("@-", "c");
    f.shl.ok(&f.alice, &["pr"]);
    f.change("@-", "d");
    let stderr = f.shl.fails(&f.alice, &["pr"]);
    assert_contains(&stderr, "has changes of proposal #1, but not its last one");
    let (_, stderr) = f.shl.ok(&f.alice, &["pr", "--new"]);
    assert_contains(&stderr, "Created proposal #2");
}

/// The head of the upper one of two stacked proposals was squashed.
#[test]
fn squashing_the_head_of_a_stacked_proposal() {
    let f = Fixture::new();
    f.change("main", "a");
    let lower = f.change("@", "b");
    f.shl.ok(&f.alice, &["pr"]);
    f.change("@", "c");
    f.change("@", "d");
    f.shl.ok(&f.alice, &["pr", "--new"]);
    f.shl.ok(&f.alice, &["squash", "--use-destination-message"]);
    let (_, stderr) = f.shl.ok(&f.alice, &["pr", "-r", "@-"]);
    assert_contains(&stderr, "Updated proposal #2");
    let head = f.shl.show(&f.alice, "@-", COMMIT);
    assert_eq!(f.server.proposal("pr-2").unwrap(), head);
    assert_eq!(f.server.proposal("pr-1").unwrap(), lower);
}

/// What is edited during a push goes on top of the published commit, not into it.
#[test]
fn edits_during_a_push_stay_out_of_it() {
    let f = Fixture::new();
    let pushed = f.change("main", "feature");
    f.shl.ok(&f.alice, &["bookmark", "set", "main", "-r", "@"]);
    let held = f.server.hold_next("/push");
    let push = spawn(&f.shl, &f.alice, &["push", "-b", "main"]);
    held.wait();
    std::fs::write(f.alice.join("feature"), "edited\n").unwrap();
    held.release();
    finish(push);
    for rev in ["main", "main@origin", "@-"] {
        assert_eq!(f.shl.show(&f.alice, rev, COMMIT), pushed, "{rev}");
    }
    let edited = std::fs::read_to_string(f.alice.join("feature")).unwrap();
    assert_eq!(edited, "edited\n");
    assert_eq!(f.shl.show(&f.alice, "@", "empty"), "false");
}

/// Without a writable config folder, `trunk()` can't be set. The clone stays.
#[test]
fn a_clone_needs_no_config_folder() {
    let f = Fixture::new();
    let file = f.tmp.path().join("file");
    std::fs::write(&file, "").unwrap();
    let shl = f.shl.with_env("XDG_CONFIG_HOME", file.join("config"));
    let url = f.server.project_url();
    let (_, stderr) = shl.ok(f.tmp.path(), &["clone", &url, "repo"]);
    assert_contains(&stderr, "Couldn't set the revset alias");
    assert!(f.tmp.path().join("repo/base.txt").exists());
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum At {
    /// `@` is the change `b` of the stack `a`, `b`, `c`.
    On,
    /// `@` is a change of its own on `c`.
    Above,
    /// `@` is a change of its own on `main`.
    Off,
}

/// Alice proposed `a`, `b`, `c` and tracks the proposal in a second repository.
struct Tracked {
    f: Fixture,
    shl: Shl,
    repo: PathBuf,
    /// The commits and changes of `a`, `b`, `c`.
    stack: Vec<(String, String)>,
    /// `@` before the proposal changed.
    at: String,
}

impl Tracked {
    fn new(at: At, shl: impl Fn(&Fixture) -> Shl) -> Self {
        let f = Fixture::new();
        let shl = shl(&f);
        let mut stack = vec![];
        for name in ["a", "b", "c"] {
            let on = if name == "a" { "main" } else { "@" };
            let id = f.change(on, name);
            stack.push((id, f.shl.show(&f.alice, "@", "change_id")));
        }
        f.shl.ok(&f.alice, &["pr"]);
        let repo = f.clone(&shl, "second", &[]);
        shl.ok(&repo, &["pr", "fetch", "1"]);
        match at {
            At::On => {
                shl.ok(&repo, &["edit", &stack[1].0]);
            }
            At::Above | At::Off => {
                let on = if at == At::Above {
                    "pr-1@origin"
                } else {
                    "main"
                };
                shl.ok(&repo, &["new", on, "-m", "local"]);
                std::fs::write(repo.join("local"), "local\n").unwrap();
            }
        }
        let at = shl.show(&repo, "@", COMMIT);
        Self {
            f,
            shl,
            repo,
            stack,
            at,
        }
    }

    /// Alice pushes `main`, a merge of the changes `landed` of the proposal, which ends.
    fn merge(&self, landed: &[usize]) -> String {
        self.f.shl.ok(&self.f.alice, &["push", "-b", "main"]);
        let head = self.f.server.bookmark("main").unwrap();
        self.f.server.end_proposal(1, "merged");
        let changes = landed.iter().map(|&n| self.stack[n].1.clone()).collect();
        let mut state = self.f.server.state.lock().unwrap();
        state.landed.insert(1, vec![(changes, head.clone())]);
        head
    }

    /// Alice squashes the changes into one commit on `main`, with `files`.
    fn squash(&self, files: &[&str]) {
        self.f.change("main", files[0]);
        for name in &files[1..] {
            std::fs::write(self.f.alice.join(name), format!("{name}\n")).unwrap();
        }
        let args = ["bookmark", "set", "main", "-r", "@"];
        self.f.shl.ok(&self.f.alice, &args);
    }

    fn show(&self, revset: &str, template: &str) -> String {
        self.shl.show(&self.repo, revset, template)
    }

    /// Which of the old commits are still visible.
    fn visible(&self) -> Vec<usize> {
        let is_visible = |id: &str| {
            !self
                .show(&format!("{id} & ::visible_heads()"), "1")
                .is_empty()
        };
        (0..3).filter(|&n| is_visible(&self.stack[n].0)).collect()
    }

    /// `@` is on `parent`, without conflicts, and none of the old commits is left.
    fn moved_to(&self, at: At, parent: &str) {
        assert_eq!(self.show("@-", COMMIT), parent, "{at:?}");
        assert_eq!(self.show("@", "conflict"), "false", "{at:?}");
        assert_eq!(self.repo.join("local").exists(), at != At::On, "{at:?}");
        assert!(self.visible().is_empty(), "{at:?}: {:?}", self.visible());
    }
}

const PLACES: [At; 3] = [At::On, At::Above, At::Off];

/// The author squashed `b` into `a` elsewhere.
#[test]
fn local_work_follows_an_updated_proposal() {
    for at in PLACES {
        let t = Tracked::new(at, |f| f.shl.clone());
        let alice = &t.f.alice;
        let b = &t.stack[1].0;
        let args = ["squash", "-r", b, "--use-destination-message"];
        t.f.shl.ok(alice, &args);
        t.f.shl.ok(alice, &["pr"]);
        t.shl.ok(&t.repo, &["fetch"]);
        let head = t.f.server.proposal("pr-1").unwrap();
        let below = t.f.shl.show(alice, &format!("{head}-"), COMMIT);
        let main = t.f.server.bookmark("main").unwrap();
        t.moved_to(
            at,
            match at {
                At::On => &below,
                At::Above => &head,
                At::Off => &main,
            },
        );
        if at == At::Above {
            t.shl.ok(&t.repo, &["pr"]);
            let stack = t.show("main..pr-1@origin", "description.first_line() ++ ' '");
            assert_eq!(stack, "local c a ");
        }
    }
}

/// The author dropped `b` and `c` elsewhere, and `a` is the same commit as before.
#[test]
fn a_dropped_change_does_not_come_back() {
    for at in PLACES {
        let t = Tracked::new(at, |f| f.shl.clone());
        let alice = &t.f.alice;
        let [a, b, c] = [0, 1, 2].map(|n| t.stack[n].0.as_str());
        t.f.shl.ok(alice, &["abandon", b, c]);
        t.f.shl.ok(alice, &["pr", "1", "-r", a]);
        t.shl.ok(&t.repo, &["fetch"]);
        assert_eq!(t.visible(), [0], "{at:?}");
        let main = t.f.server.bookmark("main").unwrap();
        let parent = if at == At::Off { &main } else { a };
        assert_eq!(t.show("@-", COMMIT), parent, "{at:?}");
        if at == At::Above {
            t.shl.ok(&t.repo, &["pr"]);
            let stack = t.show("main..pr-1@origin", "description.first_line() ++ ' '");
            assert_eq!(stack, "local a ");
        }
    }
}

/// The first of two groups landed as one squashed commit, and the rest was rebased onto it.
#[test]
fn local_work_follows_a_proposal_that_landed_in_part() {
    for at in PLACES {
        let t = Tracked::new(at, |f| f.shl.clone());
        let alice = &t.f.alice;
        let old_main = t.f.server.bookmark("main").unwrap();
        t.squash(&["a", "b"]);
        t.f.shl.ok(alice, &["push", "-b", "main"]);
        let main = t.f.server.bookmark("main").unwrap();
        t.f.shl
            .ok(alice, &["rebase", "-r", &t.stack[2].0, "-d", "main"]);
        t.f.shl.ok(alice, &["pr", "1", "-r", &t.stack[2].1]);
        let changes = vec![t.stack[0].1.clone(), t.stack[1].1.clone()];
        let landed = vec![(changes, main.clone())];
        t.f.server.state.lock().unwrap().landed.insert(1, landed);
        t.shl.ok(&t.repo, &["fetch"]);
        let head = t.f.server.proposal("pr-1").unwrap();
        t.moved_to(
            at,
            match at {
                At::On => &main,
                At::Above => &head,
                At::Off => &old_main,
            },
        );
    }
}

#[test]
fn local_work_follows_a_rebase_merge() {
    // The bookmark may arrive before the end of the proposal.
    for (at, early) in itertools::iproduct!(PLACES, [false, true]) {
        let t = Tracked::new(at, |f| f.shl.clone());
        let alice = &t.f.alice;
        let old_main = t.f.server.bookmark("main").unwrap();
        // Another change is below the merged ones.
        t.f.change("main", "other");
        let a = &t.stack[0].0;
        t.f.shl.ok(alice, &["rebase", "-s", a, "-d", "@"]);
        let tip = &t.stack[2].1;
        t.f.shl.ok(alice, &["bookmark", "set", "main", "-r", tip]);
        let head = t.merge(&[0, 1, 2]);
        if early {
            t.shl.ok(&t.repo, &["fetch", "-b", "main"]);
        }
        t.shl.ok(&t.repo, &["fetch"]);
        let below = t.f.shl.show(alice, "main-", COMMIT);
        t.moved_to(
            at,
            match at {
                At::On => &below,
                At::Above => &head,
                At::Off => &old_main,
            },
        );
    }
}

#[test]
fn local_work_follows_a_squash_merge() {
    for at in PLACES {
        let t = Tracked::new(at, |f| f.shl.clone());
        let old_main = t.f.server.bookmark("main").unwrap();
        t.squash(&["a", "b", "c"]);
        let head = t.merge(&[0, 1, 2]);
        t.shl.ok(&t.repo, &["fetch"]);
        t.moved_to(at, if at == At::Off { &old_main } else { &head });
        if at == At::Above {
            // The next proposal has the new change only, and its title.
            let (_, stderr) = t.shl.ok(&t.repo, &["pr"]);
            assert_contains(&stderr, "Created proposal #2: local.");
        }
    }
}

/// A tag on a commit of the proposal goes away in the same fetch as the merge arrives.
#[test]
fn local_work_follows_a_squash_merge_of_a_tagged_commit() {
    let t = Tracked::new(At::Above, |f| f.shl.clone());
    let tagged = hex::decode(&t.stack[2].0).unwrap();
    let mut state = t.f.server.state.lock().unwrap();
    state.tags.insert("v1".to_owned(), tagged);
    drop(state);
    t.shl.ok(&t.repo, &["fetch"]);
    t.squash(&["a", "b", "c"]);
    let head = t.merge(&[0, 1, 2]);
    t.f.server.state.lock().unwrap().tags.clear();
    t.shl.ok(&t.repo, &["fetch"]);
    t.moved_to(At::Above, &head);
}

/// Only a tag moves to the new version of a commit that a bookmark, which moved too, still has.
#[test]
fn work_that_stays_when_a_tag_is_rewritten_is_reported() {
    let f = Fixture::new();
    let tag = |id: String| {
        let id = hex::decode(id).unwrap();
        let mut state = f.server.state.lock().unwrap();
        state.tags.insert("v1".to_owned(), id);
    };
    let old = f.change("main", "second");
    f.shl.ok(&f.alice, &["bookmark", "set", "main", "-r", "@"]);
    f.shl.ok(&f.alice, &["push", "-b", "main"]);
    tag(old.clone());
    let bob = f.clone(&f.shl, "bob", &[]);
    f.shl.ok(&bob, &["new", "main", "-m", "work"]);
    let other = f.clone(&f.shl, "other", &[]);

    f.change("main", "third");
    f.shl.ok(&f.alice, &["bookmark", "set", "main", "-r", "@"]);
    f.shl.ok(&f.alice, &["push", "-b", "main"]);
    let args = ["describe", "--ignore-immutable", "main", "-m", "reworded"];
    f.shl.ok(&other, &args);
    f.shl.ok(&other, &["push", "--named", "new=main"]);
    let mut state = f.server.state.lock().unwrap();
    let new = state.bookmarks.remove("new").unwrap();
    drop(state);
    tag(hex::encode(new));

    let (_, stderr) = f.shl.ok(&bob, &["fetch"]);
    assert_eq!(f.shl.show(&bob, "@-", COMMIT), old);
    assert_contains(&stderr, "stays on the old version");
}

/// `main` is promoted to the diverged bookmark `release` with a proposal. Local `main` stays on its
/// branch, also when it is ahead of the server's.
#[test]
fn a_merge_into_another_bookmark_leaves_main_alone() {
    for (squash, published) in itertools::iproduct!([false, true], [false, true]) {
        let case = format!("squash: {squash}, published: {published}");
        let f = Fixture::new();
        f.change("main", "other");
        f.shl.ok(&f.alice, &["push", "--named", "release=@"]);
        let repo = f.clone(&f.shl, "second", &[]);
        let fix = f.change("main", "fix");
        let change = f.shl.show(&f.alice, "@", "change_id");
        if published {
            f.shl.ok(&f.alice, &["bookmark", "set", "main", "-r", "@"]);
            f.shl.ok(&f.alice, &["push", "-b", "main"]);
        }
        f.shl.ok(&f.alice, &["pr", "--to", "release"]);
        f.shl.ok(&repo, &["fetch"]);
        f.shl.ok(&repo, &["pr", "fetch", "1"]);
        f.shl.ok(&repo, &["bookmark", "set", "main", "-r", &fix]);
        f.shl.ok(&repo, &["new", "main", "-m", "local"]);
        std::fs::write(repo.join("local"), "local\n").unwrap();

        if squash {
            f.change("release@origin", "fix");
        } else {
            let args = ["rebase", "--ignore-immutable", "-r", &fix, "-d", "release"];
            f.shl.ok(&f.alice, &args);
        }
        let landed = if squash { "@" } else { &change };
        f.shl
            .ok(&f.alice, &["bookmark", "set", "release", "-r", landed]);
        f.shl.ok(&f.alice, &["push", "-b", "release"]);
        let head = f.server.bookmark("release").unwrap();
        f.server.end_proposal(1, "merged");
        let mut state = f.server.state.lock().unwrap();
        state.landed.insert(1, vec![(vec![change], head)]);
        drop(state);

        let (_, stderr) = f.shl.ok(&repo, &["fetch"]);
        assert!(stderr.contains("it was merged"), "{case}: {stderr}");
        assert_eq!(f.shl.show(&repo, "main", COMMIT), fix, "{case}");
        assert_eq!(f.shl.show(&repo, "@-", COMMIT), fix, "{case}");
        moves_main_forward(&f.shl, &repo);
    }
}

/// The same for a proposal from the bookmark `feat`, which the merge deletes. But local work follows
/// `main` when that is rewritten, also if a stale bookmark still has the old commit.
#[test]
fn bookmarks_only_follow_their_own_rewrites() {
    let f = Fixture::new();
    f.change("main", "other");
    f.shl.ok(&f.alice, &["push", "--named", "release=@"]);
    let fix = f.change("main", "fix");
    f.shl.ok(&f.alice, &["bookmark", "set", "main", "-r", "@"]);
    f.shl.ok(&f.alice, &["push", "-b", "main"]);
    f.shl
        .ok(&f.alice, &["bookmark", "create", "feat", "-r", "main"]);
    f.shl.ok(&f.alice, &["push", "-b", "feat"]);
    let repo = f.clone(&f.shl, "second", &[]);
    f.shl.ok(&repo, &["describe", "-m", "local"]);
    std::fs::write(repo.join("local"), "local\n").unwrap();
    let args = ["rebase", "--ignore-immutable", "-r", &fix, "-d", "release"];
    f.shl.ok(&f.alice, &args);
    f.shl
        .ok(&f.alice, &["bookmark", "set", "release", "-r", "feat"]);
    f.shl.ok(&f.alice, &["push", "-b", "release"]);
    let mut state = f.server.state.lock().unwrap();
    let feat = state.bookmarks.remove("feat").unwrap();
    state.op_seq += 1;
    drop(state);
    f.shl.ok(&repo, &["fetch"]);
    assert_eq!(f.shl.show(&repo, "main", COMMIT), fix);
    assert_eq!(f.shl.show(&repo, "@-", COMMIT), fix);

    let mut state = f.server.state.lock().unwrap();
    state.bookmarks.insert("stale".to_owned(), feat);
    state.op_seq += 1;
    drop(state);
    f.shl.ok(&repo, &["fetch"]);
    let args = [
        "rebase",
        "--ignore-immutable",
        "-r",
        "main",
        "-d",
        "main@origin-",
    ];
    f.shl.ok(&f.alice, &args);
    let args = ["describe", "--ignore-immutable", "main", "-m", "reworded"];
    f.shl.ok(&f.alice, &args);
    f.shl.ok(&f.alice, &["push", "-b", "main"]);
    f.shl.ok(&repo, &["fetch"]);
    let main = f.server.bookmark("main").unwrap();
    assert_ne!(main, fix);
    assert_eq!(f.shl.show(&repo, "main", COMMIT), main);
    assert_eq!(f.shl.show(&repo, "@-", COMMIT), main);
    moves_main_forward(&f.shl, &repo);
}

/// `feat` was fast-forwarded into `main`, and its author amends it later.
#[test]
fn an_amended_bookmark_leaves_main_alone() {
    let f = Fixture::new();
    let fix = f.change("main", "fix");
    for name in ["main", "feat"] {
        f.shl.ok(&f.alice, &["bookmark", "set", name, "-r", &fix]);
        f.shl.ok(&f.alice, &["push", "-b", name]);
    }
    let repo = f.clone(&f.shl, "second", &[]);
    f.shl.ok(&repo, &["describe", "-m", "local"]);
    std::fs::write(repo.join("local"), "local\n").unwrap();
    let args = ["describe", "--ignore-immutable", "feat", "-m", "amended"];
    f.shl.ok(&f.alice, &args);
    f.shl.ok(&f.alice, &["push", "-b", "feat"]);
    assert_ne!(f.server.bookmark("feat").unwrap(), fix);
    let (_, stderr) = f.shl.ok(&repo, &["fetch"]);
    assert_contains(&stderr, "Your work stays");
    assert_eq!(f.shl.show(&repo, "main", COMMIT), fix);
    assert_eq!(f.shl.show(&repo, "@-", COMMIT), fix);
    moves_main_forward(&f.shl, &repo);
}

/// A fix is proposed to `main` and to `release`, and only the latter is merged.
#[test]
fn work_on_an_open_proposal_does_not_follow_another_one() {
    let f = Fixture::new();
    f.change("main", "other");
    f.shl.ok(&f.alice, &["push", "--named", "release=@"]);
    let fix = f.change("main", "fix");
    let change = f.shl.show(&f.alice, "@", "change_id");
    f.shl.ok(&f.alice, &["pr"]);
    f.shl.ok(&f.alice, &["pr", "--new", "--to", "release"]);
    let repo = f.clone(&f.shl, "second", &[]);
    f.shl.ok(&repo, &["pr", "fetch", "1"]);
    f.shl.ok(&repo, &["pr", "fetch", "2"]);
    f.shl.ok(&repo, &["new", "pr-1@origin", "-m", "local"]);
    f.shl.ok(&f.alice, &["rebase", "-r", &fix, "-d", "release"]);
    f.shl
        .ok(&f.alice, &["bookmark", "set", "release", "-r", &change]);
    f.shl.ok(&f.alice, &["push", "-b", "release"]);
    f.server.end_proposal(2, "merged");
    let head = f.server.bookmark("release").unwrap();
    let landed = vec![(vec![change], head)];
    f.server.state.lock().unwrap().landed.insert(2, landed);
    f.shl.ok(&repo, &["fetch"]);
    assert_eq!(f.shl.show(&repo, "@-", COMMIT), fix);
}

/// A push of `@` as `main` only adds to the server's `main`.
fn moves_main_forward(shl: &Shl, repo: &Path) {
    shl.ok(repo, &["bookmark", "set", "main", "-r", "@"]);
    let (_, stderr) = shl.ok(repo, &["push", "-b", "main", "--dry-run"]);
    assert_contains(&stderr, "main [move forward");
    assert!(!stderr.contains("sideways"), "{stderr}");
}

/// Local work is on the lower one of two stacked proposals. That one lands as a squashed commit, and
/// then the upper one does, or it is rebased.
#[test]
fn local_work_on_the_lower_of_two_proposals_follows() {
    for lands in [true, false] {
        let f = Fixture::new();
        let mut changes = vec![];
        for (on, name) in [("main", "a"), ("@", "b"), ("@", "c")] {
            f.change(on, name);
            changes.push(f.shl.show(&f.alice, "@", "change_id"));
            if name != "a" {
                f.shl.ok(&f.alice, &["pr", "--new"]);
            }
        }
        let repo = f.clone(&f.shl, "second", &[]);
        f.shl.ok(&repo, &["pr", "fetch", "1"]);
        f.shl.ok(&repo, &["pr", "fetch", "2"]);
        f.shl.ok(&repo, &["new", "pr-1@origin", "-m", "local"]);
        std::fs::write(repo.join("local"), "local\n").unwrap();

        let land = |number: u64, files: &[&str], changes: &[String]| {
            f.change("main", files[0]);
            for name in files {
                std::fs::write(f.alice.join(name), format!("{name}\n")).unwrap();
            }
            f.shl.ok(&f.alice, &["bookmark", "set", "main", "-r", "@"]);
            f.shl.ok(&f.alice, &["push", "-b", "main"]);
            f.server.end_proposal(number, "merged");
            let head = f.server.bookmark("main").unwrap();
            let landed = vec![(changes.to_vec(), head.clone())];
            f.server.state.lock().unwrap().landed.insert(number, landed);
            head
        };
        let lower = land(1, &["a", "b"], &changes[..2]);
        f.shl.ok(&repo, &["fetch"]);
        if lands {
            land(2, &["c"], &changes[2..]);
        } else {
            f.shl
                .ok(&f.alice, &["rebase", "-r", &changes[2], "-d", "main"]);
            f.shl.ok(&f.alice, &["pr", "2", "-r", &changes[2]]);
        }
        f.shl.ok(&repo, &["fetch"]);
        assert_eq!(f.shl.show(&repo, "@-", COMMIT), lower, "{lands}");
        assert_eq!(f.shl.show(&repo, "@", "conflict"), "false", "{lands}");
        f.shl.ok(&repo, &["rebase", "-d", "main@origin"]);
        moves_main_forward(&f.shl, &repo);
    }
}

/// A visitor of a public project can't read proposals over REST, only fetch them.
#[test]
fn a_visitor_fetches_a_proposal_that_moved() {
    let f = Fixture::new();
    f.server.state.lock().unwrap().public = true;
    let visitor = Shl::new(f.tmp.path(), None);
    let repo = f.clone(&visitor, "visitor", &[]);
    f.change("main", "a");
    f.shl.ok(&f.alice, &["pr"]);
    visitor.ok(&repo, &["pr", "fetch", "1"]);
    std::fs::write(f.alice.join("a"), "changed\n").unwrap();
    f.shl.ok(&f.alice, &["pr"]);
    for args in [&["fetch", "-b", "main"][..], &["fetch"]] {
        visitor.ok(&repo, args);
        let head = f.server.proposal("pr-1").unwrap();
        assert_eq!(visitor.show(&repo, "pr-1@origin", COMMIT), head);
    }
}

/// A closed proposal and an unknown one landed nowhere.
#[test]
fn a_proposal_that_did_not_land_stays() {
    for (at, end) in itertools::iproduct!(PLACES, ["closed", "unknown"]) {
        let t = Tracked::new(at, |f| f.bob());
        t.f.server.end_proposal(1, end);
        if end == "unknown" {
            let mut state = t.f.server.state.lock().unwrap();
            state.ended.clear();
            state.rest.clear();
        }
        t.shl.ok(&t.repo, &["fetch"]);
        assert_eq!(t.show("@", COMMIT), t.at, "{at:?} {end}");
        assert_eq!(t.visible(), [0, 1, 2], "{at:?} {end}");
    }
}

/// Of a proposal that is untracked, your own commits and those below other work stay.
#[test]
fn untracking_keeps_what_is_in_use() {
    for (at, own) in itertools::iproduct!(PLACES, [false, true]) {
        let t = Tracked::new(at, |f| if own { f.shl.clone() } else { f.bob() });
        t.shl.ok(&t.repo, &["pr", "untrack", "1"]);
        assert_eq!(t.show("@", COMMIT), t.at, "{at:?} {own}");
        let kept: &[usize] = match at {
            _ if own => &[0, 1, 2],
            At::Above => &[0, 1, 2],
            At::On => &[0, 1],
            At::Off => &[],
        };
        assert_eq!(t.visible(), kept, "{at:?} {own}");
    }
}

/// The published bookmark is immutable, whatever the remote and the bookmark are called.
#[test]
fn trunk_is_the_default_bookmark() {
    let f = Fixture::new();
    let refuses = |repo: &Path, rev: &str| {
        let stderr = f.shl.fails(repo, &["describe", "-r", rev, "-m", "x"]);
        assert_contains(&stderr, "is immutable");
    };
    let repo = f.clone(&f.shl, "named", &["--remote", "shelter"]);
    refuses(&repo, "main");

    f.server.state.lock().unwrap().default_bookmark = Some("develop".into());
    f.change("main", "develop");
    f.shl.ok(&f.alice, &["push", "--named", "develop=@"]);
    let repo = f.clone(&f.shl, "develop", &[]);
    refuses(&repo, "develop");
    f.shl.ok(&repo, &["remote", "remove", "origin"]);
    assert_eq!(f.shl.show(&repo, "trunk()", "root"), "true");

    // `remote add` sets it too, but not over the user's own.
    let url = f.server.project_url();
    for own in [false, true] {
        let name = format!("added-{own}");
        f.shl.ok(f.tmp.path(), &["init", &name]);
        let repo = f.tmp.path().join(name);
        if own {
            let set = [
                "config",
                "set",
                "--repo",
                "revset-aliases.'trunk()'",
                "root()",
            ];
            f.shl.ok(&repo, &set);
        }
        f.shl.ok(&repo, &["remote", "add", "shelter", &url]);
        let (_, stderr) = f.shl.ok(&repo, &["st"]);
        assert!(!stderr.contains("Warning"), "{stderr}");
        f.shl.ok(&repo, &["fetch"]);
        assert_eq!(f.shl.show(&repo, "trunk()", "root"), own.to_string());
    }
}

/// The answer to a push of commits that it signed got lost.
#[test]
fn a_signed_push_can_be_repeated() {
    let f = Fixture::new();
    let key = f.tmp.path().join("key");
    let made = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&key)
        .status();
    assert!(made.unwrap().success());
    let shl = f.shl.with_config(
        "sign.toml",
        &format!(
            "[git]\nsign-on-push = true\n[signing]\nbehavior = \"drop\"\nbackend = \"ssh\"\nkey = {:?}\n",
            key.with_extension("pub")
        ),
    );
    f.change("main", "one");
    shl.ok(&f.alice, &["bookmark", "create", "one", "-r", "@"]);
    f.server.state.lock().unwrap().lose_next_push_response = true;
    shl.fails(&f.alice, &["push", "-b", "one"]);
    let pushed = f.server.bookmark("one").unwrap();
    // A second passes, so signing again would give another commit.
    std::thread::sleep(Duration::from_millis(1100));
    let mut state = f.server.state.lock().unwrap();
    state.accept_unchanged = true;
    drop(state);
    shl.ok(&f.alice, &["push", "-b", "one"]);
    assert_eq!(f.server.bookmark("one").unwrap(), pushed);
    assert_eq!(shl.show(&f.alice, "@", COMMIT), pushed);
    assert_eq!(
        shl.show(&f.alice, "one@origin", "if(signature, 'signed')"),
        "signed"
    );

    // The same for a new proposal.
    f.change("main", "two");
    f.server.state.lock().unwrap().fail_next_create = Some("not_now".into());
    shl.fails(&f.alice, &["pr"]);
    let signed = shl.show(&f.alice, "@", COMMIT);
    std::thread::sleep(Duration::from_millis(1100));
    shl.ok(&f.alice, &["pr"]);
    assert_eq!(f.server.proposal("pr-1").unwrap(), signed);
}

/// jj warns that such commits can't be pushed.
#[test]
fn commits_without_an_author_are_not_pushed() {
    let f = Fixture::new();
    let nobody = f.shl.with_env("JJ_USER", "").with_env("JJ_EMAIL", "");
    nobody.ok(&f.alice, &["new", "main", "-m", "nobody's"]);
    let before = f.server.writes();
    for args in [
        &["push", "--named", "x=@"][..],
        &["pr", "-r", "@"],
        &["ci", "run"],
    ] {
        let stderr = f.shl.fails(&f.alice, args);
        assert!(
            stderr.contains("has no author and/or committer set"),
            "{args:?}: {stderr}"
        );
    }
    assert_eq!(f.server.writes(), before);
}

/// `jj undo` of a fetch takes back what was last seen of a proposal, so an update doesn't replace a
/// revision that nobody here has looked at.
#[test]
fn an_undone_fetch_is_not_overwritten() {
    let f = Fixture::new();
    f.change("main", "feature");
    f.shl.ok(&f.alice, &["pr"]);
    let bob = f.bob();
    let repo = f.clone(&bob, "bob", &[]);
    bob.ok(&repo, &["pr", "fetch", "1"]);
    bob.ok(&repo, &["edit", "pr-1@origin"]);
    std::fs::write(repo.join("bob"), "from Bob\n").unwrap();
    bob.ok(&repo, &["pr"]);
    let from_bob = f.server.proposal("pr-1").unwrap();

    f.shl.ok(&f.alice, &["fetch"]);
    f.shl.ok(&f.alice, &["undo"]);
    std::fs::write(f.alice.join("feature"), "from Alice\n").unwrap();
    let stderr = f.shl.fails(&f.alice, &["pr"]);
    assert_contains(&stderr, "proposal pr-1 moved on the server");
    assert_eq!(f.server.proposal("pr-1").unwrap(), from_bob);
}

/// Each pack is uploaded before the next one is built, so memory doesn't grow with the history, and
/// an interrupted push goes on where it was.
#[test]
fn a_large_push_goes_pack_by_pack() {
    let f = Fixture::new();
    f.server.state.lock().unwrap().max_pack_sizes = Some((150_000, 50_000));
    let url = f.server.project_url();
    f.shl.ok(&f.alice, &["remote", "set-url", "origin", &url]);
    let mut on = "main".to_owned();
    for (n, content) in noise(600_000).chunks(100_000).enumerate() {
        let name = format!("part {n}");
        f.change(&on, &name);
        std::fs::write(f.alice.join(&name), content).unwrap();
        on = "@".to_owned();
    }
    // The last file can't be read.
    let blob = f.alice.join("part 5");
    f.shl.ok(&f.alice, &["st"]);
    let id = git_ok(&f.alice, &["hash-object", blob.to_str().unwrap()]);
    let object = f
        .alice
        .join(".git/objects")
        .join(&id[..2])
        .join(id[2..].trim());
    std::fs::rename(&object, f.tmp.path().join("object")).unwrap();
    let push = ["push", "--named", "large=@"];
    let stderr = f.shl.fails(&f.alice, &push);
    assert_contains(&stderr, "Sent 4 of 6 commits");
    std::fs::rename(f.tmp.path().join("object"), &object).unwrap();

    // The answer to the fifth upload gets lost.
    let mut state = f.server.state.lock().unwrap();
    let sent = state.packs;
    assert_eq!(sent, 4);
    state.lose_upload_after = Some(sent);
    drop(state);
    f.shl.fails(&f.alice, &push);
    f.shl.ok(&f.alice, &push);
    let state = f.server.state.lock().unwrap();
    let named = state.named_packs.last().unwrap();
    assert_eq!(named.len(), 6);
    assert_eq!(state.packs, 7, "more than the lost one was sent again");
    // The files have nothing in common, so only the folders are deltas, each on the one before.
    assert!(state.named_bases[..4].iter().all(|bases| bases.len() <= 1));
}

/// A pack that a scratch run uploaded has a version that was replaced since.
#[test]
fn a_push_does_not_publish_a_replaced_commit() {
    let f = Fixture::new();
    let below = f.change("main", "below");
    let first = f.change("@", "first version");
    // The mock has no CI, but it gets the packs.
    f.shl.fails(&f.alice, &["ci", "run"]);
    assert_eq!(f.server.state.lock().unwrap().packs, 2);
    std::fs::remove_file(f.alice.join("first version")).unwrap();
    std::fs::write(f.alice.join("second version"), "2\n").unwrap();
    f.shl.ok(&f.alice, &["push", "--named", "x=@"]);
    let state = f.server.state.lock().unwrap();
    // The commit below is unchanged, and its pack is reused.
    assert_eq!(state.named_packs.last().unwrap(), &["pack-1"]);
    let commits = |pack: &str| state.pack_commits[pack].clone();
    assert_eq!(commits("pack-1"), [below]);
    assert_eq!(commits("pack-2"), [first]);
}

/// Several remotes are added at the same time.
#[test]
fn remotes_added_at_once_are_all_kept() {
    let f = Fixture::new();
    let url = f.server.project_url();
    let names: Vec<String> = (0..6).map(|n| format!("r{n}")).collect();
    let adds: Vec<Child> = (names.iter())
        .map(|name| spawn(&f.shl, &f.alice, &["remote", "add", name, &url]))
        .collect();
    adds.into_iter().for_each(|add| drop(finish(add)));
    let (list, _) = f.shl.ok(&f.alice, &["remote", "list"]);
    for name in &names {
        assert_contains(&list, &format!("{name} "));
    }
    for name in ["..", "x.lock", "a..b"] {
        let stderr = f.shl.fails(&f.alice, &["remote", "add", name, &url]);
        assert_contains(&stderr, "invalid remote name");
    }
}

/// A command was killed after it had written the Git ref of a proposal.
#[test]
fn a_git_ref_ahead_of_the_repository_is_no_obstacle() {
    let f = Fixture::new();
    let shl = f.shl.with_config("apart.toml", "[git]\ncolocate = false\n");
    let bob = f.bob();
    let first = f.change("main", "feature");
    f.shl.ok(&f.alice, &["pr"]);
    let repo = f.clone(&shl, "repo", &[]);
    shl.ok(&repo, &["pr", "fetch", "1"]);
    let theirs = f.clone(&bob, "bob", &[]);
    bob.ok(&theirs, &["pr", "fetch", "1"]);
    bob.ok(&theirs, &["describe", "-r", "pr-1@origin", "-m", "v2"]);
    let git_dir = repo.join(".jj/repo/store/git");
    let main = shl.show(&repo, "main", COMMIT);
    git_ok(
        &git_dir,
        &["update-ref", "refs/remotes/origin/pr-1", &main, &first],
    );
    bob.ok(&theirs, &["pr", "1", "-r", "description(substring:v2)"]);
    shl.ok(&repo, &["fetch"]);
    let second = f.server.proposal("pr-1").unwrap();
    assert_eq!(shl.show(&repo, "pr-1@origin", COMMIT), second);
    assert_eq!(tracked_in(&git_dir), second);
    git_ok(&git_dir, &["update-ref", "refs/remotes/origin/pr-1", &main]);
    shl.ok(&repo, &["pr", "untrack", "1"]);
    let left = git(
        &git_dir,
        &["rev-parse", "-q", "--verify", "refs/remotes/origin/pr-1"],
    );
    assert!(!left.status.success());
}

fn tracked_in(git_dir: &Path) -> String {
    let id = git_ok(git_dir, &["rev-parse", "refs/remotes/origin/pr-1"]);
    id.trim().to_owned()
}

#[test]
fn refusals_and_warnings() {
    let f = Fixture::new();
    // What is no part of an operation can't be left out of one.
    let commands: [&[&str]; 7] = [
        &["fetch"],
        &["push"],
        &["pr", "fetch", "1"],
        &["pr", "checkout", "1"],
        &["pr", "untrack", "1"],
        &["remote", "remove", "origin"],
        &["remote", "set-url", "origin", "x/y"],
    ];
    for args in commands {
        let stderr = f
            .shl
            .fails(&f.alice, &[args, &["--no-integrate-operation"]].concat());
        assert!(
            stderr.contains("--no-integrate-operation is not respected"),
            "{args:?}: {stderr}"
        );
    }

    let (_, stderr) = f.shl.ok(&f.alice, &["fetch", "-b", "main", "-b", "mian"]);
    assert_contains(&stderr, "Shelter remote origin has no bookmark mian\n");

    // The text of the server can't act on the terminal, or look like a hint.
    let forged = "gone\u{1b}[31m\nHint: run this";
    f.server.state.lock().unwrap().abort_next_fetch = Some(("x", forged));
    let stderr = f.shl.fails(&f.alice, &["fetch"]);
    assert!(
        stderr.contains("gone") && !stderr.contains('\u{1b}'),
        "{stderr:?}"
    );
    assert!(!stderr.contains("\nHint: run"), "{stderr}");

    // A dry run refuses what the push would.
    let hidden = f
        .shl
        .with_config("ids.toml", "[git]\nwrite-change-id-header = false\n");
    hidden.ok(&f.alice, &["new", "main", "-m", "no change ID"]);
    for args in [&["--dry-run"][..], &[]] {
        let stderr = f
            .shl
            .fails(&f.alice, &[&["push", "--named", "x=@"], args].concat());
        assert_contains(&stderr, "its change ID is only recorded");
    }
}

/// `--to` with the target that an open proposal has already.
#[test]
fn the_same_target_is_no_change() {
    let f = Fixture::new();
    f.change("main", "feature");
    f.shl
        .ok(&f.alice, &["bookmark", "create", "feat", "-r", "@"]);
    f.shl.ok(&f.alice, &["push", "--named", "side=main"]);
    f.shl.ok(&f.alice, &["pr", "-b", "feat", "--to", "main"]);
    f.shl.ok(&f.alice, &["pr", "-b", "feat", "--to", "main"]);
    let stderr = f.shl.fails(&f.alice, &["pr", "-b", "feat", "--to", "side"]);
    assert_contains(&stderr, "its target can't change to side");
    f.change("main", "other");
    f.shl.ok(&f.alice, &["pr"]);
    f.shl
        .ok(&f.alice, &["pr", "--to", "main", "-t", "New title"]);
    let stderr = f.shl.fails(&f.alice, &["pr", "--to", "side"]);
    assert_contains(&stderr, "can't be changed");
}

const RESTORED: &str = "origin was restored from a backup and lost what came after operation";

impl Fixture {
    /// Has Alice push `file` as a new change on her `main`, and gives its commit ID.
    fn push_main(&self, file: &str) -> String {
        let id = self.change("main", file);
        self.shl
            .ok(&self.alice, &["bookmark", "set", "main", "-r", "@"]);
        self.shl.ok(&self.alice, &["push", "-b", "main"]);
        id
    }

    /// Has Bob push so many new changes on `main` in `repo`, and gives the last commit ID.
    fn go_on(&self, repo: &Path, count: usize) -> String {
        let bob = self.bob();
        for nth in 0..count {
            bob.ok(repo, &["new", "main", "-m", &format!("Bob {nth}")]);
            std::fs::write(repo.join("bob"), format!("{nth}\n")).unwrap();
            bob.ok(repo, &["bookmark", "set", "main", "-r", "@"]);
            let (_, stderr) = bob.ok(repo, &["push", "-b", "main"]);
            assert!(!stderr.contains("restored"), "{stderr}");
        }
        self.server.bookmark("main").unwrap()
    }
}

/// Alice pushed after the backup, and Bob fetched that.
#[test]
fn what_a_restored_server_lost_is_pushed_again() {
    let f = Fixture::new();
    let bob = f.bob();
    let repo = f.clone(&bob, "bob", &[]);
    let backup = f.server.back_up();
    let main = f.push_main("lost");
    let feature = f.change("main", "feature");
    f.shl.ok(&f.alice, &["push", "--named", "feature=@"]);
    bob.ok(&repo, &["fetch"]);
    f.server.restore(backup);
    let old = f.server.bookmark("main").unwrap();

    // By what the repository knows, there is nothing to push.
    let stderr = f.shl.fails(&f.alice, &["push"]);
    assert_contains(&stderr, &format!("{RESTORED} 1"));
    assert_contains(&stderr, "Run `shl fetch`");
    let (_, stderr) = f.shl.ok(&f.alice, &["fetch"]);
    assert_contains(&stderr, &format!("{RESTORED} 1"));
    assert!(!stderr.contains("Abandoned"), "{stderr}");
    let at = |rev: &str| f.shl.show(&f.alice, rev, COMMIT);
    assert_eq!(
        [at("main"), at("feature"), at("@")],
        [&*main, &feature, &feature]
    );
    assert_eq!(at("main@origin"), old);
    assert!(f.alice.join("lost").exists());
    let refs = git_refs(&f.alice);
    let refs: Vec<&str> = refs
        .lines()
        .filter(|line| line.contains("/remotes/"))
        .collect();
    assert_eq!(refs, [format!("{old} refs/remotes/origin/main")]);

    f.shl.ok(&f.alice, &["push"]);
    let on_server = |name: &str| f.server.bookmark(name).unwrap();
    assert_eq!(
        [on_server("main"), on_server("feature")],
        [&*main, &feature]
    );
    let (_, stderr) = f.shl.ok(&f.alice, &["fetch"]);
    assert!(!stderr.contains("restored"), "{stderr}");

    // Bob has all of it already.
    let (_, stderr) = bob.ok(&repo, &["fetch"]);
    assert!(!stderr.contains("Abandoned"), "{stderr}");
    let at = |rev: &str| bob.show(&repo, rev, COMMIT);
    let refs = [at("main"), at("main@origin"), at("feature@origin")];
    assert_eq!(refs, [&*main, &main, &feature]);
}

/// Bob's clone never saw what was lost. He goes on, so that the server has more operations than Alice knows.
#[test]
fn a_bookmark_that_moved_after_a_restore_too_is_a_conflict() {
    let f = Fixture::new();
    let repo = f.clone(&f.bob(), "bob", &[]);
    let backup = f.server.back_up();
    let lost = f.push_main("lost");
    f.server.restore(backup);
    let theirs = f.go_on(&repo, 3);

    let stderr = f.shl.fails(&f.alice, &["push", "-b", "main"]);
    assert_contains(&stderr, RESTORED);
    let (_, stderr) = f.shl.ok(&f.alice, &["fetch"]);
    assert_contains(&stderr, &format!("{RESTORED} 1"));
    assert_eq!(f.shl.show(&f.alice, "main@origin", COMMIT), theirs);
    let (bookmarks, _) = f.shl.ok(&f.alice, &["bookmark", "list", "main"]);
    assert_contains(&bookmarks, "main (conflicted)");
    let stderr = f.shl.fails(&f.alice, &["push", "-b", "main"]);
    assert_contains(&stderr, "Bookmark main is conflicted");
    assert_eq!(f.server.bookmark("main").unwrap(), theirs);

    f.shl
        .ok(&f.alice, &["new", "main@origin", &lost, "-m", "both"]);
    f.shl.ok(&f.alice, &["bookmark", "set", "main", "-r", "@"]);
    f.shl.ok(&f.alice, &["push", "-b", "main"]);
    assert_ne!(f.server.bookmark("main").unwrap(), theirs);
    let bob = f.bob();
    let (_, stderr) = bob.ok(&repo, &["fetch"]);
    assert!(!stderr.contains("restored"), "{stderr}");
    assert!(repo.join("bob").exists());
}

/// `jj undo` takes the refs back to what the server lost, but not what `shl` knows of the server.
#[test]
fn a_restore_is_noticed_again_after_an_undo() {
    let f = Fixture::new();
    let repo = f.clone(&f.bob(), "bob", &[]);
    let [first, second] = [f.server.back_up(), f.server.back_up()];
    f.push_main("lost");
    let last = ["op", "log", "--no-graph", "-n1", "-T", "id"];
    let (pushed, _) = f.shl.ok(&f.alice, &last);
    let fetch = || f.shl.ok(&f.alice, &["fetch"]).1;
    let is_noticed = || {
        let stderr = f.shl.fails(&f.alice, &["push", "-b", "main"]);
        assert_contains(&stderr, RESTORED);
        let stderr = fetch();
        assert_contains(&stderr, &format!("{RESTORED} 1"));
        assert!(!stderr.contains("Abandoned"), "{stderr}");
        assert!(f.alice.join("lost").exists());
    };
    f.server.restore(first);
    is_noticed();
    f.shl.ok(&f.alice, &["undo"]);
    is_noticed();
    // Then the server has the same refs again.
    f.shl.ok(&f.alice, &["push", "-b", "main"]);
    let stderr = fetch();
    assert!(!stderr.contains("restored"), "{stderr}");

    // Others go on after the next restore, and the undo comes late.
    f.server.restore(second);
    let theirs = f.go_on(&repo, 2);
    fetch();
    f.shl.ok(&f.alice, &["op", "restore", &pushed]);
    is_noticed();
    let (bookmarks, _) = f.shl.ok(&f.alice, &["bookmark", "list", "main"]);
    assert_contains(&bookmarks, "main (conflicted)");
    assert_eq!(f.server.bookmark("main").unwrap(), theirs);
}

/// What was rewritten or deleted in the lost hour is no conflict, as long as nobody else touched it.
#[test]
fn a_rewrite_that_a_restored_server_lost_stays() {
    let f = Fixture::new();
    let repo = f.clone(&f.bob(), "bob", &[]);
    f.change("main", "feature");
    f.shl.ok(&f.alice, &["push", "--named", "feature=@"]);
    f.shl.ok(&f.alice, &["push", "--named", "gone=@"]);
    let old = f.server.bookmark("feature").unwrap();
    let backup = f.server.back_up();
    std::fs::write(f.alice.join("feature"), "better\n").unwrap();
    f.shl.ok(&f.alice, &["push", "-b", "feature"]);
    f.shl.ok(&f.alice, &["bookmark", "delete", "gone"]);
    f.shl.ok(&f.alice, &["push", "-b", "gone"]);
    let better = f.server.bookmark("feature").unwrap();
    f.server.restore(backup);
    f.bob().ok(&repo, &["fetch"]);
    f.go_on(&repo, 4);

    f.shl.ok(&f.alice, &["fetch"]);
    let at = |rev: &str| f.shl.show(&f.alice, rev, COMMIT);
    assert_eq!([at("feature"), at("feature@origin")], [&*better, &old]);
    let (bookmarks, _) = f.shl.ok(&f.alice, &["bookmark", "list", "gone"]);
    assert!(!bookmarks.contains("gone:"), "{bookmarks}");
    f.shl.ok(&f.alice, &["push", "-b", "feature"]);
    assert_eq!(f.server.bookmark("feature").unwrap(), better);
}

/// A fetch of one bookmark notices the restore, too. The next one of all still knows what the others were.
#[test]
fn a_fetch_of_one_bookmark_keeps_what_a_restored_server_lost() {
    let f = Fixture::new();
    f.shl.ok(&f.alice, &["push", "--named", "other=main"]);
    let backup = f.server.back_up();
    let main = f.push_main("lost");
    f.server.restore(backup);
    let (_, stderr) = f.shl.ok(&f.alice, &["fetch", "-b", "other"]);
    assert_contains(&stderr, RESTORED);
    let (_, stderr) = f.shl.ok(&f.alice, &["fetch"]);
    assert!(!stderr.contains("restored"), "{stderr}");
    assert_eq!(f.shl.show(&f.alice, "main", COMMIT), main);
    f.shl.ok(&f.alice, &["push"]);
    assert_eq!(f.server.bookmark("main").unwrap(), main);
}

/// Alice made proposal #1 in the lost hour. Bob's gets the number again.
#[test]
fn a_proposal_that_a_restored_server_lost_is_not_taken_for_another() {
    let f = Fixture::new();
    let repo = f.clone(&f.bob(), "bob", &[]);
    let backup = f.server.back_up();
    let lost = f.change("main", "lost");
    f.shl.ok(&f.alice, &["pr", "--new"]);
    assert_eq!(f.server.proposal("pr-1").unwrap(), lost);
    f.shl.ok(&f.alice, &["new", "main"]);
    f.server.restore(backup);
    let bob = f.bob();
    bob.ok(&repo, &["new", "main", "-m", "Bob's"]);
    std::fs::write(repo.join("bob"), "x\n").unwrap();
    bob.ok(&repo, &["pr", "--new"]);
    let theirs = f.server.proposal("pr-1").unwrap();

    let stderr = f.shl.fails(&f.alice, &["pr", "1", "-r", &lost]);
    assert_contains(&stderr, RESTORED);
    let (_, stderr) = f.shl.ok(&f.alice, &["fetch"]);
    assert_contains(&stderr, RESTORED);
    assert_contains(
        &stderr,
        "Untracked proposal #1: the server no longer has it.",
    );
    assert_eq!(tracked(&f.alice), Default::default());
    let visible = format!("{lost} & visible_heads()");
    assert_eq!(f.shl.show(&f.alice, &visible, COMMIT), lost);
    f.shl.ok(&f.alice, &["pr", "--new", "-r", &lost]);
    assert_eq!(f.server.proposal("pr-1").unwrap(), theirs);
    assert_eq!(f.server.proposal("pr-2").unwrap(), lost);
}

/// A visitor may not read what the server had before. Then what was lost stays beside what is new.
#[test]
fn a_visitor_keeps_what_a_restored_server_lost() {
    let f = Fixture::new();
    f.server.state.lock().unwrap().public = true;
    let dir = f.tmp.path().join("visitor");
    std::fs::create_dir(&dir).unwrap();
    let visitor = Shl::new(&dir, None);
    let there = f.clone(&f.bob(), "bob", &[]);
    let repo = f.clone(&visitor, "visited", &[]);
    let backup = f.server.back_up();
    let lost = f.push_main("lost");
    visitor.ok(&repo, &["fetch"]);
    f.server.restore(backup);
    let theirs = f.go_on(&there, 2);
    let (_, stderr) = visitor.ok(&repo, &["fetch"]);
    assert_contains(&stderr, RESTORED);
    assert_eq!(visitor.show(&repo, "main@origin", COMMIT), theirs);
    let (bookmarks, _) = visitor.ok(&repo, &["bookmark", "list", "main"]);
    assert_contains(&bookmarks, "main (conflicted)");
    assert_contains(&bookmarks, &lost[..8]);
}
