//! Adds `follows` of nested inputs to a `flake.nix`, and leaves the rest of the file as it is.
//!
//! The new line goes where a person would put it: into the attribute set of the input that it
//! overrides, or else after the last attribute with the longest common start
//! (`inputs.tool.url = …;`). [`add_follows`] then reads the inputs of the new file
//! ([`flake_lock::declarations`]) and fails unless they are the old ones with the added `follows`.

use std::ops::{ControlFlow, Range};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail, ensure};
use tree_sitter::{Node, ParseOptions, ParseState, Parser, Tree};

use crate::server::flake_lock::{self, Declarations};

/// Longest time that one parse of the file takes.
const PARSE_TIMEOUT: Duration = Duration::from_millis(250);

/// Longest `flake.nix` that is edited: each new line reads it again.
const MAX_EDITED: usize = 256 << 10;

/// An input of an input, by the names from the root, and the flake's own input that it follows.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Follow {
    pub path: Vec<String>,
    pub target: String,
}

impl Follow {
    /// The attribute path in `flake.nix`, e.g. `inputs.tool.inputs.nixpkgs.follows`.
    fn attributes(&self) -> Vec<&str> {
        let names = self.path.iter().flat_map(|name| ["inputs", name]);
        names.chain(["follows"]).collect()
    }
}

impl std::fmt::Display for Follow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", binding(&self.attributes(), &self.target))
    }
}

/// Whether Nix takes `name` as the name of an input that others can follow.
pub fn valid_name(name: &str) -> bool {
    name.starts_with(|first: char| first.is_ascii_alphabetic())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// The `flake.nix` in `text` with each of `follows`, whose names are all [`valid_name`]s.
pub fn add_follows(text: &str, follows: &[Follow]) -> anyhow::Result<String> {
    ensure!(
        text.len() <= MAX_EDITED,
        "flake.nix is larger than {MAX_EDITED} bytes"
    );
    let mut expected = flake_lock::declarations(text)?;
    let mut edited = text.to_owned();
    for follow in follows {
        ensure!(
            follow
                .path
                .iter()
                .chain([&follow.target])
                .all(|name| valid_name(name)),
            "{follow} has a name that Nix doesn't allow"
        );
        let (range, new) = edit(&edited, follow)?;
        edited.replace_range(range, &new);
        expect(&mut expected, follow);
    }
    let read = flake_lock::declarations(&edited).context("the edited flake.nix can't be read")?;
    ensure!(
        read == expected,
        "the inputs of this flake.nix are written in a way that can't be edited"
    );
    Ok(edited)
}

fn expect(inputs: &mut Declarations, follow: &Follow) {
    let Some((last, above)) = follow.path.split_last() else {
        return;
    };
    let mut inputs = inputs;
    for name in above {
        inputs = &mut inputs.entry(name.clone()).or_default().inputs;
    }
    let input = inputs.entry(last.clone()).or_default();
    input.follows = Some(vec![follow.target.clone()]);
}

/// `names = "target";`
fn binding(names: &[&str], target: &str) -> String {
    const KEYWORDS: [&str; 10] = [
        "assert", "else", "if", "in", "inherit", "let", "or", "rec", "then", "with",
    ];
    let names: Vec<String> = (names.iter())
        .map(|name| match KEYWORDS.contains(name) {
            true => format!("\"{name}\""),
            false => (*name).to_owned(),
        })
        .collect();
    format!("{} = \"{target}\";", names.join("."))
}

fn parse(text: &str) -> anyhow::Result<Tree> {
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_nix::LANGUAGE.into())?;
    let deadline = Instant::now() + PARSE_TIMEOUT;
    let mut stop = |_: &ParseState| match Instant::now() < deadline {
        true => ControlFlow::Continue(()),
        false => ControlFlow::Break(()),
    };
    let options = ParseOptions::new().progress_callback(&mut stop);
    let mut read = |offset: usize, _| text.as_bytes().get(offset..).unwrap_or_default();
    let tree = parser.parse_with_options(&mut read, None, Some(options));
    let tree = tree.context("flake.nix takes too long to parse")?;
    ensure!(
        !tree.root_node().has_error(),
        "flake.nix has a syntax error"
    );
    Ok(tree)
}

