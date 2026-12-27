//! Static NixOS / Home-Manager module option extractor using `tree-sitter-nix`.
//!
//! Scans `.nix` files in a commit without evaluating any Nix code, finding `mkOption { ... }`
//! and `mkEnableOption "..."` declarations along with their enclosing `options.*` attribute path,
//! type, default, example, description, file path, and 1-based line number.
//!
//! The parser runs in a process of [`parse_worker`](crate::server::parse_worker), as a hostile file
//! can crash or stall it.

use std::sync::Arc;
use std::time::{Duration, Instant};

use jj_lib::backend::{CommitId, TreeValue};
use jj_lib::repo::Repo as _;
use jj_lib::store::Store;
use treat::extract::Extract;
use tree_sitter::{Node, Parser};

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::error::ApiResult;
use crate::server::parse_worker::{Failure, Worker};
use crate::server::reads::published_commit_id;
use crate::server::repo::backend::ShelterBackend;
use crate::server::repo::files;
use crate::server::repo::jj_repo::backend_err;
use crate::server::repo::job;
use crate::server::typeid::UserId;

const MAX_NIX_FILES: usize = 64;
const MAX_NIX_FILE_BYTES: u64 = 256 << 10;
const MAX_OPTIONS: usize = 500;
/// Longest time for the files of one commit together. Those after it are left out.
const SCAN_TIME: Duration = Duration::from_secs(5);
const MAX_WALK_DEPTH: usize = 128;
/// Longest option path, in names and in bytes. Nothing below a longer one is an option.
const MAX_PATH_NAMES: usize = 64;
const MAX_PATH_BYTES: usize = 1024;
/// Longest description, in bytes; the rest is cut off.
const MAX_DESCRIPTION: usize = 4096;

/// The options that the `.nix` files of a commit declare.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NixModuleOptions {
    pub options: Vec<NixModuleOption>,
    /// Files that may declare more, but are too large, or can't be parsed within the limits.
    pub unread: Vec<String>,
    /// There are more than [`MAX_NIX_FILES`] files or [`MAX_OPTIONS`] options, and the rest is in
    /// neither list.
    pub truncated: bool,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NixModuleOption {
    /// Option path such as `services.shelter-runner.enable`.
    pub path: String,
    /// Repo-relative path to the defining `.nix` file.
    pub file: String,
    /// 1-based line number in `file`.
    pub line: i64,
    pub option_type: Option<String>,
    pub default_value: Option<String>,
    pub example: Option<String>,
    pub description: Option<String>,
}

/// Lists statically discovered `mkOption` and `mkEnableOption` declarations across `.nix` files at
/// `commit` (no Nix evaluation).
#[treat::rpc(browser)]
pub async fn nix_module_options(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    commit: String,
) -> ApiResult<NixModuleOptions> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let snapshot = state.registry.snapshot(&project_path).await?;
    let id = published_commit_id(&commit, &snapshot)?;
    scan_commit_options(&snapshot, id, Some(&viewer.user().id)).await
}

pub(crate) async fn scan_commit_options(
    snapshot: &crate::server::repo::snapshot::Snapshot,
    id: CommitId,
    caller: Option<&UserId>,
) -> ApiResult<NixModuleOptions> {
    let store = snapshot.repo().store().clone();
    let Sources {
        texts,
        too_large: mut unread,
        mut truncated,
    } = job::run(snapshot.project(), Some(SCAN_TIME), move || {
        read_sources(&store, &id)
    })
    .await?;
    let deadline = Instant::now() + SCAN_TIME;
    let mut worker = Worker::new(snapshot.project().id, caller);
    let mut options = Vec::new();
    for (file, source) in texts {
        if options.len() > MAX_OPTIONS {
            break;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            unread.push(file);
            continue;
        }
        // One more tells whether there are more.
        let limit = MAX_OPTIONS + 1 - options.len();
        match worker.nix_options(&file, &source, limit, left).await {
            Ok((found, too_deep)) => {
                options.extend(found);
                truncated |= too_deep;
            }
            Err(Failure::Crashed | Failure::Time) => unread.push(file),
            Err(failure) => return Err(failure.into()),
        }
    }
    truncated |= options.len() > MAX_OPTIONS;
    options.truncate(MAX_OPTIONS);
    options.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.file.cmp(&b.file)));
    Ok(NixModuleOptions {
        options,
        unread,
        truncated,
    })
}

/// The first `.nix` files of a commit.
#[derive(Default)]
struct Sources {
    /// The path and text of those that may declare options.
    texts: Vec<(String, String)>,
    /// The paths of those that are too large.
    too_large: Vec<String>,
    /// The commit has more files.
    truncated: bool,
}

