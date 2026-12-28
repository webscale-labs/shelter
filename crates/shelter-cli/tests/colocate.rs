//! Integration tests for `shl init` colocation behavior (`git.colocate`, `--colocate`,
//! `--no-colocate`) and separation of `.jj/repo/shelter/remotes.toml` from `.git/config`.

mod common;

use bytes::Bytes;
use common::MockServer;
use common::Shl;
use common::TOKEN;
use common::git_ok;
use prost::Message as _;
use shelter_proto::pack::PackWriter;
use shelter_proto::pb;
use shelter_testing::assert_contains;

const COLOCATE_FALSE: &str = "[git]\ncolocate = false\n";

#[test]
fn init_honors_git_colocate_setting_and_flags() {
    let tmp = shelter_testing::temp_dir();
    let dir = tmp.path();
    let shl = Shl::new(dir, Some(TOKEN));

    // Default jj config (`git.colocate = true`): `shl init` creates a colocated repo.
    shl.ok(dir, &["init", "default-repo"]);
    let default_repo = dir.join("default-repo");
    assert!(default_repo.join(".jj").is_dir());
    assert!(default_repo.join(".git").is_dir());
    assert_eq!(
        std::fs::read_to_string(default_repo.join(".jj/.gitignore")).unwrap(),
        "/*\n"
    );
    // `.git` is clean and has no remotes configured in `.git/config`.
    assert_eq!(git_ok(&default_repo, &["status", "--porcelain"]), "");
    assert_eq!(git_ok(&default_repo, &["remote"]), "");

    // `--no-colocate` overrides `git.colocate = true`.
    shl.ok(dir, &["init", "--no-colocate", "no-colocate-repo"]);
    let no_coloc = dir.join("no-colocate-repo");
    assert!(no_coloc.join(".jj").is_dir());
    assert!(!no_coloc.join(".git").exists());
    assert!(no_coloc.join(".jj/repo/store/git").is_dir());

    // `git.colocate = false`: `shl init` is non-colocated by default.
    let no_colocate = shl.with_config("false.toml", COLOCATE_FALSE);
    no_colocate.ok(dir, &["init", "cfg-false-repo"]);
    let cfg_false = dir.join("cfg-false-repo");
    assert!(cfg_false.join(".jj").is_dir());
    assert!(!cfg_false.join(".git").exists());
    assert!(cfg_false.join(".jj/repo/store/git").is_dir());

    // `--colocate` overrides `git.colocate = false`.
    no_colocate.ok(dir, &["init", "--colocate", "override-colocate-repo"]);
    let override_coloc = dir.join("override-colocate-repo");
    assert!(override_coloc.join(".jj").is_dir());
    assert!(override_coloc.join(".git").is_dir());
    assert_eq!(
        std::fs::read_to_string(override_coloc.join(".jj/.gitignore")).unwrap(),
        "/*\n"
    );

    // `--colocate` and `--no-colocate` conflict.
    shl.fails(
        dir,
        &["init", "--colocate", "--no-colocate", "conflict-repo"],
    );
}

#[test]
fn init_with_existing_git_repo() {
    let tmp = shelter_testing::temp_dir();
    let shl = Shl::new(tmp.path(), Some(TOKEN));

    let existing = tmp.path().join("existing");
    std::fs::create_dir_all(&existing).unwrap();
    git_ok(&existing, &["init", "-q", "-b", "main"]);
    std::fs::write(existing.join("hello.txt"), "hello\n").unwrap();
    git_ok(&existing, &["add", "hello.txt"]);
    git_ok(
        &existing,
        &[
            "-c",
            "user.name=Alice",
            "-c",
            "user.email=alice@example.com",
            "commit",
            "-q",
            "-m",
            "initial",
        ],
    );

    // `--no-colocate` refuses when `.git` already exists.
    let stderr = shl.fails(&existing, &["init", "--no-colocate"]);
    assert!(
        stderr.contains("existing Git repo"),
        "unexpected stderr: {stderr}"
    );
    assert!(!existing.join(".jj").exists());

    // Colocated `shl init` adopts the existing `.git` repo and imports its refs.
    shl.ok(&existing, &["init"]);
    assert!(existing.join(".jj").is_dir());
    assert_eq!(
        std::fs::read_to_string(existing.join(".jj/.gitignore")).unwrap(),
        "/*\n"
    );
    let (log, _) = shl.ok(
        &existing,
        &[
            "log",
            "--no-pager",
            "--no-graph",
            "-r",
            "main",
            "-T",
            "description",
        ],
    );
    assert_eq!(log.trim(), "initial");
}