/// What to replace in `text`, and with what, to add `follow`.
fn edit(text: &str, follow: &Follow) -> anyhow::Result<(Range<usize>, String)> {
    let tree = parse(text)?;
    let top = tree.root_node().child_by_field_name("expression");
    let mut set = top
        .map(unparen)
        .filter(is_set)
        .context("flake.nix is no attribute set")?;
    let all = follow.attributes();
    let mut names = &all[..];
    'set: loop {
        let bindings = bindings(set, text);
        for (found, node) in &bindings {
            if names.starts_with(found) {
                let value = node.child_by_field_name("expression").map(unparen);
                let value = value.context("flake.nix has an attribute without a value")?;
                if found.len() == names.len() {
                    return Ok((value.byte_range(), format!("\"{}\"", follow.target)));
                }
                ensure!(is_set(&value), "flake.nix computes {}", found.join("."));
                names = &names[found.len()..];
                set = value;
                continue 'set;
            }
        }
        let shared = |found: &[&str]| {
            (found.iter().zip(names))
                .take_while(|(a, b)| a == b)
                .count()
        };
        // `max_by_key` gives the last one of the longest.
        let after = bindings.iter().max_by_key(|(found, _)| shared(found));
        let new = binding(names, &follow.target);
        let Some((_, after)) = after else {
            // `{ }`
            let start = set.start_byte() + text[set.byte_range()].find('{').unwrap_or(0) + 1;
            return Ok((start..start, format!(" {new}")));
        };
        return Ok(insert_after(text, after, &new));
    }
}

/// Where `new` goes after the binding `node`: on a line of its own if `node` has one.
fn insert_after(text: &str, node: &Node<'_>, new: &str) -> (Range<usize>, String) {
    let (start, end) = (node.start_byte(), node.end_byte());
    let line = text[..start].rfind('\n').map_or(0, |at| at + 1);
    let indent = &text[line..start];
    let rest = text[end..].find('\n').map(|at| end + at);
    if let Some(rest) = rest
        && indent.chars().all(char::is_whitespace)
    {
        let trailing = text[end..rest].trim();
        if trailing.is_empty() || trailing.starts_with('#') {
            return (rest..rest, format!("\n{indent}{new}"));
        }
    }
    (end..end, format!(" {new}"))
}

fn unparen(mut node: Node<'_>) -> Node<'_> {
    while node.kind() == "parenthesized_expression"
        && let Some(inner) = node.child_by_field_name("expression")
    {
        node = inner;
    }
    node
}

fn is_set(node: &Node<'_>) -> bool {
    matches!(node.kind(), "attrset_expression" | "rec_attrset_expression")
}

/// The bindings of the attribute set `set` with their names. It leaves out those with a computed
/// name, which `flake.nix` can't have where it matters.
fn bindings<'a>(set: Node<'a>, text: &'a str) -> Vec<(Vec<&'a str>, Node<'a>)> {
    let mut found = Vec::new();
    let mut cursor = set.walk();
    let sets: Vec<_> = set.named_children(&mut cursor).collect();
    for list in sets.into_iter().filter(|node| node.kind() == "binding_set") {
        let mut cursor = list.walk();
        for node in list.named_children(&mut cursor) {
            if node.kind() == "binding"
                && let Some(path) = node.child_by_field_name("attrpath")
                && let Ok(names) = names(path, text)
            {
                found.push((names, node));
            }
        }
    }
    found
}

