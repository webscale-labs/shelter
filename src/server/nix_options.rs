//! Static NixOS / Home-Manager module option extractor using `tree-sitter-nix`.
//!
//! Scans `.nix` files in a commit without evaluating any Nix code, finding `mkOption { ... }`
//! and `mkEnableOption "..."` declarations along with their enclosing `options.*` attribute path,
//! type, default, example, description, file path, and 1-based line number.

use std::ops::ControlFlow;
use std::time::{Duration, Instant};

use jj_lib::backend::{CommitId, TreeValue};
use jj_lib::repo::Repo as _;
use treat::extract::Extract;
use tree_sitter::{Node, ParseOptions, ParseState, Parser};

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::error::{ApiError, ApiResult};
use crate::server::reads::full_commit_id;
use crate::server::repo::backend::ShelterBackend;
use crate::server::repo::files;
use crate::server::repo::job;

const MAX_NIX_FILES: usize = 64;
const MAX_NIX_FILE_BYTES: u64 = 256 << 10;
const MAX_OPTIONS: usize = 500;
const PARSE_TIMEOUT: Duration = Duration::from_millis(250);
const MAX_WALK_DEPTH: usize = 128;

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
) -> ApiResult<Vec<NixModuleOption>> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let snapshot = state.registry.snapshot(&project_path).await?;
    let id = full_commit_id(&commit, snapshot.repo().store().commit_id_length())?;
    scan_commit_options(&snapshot, id).await
}

async fn scan_commit_options(
    snapshot: &crate::server::repo::snapshot::Snapshot,
    id: CommitId,
) -> ApiResult<Vec<NixModuleOption>> {
    snapshot
        .with_repo(move |repo| {
            let store = repo.store();
            let commit = store
                .get_commit(&id)
                .map_err(|e| ApiError::internal(format!("read commit: {e}")))?;
            let backend = ShelterBackend::of(store);
            let mut options = Vec::new();
            let mut scanned_files = 0usize;

            for (repo_path, value) in commit.tree().entries() {
                job::check()?;
                let rel = repo_path.as_internal_file_string();
                if !rel.ends_with(".nix") || rel.starts_with(".tack/") || rel.contains("/.tack/") {
                    continue;
                }
                let Ok(value) = value else { continue };
                let Some(Some(TreeValue::File { id: file_id, .. })) = value.as_resolved() else {
                    continue;
                };
                if scanned_files >= MAX_NIX_FILES || options.len() >= MAX_OPTIONS {
                    break;
                }
                let size = pollster::block_on(backend.file_size(file_id)).unwrap_or(u64::MAX);
                if size > MAX_NIX_FILE_BYTES {
                    continue;
                }
                let Ok(bytes) = pollster::block_on(backend.read_file_bytes(file_id)) else {
                    continue;
                };
                let Some(text) = files::text(&bytes) else {
                    continue;
                };
                scanned_files += 1;
                extract_options_from_nix(rel, text, MAX_OPTIONS - options.len(), &mut options);
            }

            options.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.file.cmp(&b.file)));
            Ok::<_, ApiError>(options)
        })
        .await?
}

/// Extracts `mkOption` and `mkEnableOption` bindings from one `.nix` file into `out`.
pub fn extract_options_from_nix(
    file: &str,
    source: &str,
    limit: usize,
    out: &mut Vec<NixModuleOption>,
) {
    if limit == 0 || (!source.contains("mkOption") && !source.contains("mkEnableOption")) {
        return;
    }
    let mut parser = Parser::new();
    let lang: tree_sitter::Language = tree_sitter_nix::LANGUAGE.into();
    if parser.set_language(&lang).is_err() {
        return;
    }
    let deadline = Instant::now() + PARSE_TIMEOUT;
    let mut cb = |_: &ParseState| {
        if Instant::now() >= deadline {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };
    let options = ParseOptions::new().progress_callback(&mut cb);
    let bytes = source.as_bytes();
    let Some(tree) = parser.parse_with_options(
        &mut |offset, _| bytes.get(offset..).unwrap_or(&[]),
        None,
        Some(options),
    ) else {
        return;
    };

    let mut stack: Vec<(Node<'_>, Vec<String>, usize)> = vec![(tree.root_node(), Vec::new(), 0)];
    let mut added = 0usize;

    while let Some((node, prefix, depth)) = stack.pop() {
        if added >= limit || depth > MAX_WALK_DEPTH {
            continue;
        }
        if node.kind() == "binding"
            && let Some(attrpath) = node.child_by_field_name("attrpath")
            && let Some(expr) = node.child_by_field_name("expression")
        {
            let attr_text = node_text(attrpath, source).trim();
            let mut next_prefix = prefix.clone();
            if !attr_text.is_empty() {
                for seg in attr_text.split('.') {
                    let clean = seg.trim().trim_matches('"');
                    if !clean.is_empty() {
                        next_prefix.push(clean.to_owned());
                    }
                }
            }

            if let Some(opt) = parse_mk_option_call(expr, &next_prefix, file, node, source) {
                out.push(opt);
                added += 1;
                continue;
            }

            // Descend into attrsets/functions/lets carrying the accumulated option path.
            let mut cursor = expr.walk();
            let children: Vec<Node<'_>> = expr.named_children(&mut cursor).collect();
            for child in children.into_iter().rev() {
                stack.push((child, next_prefix.clone(), depth + 1));
            }
            continue;
        }

        let mut cursor = node.walk();
        let children: Vec<Node<'_>> = node.named_children(&mut cursor).collect();
        for child in children.into_iter().rev() {
            stack.push((child, prefix.clone(), depth + 1));
        }
    }
}

fn parse_mk_option_call(
    expr: Node<'_>,
    full_prefix: &[String],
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

    let path = normalize_option_path(full_prefix);
    if path.is_empty() {
        return None;
    }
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

fn normalize_option_path(prefix: &[String]) -> String {
    // Strip leading `options.` wrapper so `options.services.foo.enable` displays as `services.foo.enable`.
    if let Some(pos) = prefix.iter().rposition(|seg| seg == "options") {
        let rest = &prefix[pos + 1..];
        if !rest.is_empty() {
            return rest.join(".");
        }
    }
    prefix.join(".")
}

fn node_text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    node.utf8_text(source.as_bytes()).unwrap_or("")
}

fn compact_expr(node: Node<'_>, source: &str, max_len: usize) -> String {
    let raw = node_text(node, source);
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.len() <= max_len {
        collapsed
    } else {
        let mut end = max_len.saturating_sub(3);
        while end > 0 && !collapsed.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &collapsed[..end])
    }
}

fn unquote_nix_string(node: Node<'_>, source: &str) -> Option<String> {
    let raw = node_text(node, source).trim();
    if let Some(inner) = raw.strip_prefix("''").and_then(|s| s.strip_suffix("''")) {
        let clean = inner.split_whitespace().collect::<Vec<_>>().join(" ");
        return (!clean.is_empty()).then_some(clean);
    }
    if let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let clean = inner
            .replace("\\n", " ")
            .replace("\\\"", "\"")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        return (!clean.is_empty()).then_some(clean);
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
        let mut out = Vec::new();
        extract_options_from_nix("nix/runner-module.nix", nix, 50, &mut out);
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