/// Serves `alice/demo` (an empty project), `alice/docs` with its wiki
/// `alice/docs+wiki`, and `alice/broken`, whose fetch fails.
fn start_mock_shelter_server() -> MockServer {
    const PROTOBUF: &str = "application/x-protobuf";
    let server_info = common::server_info(&["abort-record"]).encode_to_vec();
    let project_info = |path: &str, id: u8| {
        pb::ProjectInfo {
            path: path.into(),
            project_id: Bytes::from(vec![id; 16]),
            object_format: Some(common::git_format()),
            default_bookmark: "main".into(),
            ..Default::default()
        }
        .encode_to_vec()
    };
    let demo_info = project_info("alice/demo", 7);
    let broken_info = project_info("alice/broken", 8);
    let wiki_info = project_info("alice/docs+wiki", 10);
    let docs_info = pb::ProjectInfo {
        // The hint uses the path of the wiki, and nothing else that a server sends.
        subprojects: vec!["alice/docs+notes".into(), "alice/docs+wiki".into()],
        ..pb::ProjectInfo::decode(&project_info("alice/docs", 9)[..]).unwrap()
    }
    .encode_to_vec();
    let mut empty_fetch = pb::FetchResponseHeader {
        view: Some(pb::View::default()),
        partial: false,
    }
    .encode_length_delimited_to_vec();
    empty_fetch.extend_from_slice(&PackWriter::new().finish_to_vec().0);

    MockServer::start(move |_, request| {
        if !request.authorized {
            return Some(common::unauthorized());
        }
        let path = request.target.split('?').next().unwrap();
        Some(match (request.method.as_str(), path) {
            ("GET", "/api/shelter/v1/info") => ("200 OK", PROTOBUF, server_info.clone()),
            ("GET", "/api/shelter/v1/projects/alice/demo") => {
                ("200 OK", PROTOBUF, demo_info.clone())
            }
            ("GET", "/api/shelter/v1/projects/alice/broken") => {
                ("200 OK", PROTOBUF, broken_info.clone())
            }
            ("GET", "/api/shelter/v1/projects/alice/docs") => {
                ("200 OK", PROTOBUF, docs_info.clone())
            }
            ("GET", "/api/shelter/v1/projects/alice/docs+wiki") => {
                ("200 OK", PROTOBUF, wiki_info.clone())
            }
            (
                "POST",
                "/api/shelter/v1/projects/alice/demo/fetch"
                | "/api/shelter/v1/projects/alice/docs/fetch"
                | "/api/shelter/v1/projects/alice/docs+wiki/fetch",
            ) => ("200 OK", "application/x-shelter-fetch", empty_fetch.clone()),
            ("POST", "/api/shelter/v1/projects/alice/broken/fetch") => {
                ("500 Internal Server Error", "text/plain", b"boom".to_vec())
            }
            _ => ("404 Not Found", "text/plain", b"not found".to_vec()),
        })
    })
}

/// The hint takes the wiki from what cloning reads anyway.
#[test]
fn clone_names_the_wiki_and_puts_it_beside_the_project() {
    let server = start_mock_shelter_server();
    let tmp = shelter_testing::temp_dir();
    let dir = tmp.path();
    let shl = Shl::new(dir, Some(TOKEN));
    let hint = |stderr: &str| {
        let line = stderr
            .lines()
            .find(|line| line.starts_with("Hint: This project has a wiki"));
        line.map(str::to_owned)
    };

    let docs = format!("{}/alice/docs", server.url);
    let (_, stderr) = shl.ok(dir, &["clone", &docs]);
    let expected = format!("Hint: This project has a wiki. Clone it with `shl clone {docs}+wiki`");
    assert_eq!(hint(&stderr), Some(expected), "{stderr}");
    assert!(dir.join("docs/.jj").is_dir());

    let wiki = format!("{docs}+wiki");
    let (_, stderr) = shl.ok(dir, &["clone", &wiki]);
    assert_eq!(hint(&stderr), None, "{stderr}");
    assert_contains(&stderr, r#"into "docs-wiki""#);
    assert!(dir.join("docs-wiki/.jj").is_dir());
    assert!(!dir.join("docs+wiki").exists());
    // A named destination is taken as it is, and `%2B` is the same project.
    shl.ok(dir, &["clone", &wiki.replace('+', "%2B"), "a+b"]);
    assert!(dir.join("a+b/.jj").is_dir());

    let (_, stderr) = shl.ok(dir, &["clone", &format!("{}/alice/demo", server.url)]);
    assert_eq!(hint(&stderr), None, "{stderr}");
}

#[test]
fn clone_honors_git_colocate_setting_flags_and_cleanup() {
    let server = start_mock_shelter_server();
    let tmp = shelter_testing::temp_dir();
    let dir = tmp.path();
    let shl = Shl::new(dir, Some(TOKEN));
    let no_colocate = shl.with_config("false.toml", COLOCATE_FALSE);

    let demo_url = format!("{}/alice/demo", server.url);
    let broken_url = format!("{}/alice/broken", server.url);

    // Default (`git.colocate = true`): colocated clone, `.git/config` has no remotes,
    // `.jj/repo/shelter/remotes.toml` owns the Shelter remote.
    shl.ok(dir, &["clone", &demo_url, "coloc"]);
    let coloc = dir.join("coloc");
    assert!(coloc.join(".jj").is_dir());
    assert!(coloc.join(".git").is_dir());
    assert_eq!(
        std::fs::read_to_string(coloc.join(".jj/.gitignore")).unwrap(),
        "/*\n"
    );
    assert!(coloc.join(".jj/repo/shelter/remotes.toml").is_file());
    assert_eq!(git_ok(&coloc, &["remote"]), "");
    assert_eq!(git_ok(&coloc, &["status", "--porcelain"]), "");

    // `--no-colocate` overrides `git.colocate = true`.
    shl.ok(dir, &["clone", "--no-colocate", &demo_url, "nocoloc"]);
    assert!(!dir.join("nocoloc/.git").exists());
    assert!(dir.join("nocoloc/.jj/repo/store/git").is_dir());

    // `git.colocate = false`: non-colocated by default.
    no_colocate.ok(dir, &["clone", &demo_url, "cfg-false"]);
    assert!(!dir.join("cfg-false/.git").exists());

    // `--colocate` overrides `git.colocate = false`.
    no_colocate.ok(dir, &["clone", "--colocate", &demo_url, "cfg-override"]);
    assert!(dir.join("cfg-override/.git").is_dir());
    assert_eq!(
        std::fs::read_to_string(dir.join("cfg-override/.jj/.gitignore")).unwrap(),
        "/*\n"
    );

    // A failed colocated clone cleans up `.git`, `.jj`, and the created directory.
    shl.fails(dir, &["clone", &broken_url, "failed-coloc"]);
    assert!(
        !dir.join("failed-coloc").exists(),
        "failed colocated clone left directory behind"
    );
}