fn read_sources(store: &Arc<Store>, id: &CommitId) -> ApiResult<Sources> {
    let commit = store.get_commit(id).map_err(backend_err)?;
    let backend = ShelterBackend::of(store);
    let mut sources = Sources::default();
    let mut scanned = 0;
    for (repo_path, value) in commit.tree().entries() {
        job::check()?;
        let rel = repo_path.as_internal_file_string();
        if !rel.ends_with(".nix") || rel.starts_with(".tack/") || rel.contains("/.tack/") {
            continue;
        }
        let value = value.map_err(backend_err)?;
        let Some(Some(TreeValue::File { id: file_id, .. })) = value.as_resolved() else {
            continue;
        };
        if scanned >= MAX_NIX_FILES {
            sources.truncated = true;
            break;
        }
        let size = pollster::block_on(backend.file_size(file_id)).map_err(backend_err)?;
        if size > MAX_NIX_FILE_BYTES {
            sources.too_large.push(rel.to_owned());
            continue;
        }
        let bytes = pollster::block_on(backend.read_file_bytes(file_id)).map_err(backend_err)?;
        let Some(text) = files::text(&bytes) else {
            continue;
        };
        scanned += 1;
        if text.contains("mkOption") || text.contains("mkEnableOption") {
            sources.texts.push((rel.to_owned(), text.to_owned()));
        }
    }
    Ok(sources)
}

/// The option paths of a file, each as its last name and the path above it, so that all nodes
/// below a binding share one.
struct Paths<'a> {
    names: Vec<(usize, &'a str)>,
}

/// A path of [`Paths`].
#[derive(Clone, Copy, Default)]
struct OptionPath {
    /// Its last name is `names[last - 1]`; 0 for the empty path.
    last: usize,
    len: usize,
    bytes: usize,
}

impl<'a> Paths<'a> {
    /// `path` with the names of the attribute path `text` after it; `None` if it gets too long.
    fn extend(&mut self, mut path: OptionPath, text: &'a str) -> Option<OptionPath> {
        for name in text.split('.') {
            let name = name.trim().trim_matches('"');
            if name.is_empty() {
                continue;
            }
            path.len += 1;
            path.bytes += name.len() + 1;
            if path.len > MAX_PATH_NAMES || path.bytes > MAX_PATH_BYTES {
                return None;
            }
            self.names.push((path.last, name));
            path.last = self.names.len();
        }
        Some(path)
    }

    /// `path` as text, without what leads to the `options` of the module, so that
    /// `options.services.foo.enable` shows as `services.foo.enable`.
    fn text(&self, path: OptionPath) -> String {
        let mut names = Vec::with_capacity(path.len);
        let mut last = path.last;
        while last > 0 {
            let (above, name) = self.names[last - 1];
            if name == "options" && !names.is_empty() {
                break;
            }
            names.push(name);
            last = above;
        }
        names.reverse();
        names.join(".")
    }
}

/// The first `limit` `mkOption` and `mkEnableOption` bindings of one `.nix` file, and whether it is
/// nested too deeply to find all of them.
pub fn extract_options_from_nix(
    file: &str,
    source: &str,
    limit: usize,
) -> (Vec<NixModuleOption>, bool) {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_nix::LANGUAGE.into())
        .expect("the grammar has the version of the parser");
    let tree = parser
        .parse(source, None)
        .expect("nothing stops the parser");
    let mut out = Vec::new();
    let mut too_deep = false;
    let mut paths = Paths { names: Vec::new() };
    let mut stack = vec![(tree.root_node(), OptionPath::default(), 0usize)];
    while let Some((mut node, mut path, depth)) = stack.pop() {
        if out.len() >= limit {
            break;
        }
        if depth > MAX_WALK_DEPTH {
            too_deep = true;
            continue;
        }
        if node.kind() == "binding"
            && let Some(attrpath) = node.child_by_field_name("attrpath")
            && let Some(expr) = node.child_by_field_name("expression")
        {
            let Some(longer) = paths.extend(path, node_text(attrpath, source)) else {
                continue;
            };
            if let Some(option) =
                parse_mk_option_call(expr, &paths.text(longer), file, node, source)
            {
                out.push(option);
                continue;
            }
            // On into attribute sets, functions and lets, with the option path so far.
            (node, path) = (expr, longer);
        }
        let first = stack.len();
        let mut cursor = node.walk();
        let children = node.named_children(&mut cursor);
        stack.extend(children.map(|child| (child, path, depth + 1)));
        stack[first..].reverse();
    }
    (out, too_deep)
}

