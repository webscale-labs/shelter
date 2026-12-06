//! Integration tests for `shl init` colocation behavior (`git.colocate`, `--colocate`,
//! `--no-colocate`) and separation of `.jj/repo/shelter/remotes.toml` from `.git/config`.

use std::io::Read as _;
use std::io::Write as _;
use std::net::TcpListener;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use bytes::Bytes;
use prost::Message as _;
use shelter_proto::pack::PackWriter;
use shelter_proto::pb;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "shl-colocate-test-{}-{}-{n}",
            std::process::id(),
            label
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

fn shl_bin() -> &'static str {
    env!("CARGO_BIN_EXE_shl")
}

/// The API token the mock server accepts; every request must carry it.
const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn run_shl(cwd: &Path, jj_config: &Path, args: &[&str]) -> Output {
    let dir = jj_config.parent().unwrap();
    Command::new(shl_bin())
        .current_dir(cwd)
        .env("JJ_CONFIG", jj_config)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("JJ_USER", "Alice")
        .env("JJ_EMAIL", "alice@example.com")
        .env("SHELTER_CREDENTIALS", dir.join("credentials.toml"))
        .env("SHELTER_SERVERS", dir.join("servers.toml"))
        .env("SHELTER_TOKEN", TOKEN)
        .args(args)
        .output()
        .expect("failed to execute shl")
}

fn run_git(cwd: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .current_dir(cwd)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args)
        .output()
        .expect("failed to execute git")
}