fn names<'a>(path: Node<'a>, text: &'a str) -> anyhow::Result<Vec<&'a str>> {
    let mut cursor = path.walk();
    path.children_by_field_name("attr", &mut cursor)
        .map(|name| {
            let source = &text[name.byte_range()];
            match name.kind() {
                "identifier" => Ok(source),
                "string_expression" if !source.contains(['\\', '$']) => {
                    Ok(source.trim_matches('"'))
                }
                _ => bail!("a computed attribute name"),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn follow(path: &str, target: &str) -> Follow {
        Follow {
            path: path.split('/').map(str::to_owned).collect(),
            target: target.to_owned(),
        }
    }

    fn added(text: &str, path: &str) -> String {
        add_follows(text, &[follow(path, "nixpkgs")]).unwrap()
    }

    #[test]
    fn adds_follows_where_the_input_is() {
        // A set of the input, with a comment after its last attribute.
        let nix = r#"{
  description = "x"; # one
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs";
    tool = {
      url = "github:org/tool"; # pinned
    };
    # last
    other.url = "github:org/other"; # two
  };
  outputs = { self, nixpkgs, tool, other }: { };
}
"#;
        assert_eq!(
            added(nix, "tool/nixpkgs"),
            nix.replace(
                "# pinned\n",
                "# pinned\n      inputs.nixpkgs.follows = \"nixpkgs\";\n"
            )
        );
        assert_eq!(
            added(nix, "other/nixpkgs"),
            nix.replace(
                "# two\n",
                "# two\n    other.inputs.nixpkgs.follows = \"nixpkgs\";\n"
            )
        );
        // An override of a nested input goes beside the first one.
        let both = add_follows(
            nix,
            &[
                follow("tool/nixpkgs", "nixpkgs"),
                follow("tool/lib/nixpkgs", "nixpkgs"),
            ],
        )
        .unwrap();
        assert!(both.contains(
            "      inputs.nixpkgs.follows = \"nixpkgs\";\n      \
             inputs.lib.inputs.nixpkgs.follows = \"nixpkgs\";\n"
        ));
    }

    #[test]
    fn adds_follows_to_flat_and_one_line_files() {
        let flat = r#"{
  inputs.nixpkgs.url = "github:NixOS/nixpkgs";
  inputs.tool.url = "github:org/tool";

  outputs = { self, nixpkgs, tool }: { };
}
"#;
        assert_eq!(
            added(flat, "tool/nixpkgs"),
            flat.replace(
                "org/tool\";\n",
                "org/tool\";\n  inputs.tool.inputs.nixpkgs.follows = \"nixpkgs\";\n"
            )
        );
        let line = r#"{ inputs.tool = { url = "github:org/tool"; }; outputs = _: { }; }"#;
        assert_eq!(
            added(line, "tool/nixpkgs"),
            line.replace(
                "tool\"; }",
                "tool\"; inputs.nixpkgs.follows = \"nixpkgs\"; }"
            )
        );
        // An input that only `outputs` names has no attributes yet.
        let named = "{ outputs = { self, tool, nixpkgs }: { }; }";
        assert_eq!(
            added(named, "tool/nixpkgs"),
            "{ outputs = { self, tool, nixpkgs }: { }; \
             inputs.tool.inputs.nixpkgs.follows = \"nixpkgs\"; }"
        );
    }

    #[test]
    fn replaces_what_an_input_followed_and_refuses_what_it_cannot_read() {
        let nix = r#"{
  inputs.tool = { url = "github:org/tool"; inputs = { nixpkgs.follows = "old"; }; };
  outputs = _: { };
}"#;
        assert_eq!(
            added(nix, "tool/nixpkgs"),
            nix.replace("\"old\"", "\"nixpkgs\"")
        );

        let add = |text: &str| add_follows(text, &[follow("tool/nixpkgs", "nixpkgs")]);
        assert!(add("let x = 1; in { outputs = _: { }; }").is_err());
        assert!(add("{ inputs = import ./inputs.nix; outputs = _: { }; }").is_err());
        assert!(add("{ inputs.tool.url = ").is_err());
        let bad = Follow {
            path: vec!["a\"b".into(), "c".into()],
            target: "nixpkgs".into(),
        };
        assert!(add_follows("{ outputs = _: { }; }", &[bad]).is_err());
    }
}