fn parse_mk_option_call(
    expr: Node<'_>,
    path: &str,
    file: &str,
    binding_node: Node<'_>,
    source: &str,
) -> Option<NixModuleOption> {
    if expr.kind() != "apply_expression" {
        return None;
    }
    let func = expr.child_by_field_name("function")?;
    let arg = expr.child_by_field_name("argument")?;
    let func_name = node_text(func, source).trim();
    let is_enable = func_name == "mkEnableOption" || func_name.ends_with(".mkEnableOption");
    let is_option = func_name == "mkOption" || func_name.ends_with(".mkOption");
    if !is_enable && !is_option {
        return None;
    }

    if path.is_empty() {
        return None;
    }
    let path = path.to_owned();
    let line = i64::try_from(binding_node.start_position().row + 1).unwrap_or(1);

    if is_enable {
        let desc = unquote_nix_string(arg, source).map(|what| format!("Whether to enable {what}."));
        return Some(NixModuleOption {
            path,
            file: file.to_owned(),
            line,
            option_type: Some("bool".to_owned()),
            default_value: Some("false".to_owned()),
            example: Some("true".to_owned()),
            description: desc,
        });
    }

    if !matches!(arg.kind(), "attrset_expression" | "rec_attrset_expression") {
        return Some(NixModuleOption {
            path,
            file: file.to_owned(),
            line,
            option_type: None,
            default_value: None,
            example: None,
            description: None,
        });
    }

    let mut option_type = None;
    let mut default_value = None;
    let mut example = None;
    let mut description = None;

    let mut cursor = arg.walk();
    for child in arg.named_children(&mut cursor) {
        let mut binding_cursor = child.walk();
        let bindings: Vec<Node<'_>> = if child.kind() == "binding_set" {
            child.named_children(&mut binding_cursor).collect()
        } else {
            vec![child]
        };
        for b in bindings {
            if b.kind() != "binding" {
                continue;
            }
            let Some(k) = b.child_by_field_name("attrpath") else {
                continue;
            };
            let Some(v) = b.child_by_field_name("expression") else {
                continue;
            };
            match node_text(k, source).trim() {
                "type" => option_type = Some(compact_expr(v, source, 120)),
                "default" => default_value = Some(compact_expr(v, source, 120)),
                "example" => example = Some(compact_expr(v, source, 160)),
                "description" => {
                    description = unquote_nix_string(v, source)
                        .or_else(|| Some(compact_expr(v, source, 240)));
                }
                _ => {}
            }
        }
    }

    Some(NixModuleOption {
        path,
        file: file.to_owned(),
        line,
        option_type,
        default_value,
        example,
        description,
    })
}

fn node_text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    node.utf8_text(source.as_bytes()).unwrap_or("")
}

fn compact_expr(node: Node<'_>, source: &str, max_len: usize) -> String {
    let raw = node_text(node, source);
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    shorten(collapsed, max_len)
}

fn shorten(mut text: String, max_len: usize) -> String {
    if text.len() > max_len {
        text.truncate(text.floor_char_boundary(max_len.saturating_sub(3)));
        text.push_str("...");
    }
    text
}

fn unquote_nix_string(node: Node<'_>, source: &str) -> Option<String> {
    let raw = node_text(node, source).trim();
    if let Some(inner) = raw.strip_prefix("''").and_then(|s| s.strip_suffix("''")) {
        let clean = inner.split_whitespace().collect::<Vec<_>>().join(" ");
        return (!clean.is_empty()).then(|| shorten(clean, MAX_DESCRIPTION));
    }
    if let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let clean = inner
            .replace("\\n", " ")
            .replace("\\\"", "\"")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        return (!clean.is_empty()).then(|| shorten(clean, MAX_DESCRIPTION));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_mk_option_and_mk_enable_option_declarations() {
        let nix = r#"
{ lib, ... }:
{
  options.services.shelter-runner = {
    enable = lib.mkEnableOption "Shelter remote CI runner";
    concurrency = lib.mkOption {
      type = lib.types.ints.positive;
      default = 1;
      example = 4;
      description = ''
        Maximum concurrent Playpen VMs on this runner.
      '';
    };
  };
}
"#;
        let (out, _) = extract_options_from_nix("nix/runner-module.nix", nix, 50);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].path, "services.shelter-runner.enable");
        assert_eq!(out[0].option_type.as_deref(), Some("bool"));
        assert_eq!(out[0].default_value.as_deref(), Some("false"));
        assert_eq!(
            out[0].description.as_deref(),
            Some("Whether to enable Shelter remote CI runner.")
        );
        assert_eq!(out[0].line, 5);

        assert_eq!(out[1].path, "services.shelter-runner.concurrency");
        assert_eq!(
            out[1].option_type.as_deref(),
            Some("lib.types.ints.positive")
        );
        assert_eq!(out[1].default_value.as_deref(), Some("1"));
        assert_eq!(out[1].example.as_deref(), Some("4"));
        assert_eq!(
            out[1].description.as_deref(),
            Some("Maximum concurrent Playpen VMs on this runner.")
        );
        assert_eq!(out[1].line, 6);
    }
}