fn assert_ok(out: &Output, label: &str) {
    assert!(
        out.status.success(),
        "{label} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn init_honors_git_colocate_setting_and_flags() {
    let tmp = TempDir::new("flags");
    let default_cfg = tmp.path().join("default.toml");
    std::fs::write(&default_cfg, "").unwrap();

    // 1. Default jj config (`git.colocate = true`): `shl init` creates a colocated repo.
    let out = run_shl(tmp.path(), &default_cfg, &["init", "default-repo"]);
    assert_ok(&out, "shl init default-repo");
    let default_repo = tmp.path().join("default-repo");
    assert!(default_repo.join(".jj").is_dir());
    assert!(default_repo.join(".git").is_dir());
    assert_eq!(
        std::fs::read_to_string(default_repo.join(".jj/.gitignore")).unwrap(),
        "/*\n"
    );
    // `.git` is clean and has no remotes configured in `.git/config`.
    let status = run_git(&default_repo, &["status", "--porcelain"]);
    assert_ok(&status, "git status");
    assert!(
        status.stdout.is_empty(),
        "expected clean git status, got: {}",
        String::from_utf8_lossy(&status.stdout)
    );
    let remotes = run_git(&default_repo, &["remote"]);
    assert_ok(&remotes, "git remote");
    assert!(remotes.stdout.is_empty());

    // 2. `--no-colocate` overrides `git.colocate = true`.
    let out = run_shl(
        tmp.path(),
        &default_cfg,
        &["init", "--no-colocate", "no-colocate-repo"],
    );
    assert_ok(&out, "shl init --no-colocate");
    let no_coloc = tmp.path().join("no-colocate-repo");
    assert!(no_coloc.join(".jj").is_dir());
    assert!(!no_coloc.join(".git").exists());
    assert!(no_coloc.join(".jj/repo/store/git").is_dir());

    // 3. `git.colocate = false`: `shl init` is non-colocated by default.
    let false_cfg = tmp.path().join("false.toml");
    std::fs::write(&false_cfg, "[git]\ncolocate = false\n").unwrap();
    let out = run_shl(tmp.path(), &false_cfg, &["init", "cfg-false-repo"]);
    assert_ok(&out, "shl init with git.colocate=false");
    let cfg_false = tmp.path().join("cfg-false-repo");
    assert!(cfg_false.join(".jj").is_dir());
    assert!(!cfg_false.join(".git").exists());
    assert!(cfg_false.join(".jj/repo/store/git").is_dir());

    // 4. `--colocate` overrides `git.colocate = false`.
    let out = run_shl(
        tmp.path(),
        &false_cfg,
        &["init", "--colocate", "override-colocate-repo"],
    );
    assert_ok(&out, "shl init --colocate");
    let override_coloc = tmp.path().join("override-colocate-repo");
    assert!(override_coloc.join(".jj").is_dir());
    assert!(override_coloc.join(".git").is_dir());
    assert_eq!(
        std::fs::read_to_string(override_coloc.join(".jj/.gitignore")).unwrap(),
        "/*\n"
    );

    // 5. `--colocate` and `--no-colocate` conflict.
    let out = run_shl(
        tmp.path(),
        &default_cfg,
        &["init", "--colocate", "--no-colocate", "conflict-repo"],
    );
    assert!(!out.status.success());
}

#[test]
fn init_with_existing_git_repo() {
    let tmp = TempDir::new("existing-git");
    let default_cfg = tmp.path().join("default.toml");
    std::fs::write(&default_cfg, "").unwrap();

    // Create an existing Git repo with one commit.
    let existing = tmp.path().join("existing");
    std::fs::create_dir_all(&existing).unwrap();
    assert_ok(
        &run_git(&existing, &["init", "-q", "-b", "main"]),
        "git init",
    );
    std::fs::write(existing.join("hello.txt"), "hello\n").unwrap();
    assert_ok(&run_git(&existing, &["add", "hello.txt"]), "git add");
    assert_ok(
        &run_git(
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
        ),
        "git commit",
    );

    // `--no-colocate` refuses when `.git` already exists.
    let refused = run_shl(&existing, &default_cfg, &["init", "--no-colocate"]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("existing Git repo"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert!(!existing.join(".jj").exists());

    // Colocated `shl init` adopts the existing `.git` repo and imports its refs.
    let ok = run_shl(&existing, &default_cfg, &["init"]);
    assert_ok(&ok, "shl init in existing git repo");
    assert!(existing.join(".jj").is_dir());
    assert_eq!(
        std::fs::read_to_string(existing.join(".jj/.gitignore")).unwrap(),
        "/*\n"
    );
    let log = run_shl(
        &existing,
        &default_cfg,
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
    assert_ok(&log, "shl log main");
    assert_eq!(String::from_utf8_lossy(&log.stdout).trim(), "initial");
}

struct MockServer {
    base_url: String,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(self.base_url.trim_start_matches("http://"));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn start_mock_shelter_server() -> MockServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();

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
    let server_info = pb::ServerInfo {
        server_version: "mock/0.1".into(),
        api_versions: vec![1],
        capabilities: vec!["abort-record".into()],
        max_pack_size: 1 << 30,
        max_inline_pack_size: 8 << 20,
        object_formats: vec!["git".into()],
    }
    .encode_to_vec();
    let demo_info = pb::ProjectInfo {
        path: "alice/demo".into(),
        project_id: Bytes::from(vec![7; 16]),
        object_format: Some(git_format.clone()),
        default_bookmark: "main".into(),
        ..Default::default()
    }
    .encode_to_vec();
    let broken_info = pb::ProjectInfo {
        path: "alice/broken".into(),
        project_id: Bytes::from(vec![8; 16]),
        object_format: Some(git_format),
        default_bookmark: "main".into(),
        ..Default::default()
    }
    .encode_to_vec();
    let mut empty_fetch = pb::FetchResponseHeader {
        view: Some(pb::View::default()),
        partial: false,
    }
    .encode_length_delimited_to_vec();
    empty_fetch.extend_from_slice(&PackWriter::new().finish_to_vec().0);

    let handle = std::thread::spawn(move || {
        for stream in listener.incoming() {
            if stop_bg.load(Ordering::Relaxed) {
                break;
            }
            let Ok(mut stream) = stream else { break };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut req_buf = vec![0u8; 8192];
            let Ok(n) = stream.read(&mut req_buf) else {
                continue;
            };
            if n == 0 {
                continue;
            }
            let head = String::from_utf8_lossy(&req_buf[..n]);
            let first_line = head.lines().next().unwrap_or("");
            let mut parts = first_line.split_whitespace();
            let method = parts.next().unwrap_or("");
            let path = parts.next().unwrap_or("");
            let authorized = head
                .lines()
                .any(|line| line.eq_ignore_ascii_case(&format!("authorization: Bearer {TOKEN}")));
            let unauthorized = pb::Error {
                code: "unauthorized".into(),
                message: "authentication required".into(),
            }
            .encode_to_vec();

            let (status, ct, body): (&str, &str, &[u8]) = match (method, path) {
                _ if !authorized => ("401 Unauthorized", "application/x-protobuf", &unauthorized),
                ("GET", "/api/shelter/v1/info") => {
                    ("200 OK", "application/x-protobuf", &server_info)
                }
                ("GET", "/api/shelter/v1/projects/alice/demo") => {
                    ("200 OK", "application/x-protobuf", &demo_info)
                }
                ("GET", "/api/shelter/v1/projects/alice/broken") => {
                    ("200 OK", "application/x-protobuf", &broken_info)
                }
                ("POST", "/api/shelter/v1/projects/alice/demo/fetch") => {
                    ("200 OK", "application/x-shelter-fetch", &empty_fetch)
                }
                ("POST", "/api/shelter/v1/projects/alice/broken/fetch") => {
                    ("500 Internal Server Error", "text/plain", b"boom")
                }
                _ => ("404 Not Found", "text/plain", b"not found"),
            };
            let header = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(body);
        }
    });

    MockServer {
        base_url: format!("http://{addr}"),
        stop,
        handle: Some(handle),
    }
}

#[test]
fn clone_honors_git_colocate_setting_flags_and_cleanup() {
    let server = start_mock_shelter_server();
    let tmp = TempDir::new("clone");
    let default_cfg = tmp.path().join("default.toml");
    let false_cfg = tmp.path().join("false.toml");
    std::fs::write(&default_cfg, "").unwrap();
    std::fs::write(&false_cfg, "[git]\ncolocate = false\n").unwrap();

    let demo_url = format!("{}/alice/demo", server.base_url);
    let broken_url = format!("{}/alice/broken", server.base_url);

    // 1. Default (`git.colocate = true`): colocated clone, `.git/config` has no remotes,
    // `.jj/repo/shelter/remotes.toml` owns the Shelter remote.
    let out = run_shl(tmp.path(), &default_cfg, &["clone", &demo_url, "coloc"]);
    assert_ok(&out, "shl clone default");
    let coloc = tmp.path().join("coloc");
    assert!(coloc.join(".jj").is_dir());
    assert!(coloc.join(".git").is_dir());
    assert_eq!(
        std::fs::read_to_string(coloc.join(".jj/.gitignore")).unwrap(),
        "/*\n"
    );
    assert!(coloc.join(".jj/repo/shelter/remotes.toml").is_file());
    let git_remotes = run_git(&coloc, &["remote"]);
    assert_ok(&git_remotes, "git remote");
    assert!(git_remotes.stdout.is_empty());
    let git_status = run_git(&coloc, &["status", "--porcelain"]);
    assert_ok(&git_status, "git status");
    assert!(git_status.stdout.is_empty());

    // 2. `--no-colocate` overrides `git.colocate = true`.
    let out = run_shl(
        tmp.path(),
        &default_cfg,
        &["clone", "--no-colocate", &demo_url, "nocoloc"],
    );
    assert_ok(&out, "shl clone --no-colocate");
    assert!(!tmp.path().join("nocoloc/.git").exists());
    assert!(tmp.path().join("nocoloc/.jj/repo/store/git").is_dir());

    // 3. `git.colocate = false`: non-colocated by default.
    let out = run_shl(tmp.path(), &false_cfg, &["clone", &demo_url, "cfg-false"]);
    assert_ok(&out, "shl clone git.colocate=false");
    assert!(!tmp.path().join("cfg-false/.git").exists());

    // 4. `--colocate` overrides `git.colocate = false`.
    let out = run_shl(
        tmp.path(),
        &false_cfg,
        &["clone", "--colocate", &demo_url, "cfg-override"],
    );
    assert_ok(&out, "shl clone --colocate");
    assert!(tmp.path().join("cfg-override/.git").is_dir());
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("cfg-override/.jj/.gitignore")).unwrap(),
        "/*\n"
    );

    // 5. Failed colocated clone cleans up `.git`, `.jj`, and the created directory.
    let failed = run_shl(
        tmp.path(),
        &default_cfg,
        &["clone", &broken_url, "failed-coloc"],
    );
    assert!(!failed.status.success());
    assert!(
        !tmp.path().join("failed-coloc").exists(),
        "failed colocated clone left directory behind"
    );
}
