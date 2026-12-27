//! The outline of a source file for the Code page's Symbols tab: its declarations, in file
//! order, with 1-based line numbers.
//!
//! Supported languages are parsed into syntax trees via `tree-sitter` (MIT/Apache-2.0 grammars)
//! or `pulldown-cmark` for Markdown. A file can crash a grammar's C code, make it take gigabytes, or
//! stall it, and nothing in the process can stop that. So the server never calls [`outline`] itself:
//! it asks a process of [`parse_worker`](crate::server::parse_worker).
//!
//! Lines are counted as the code view counts them: by `\n`, the first line is 1.

use pulldown_cmark::{Event, Parser as MarkdownParser, Tag, TagEnd};
use tree_sitter::{Node, Parser, Tree};

/// Maximum CST nesting depth traversed iteratively.
const MAX_WALK_DEPTH: usize = 256;
/// Maximum CST nodes visited in one file outline.
const MAX_VISITED_NODES: usize = 250_000;
/// Longest name, in bytes. Declarations in each other can all have most of the file as their name.
const MAX_NAME: usize = 512;

/// What a symbol declares.
#[treat::schema(module = "reads", rename = "SymbolKind", rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Module,
    Struct,
    Class,
    Enum,
    Trait,
    Interface,
    Type,
    Impl,
    Fn,
    Const,
}

/// One declaration.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Symbol {
    pub name: String,
    pub kind: Kind,
    /// 1-based.
    pub line: usize,
}

/// The languages with a syntax-tree outline extractor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Language {
    Rust,
    TypeScript,
    JavaScript,
    Python,
    Go,
    Nix,
    C,
    Cpp,
    Bash,
    Zig,
    Java,
    CSharp,
    Ruby,
    Lua,
    Elixir,
    Toml,
    Markdown,
}

impl Language {
    /// The language of the file `path`, by its extension.
    pub fn of(path: &str) -> Option<Self> {
        let name = path.rsplit('/').next().unwrap_or(path);
        let (_, extension) = name.rsplit_once('.')?;
        Some(match extension.to_ascii_lowercase().as_str() {
            "rs" => Self::Rust,
            "ts" | "tsx" | "mts" | "cts" => Self::TypeScript,
            "js" | "jsx" | "mjs" | "cjs" => Self::JavaScript,
            "py" | "pyi" => Self::Python,
            "go" => Self::Go,
            "nix" => Self::Nix,
            "c" | "h" => Self::C,
            "cc" | "cpp" | "cxx" | "hh" | "hpp" | "hxx" => Self::Cpp,
            "sh" | "bash" | "zsh" => Self::Bash,
            "zig" => Self::Zig,
            "java" => Self::Java,
            "cs" => Self::CSharp,
            "rb" => Self::Ruby,
            "lua" => Self::Lua,
            "ex" | "exs" => Self::Elixir,
            "toml" => Self::Toml,
            "md" | "markdown" | "mdx" => Self::Markdown,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Rust => "Rust",
            Self::TypeScript => "TypeScript",
            Self::JavaScript => "JavaScript",
            Self::Python => "Python",
            Self::Go => "Go",
            Self::Nix => "Nix",
            Self::C => "C",
            Self::Cpp => "C++",
            Self::Bash => "Shell",
            Self::Zig => "Zig",
            Self::Java => "Java",
            Self::CSharp => "C#",
            Self::Ruby => "Ruby",
            Self::Lua => "Lua",
            Self::Elixir => "Elixir",
            Self::Toml => "TOML",
            Self::Markdown => "Markdown",
        }
    }

    fn ts_language(self) -> Option<tree_sitter::Language> {
        Some(match self {
            Self::Rust => tree_sitter_rust::LANGUAGE.into(),
            // TSX is a strict superset of TypeScript for declaration outlines and also parses JSX.
            Self::TypeScript => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Self::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
            Self::Python => tree_sitter_python::LANGUAGE.into(),
            Self::Go => tree_sitter_go::LANGUAGE.into(),
            Self::Nix => tree_sitter_nix::LANGUAGE.into(),
            Self::C => tree_sitter_c::LANGUAGE.into(),
            Self::Cpp => tree_sitter_cpp::LANGUAGE.into(),
            Self::Bash => tree_sitter_bash::LANGUAGE.into(),
            Self::Zig => tree_sitter_zig::LANGUAGE.into(),
            Self::Java => tree_sitter_java::LANGUAGE.into(),
            Self::CSharp => tree_sitter_c_sharp::LANGUAGE.into(),
            Self::Ruby => tree_sitter_ruby::LANGUAGE.into(),
            Self::Lua => tree_sitter_lua::LANGUAGE.into(),
            Self::Elixir => tree_sitter_elixir::LANGUAGE.into(),
            Self::Toml => tree_sitter_toml_ng::LANGUAGE.into(),
            Self::Markdown => return None,
        })
    }
}

/// The declarations of `text` in `language`, at most `max` of them; `true` when there may be more.
pub fn outline(language: Language, text: &str, max: usize) -> (Vec<Symbol>, bool) {
    if language == Language::Markdown {
        return markdown_outline(text, max);
    }
    let mut parser = Parser::new();
    let tree = language
        .ts_language()
        .filter(|grammar| parser.set_language(grammar).is_ok())
        .and_then(|_| parser.parse(text, None))
        .expect("each other language has a grammar of this version, and nothing stops the parser");
    walk_tree(language, &tree, text, max)
}

struct Collector {
    symbols: Vec<Symbol>,
    max: usize,
    truncated: bool,
}

impl Collector {
    fn new(max: usize) -> Self {
        Self {
            symbols: Vec::new(),
            max,
            truncated: false,
        }
    }

    fn push(&mut self, kind: Kind, name: String, line: usize) {
        let mut name = name.trim().to_owned();
        if name.is_empty() {
            return;
        }
        if self.symbols.len() >= self.max {
            self.truncated = true;
            return;
        }
        if name.len() > MAX_NAME {
            name.truncate(name.floor_char_boundary(MAX_NAME));
            name.push('…');
        }
        self.symbols.push(Symbol { name, kind, line });
    }
}

/// Where a node is. To find a parent, tree-sitter searches from the root, so the walk brings along
/// what is asked of the nodes above.
#[derive(Clone, Copy, Default)]
struct Place<'a> {
    depth: usize,
    /// The kinds of the parent and of its parent.
    parent: &'a str,
    grandparent: &'a str,
    /// Nix attribute sets above.
    attrsets: usize,
}

impl<'a> Place<'a> {
    /// The place of the children of `node`, which is here.
    fn below(self, node: Node<'a>) -> Self {
        let parent = node.kind();
        let attrset = matches!(parent, "attrset_expression" | "rec_attrset_expression");
        Self {
            depth: self.depth + 1,
            parent,
            grandparent: self.parent,
            attrsets: self.attrsets + usize::from(attrset),
        }
    }
}

fn walk_tree(language: Language, tree: &Tree, source: &str, max: usize) -> (Vec<Symbol>, bool) {
    let mut out = Collector::new(max);
    let mut stack = vec![(tree.root_node(), Place::default())];
    let mut visited = 0usize;

    while let Some((node, place)) = stack.pop() {
        if visited >= MAX_VISITED_NODES {
            out.truncated = true;
        }
        if out.truncated {
            break;
        }
        visited += 1;
        let descend = extract_node(language, node, place, source, &mut out);
        if !descend || place.depth >= MAX_WALK_DEPTH {
            continue;
        }
        let below = place.below(node);
        let first = stack.len();
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor).map(|child| (child, below)));
        stack[first..].reverse();
    }

    (out.symbols, out.truncated)
}

fn node_text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    node.utf8_text(source.as_bytes()).unwrap_or("")
}

fn line_of(node: Node<'_>) -> usize {
    node.start_position().row + 1
}

fn field_text<'a>(node: Node<'_>, field: &str, source: &'a str) -> Option<&'a str> {
    let child = node.child_by_field_name(field)?;
    let text = node_text(child, source).trim();
    (!text.is_empty()).then_some(text)
}

fn first_child_of_kind<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .find(|child| child.kind() == kind)
}

/// Visits `node`, emitting any declared symbols into `out`. Returns `true` to descend into
/// `node`'s children.
fn extract_node(
    language: Language,
    node: Node<'_>,
    place: Place<'_>,
    source: &str,
    out: &mut Collector,
) -> bool {
    match language {
        Language::Rust => extract_rust(node, source, out),
        Language::TypeScript | Language::JavaScript => extract_script(node, place, source, out),
        Language::Python => extract_python(node, source, out),
        Language::Go => extract_go(node, place, source, out),
        Language::Nix => extract_nix(node, place, source, out),
        Language::C | Language::Cpp => extract_c_family(node, source, out),
        Language::Bash => extract_bash(node, source, out),
        Language::Zig => extract_zig(node, place, source, out),
        Language::Java => extract_java(node, source, out),
        Language::CSharp => extract_csharp(node, source, out),
        Language::Ruby => extract_ruby(node, source, out),
        Language::Lua => extract_lua(node, source, out),
        Language::Elixir => extract_elixir(node, source, out),
        Language::Toml => extract_toml(node, source, out),
        Language::Markdown => false,
    }
}

fn extract_rust(node: Node<'_>, source: &str, out: &mut Collector) -> bool {
    match node.kind() {
        "struct_item" | "union_item" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Struct, clean_rust_ident(name), line_of(node));
            }
            false
        }
        "enum_item" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Enum, clean_rust_ident(name), line_of(node));
            }
            false
        }
        "trait_item" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Trait, clean_rust_ident(name), line_of(node));
            }
            true
        }
        "mod_item" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Module, clean_rust_ident(name), line_of(node));
            }
            true
        }
        "type_item" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Type, clean_rust_ident(name), line_of(node));
            }
            false
        }
        "const_item" | "static_item" => {
            if let Some(name) = field_text(node, "name", source) {
                let clean = clean_rust_ident(name);
                if clean != "_" {
                    out.push(Kind::Const, clean, line_of(node));
                }
            }
            false
        }
        "function_item" | "function_signature_item" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Fn, clean_rust_ident(name), line_of(node));
            }
            false
        }
        "macro_definition" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Fn, clean_rust_ident(name), line_of(node));
            }
            false
        }
        "impl_item" => {
            if let Some(ty) = field_text(node, "type", source) {
                let label = match field_text(node, "trait", source) {
                    Some(tr) => format!("{tr} for {ty}"),
                    None => ty.to_owned(),
                };
                out.push(Kind::Impl, label, line_of(node));
            }
            true
        }
        "block" => false,
        _ => true,
    }
}

fn clean_rust_ident(name: &str) -> String {
    name.strip_prefix("r#").unwrap_or(name).to_owned()
}

fn extract_script(node: Node<'_>, place: Place<'_>, source: &str, out: &mut Collector) -> bool {
    match node.kind() {
        "function_declaration" | "generator_function_declaration" | "function_signature" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Fn, name.to_owned(), line_of(node));
            }
            false
        }
        "method_definition" | "method_signature" | "abstract_method_signature" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Fn, name.to_owned(), line_of(node));
            }
            false
        }
        "class_declaration" | "abstract_class_declaration" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Class, name.to_owned(), line_of(node));
            }
            true
        }
        "interface_declaration" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Interface, name.to_owned(), line_of(node));
            }
            false
        }
        "type_alias_declaration" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Type, name.to_owned(), line_of(node));
            }
            false
        }
        "enum_declaration" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Enum, name.to_owned(), line_of(node));
            }
            false
        }
        "internal_module" | "module" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Module, name.to_owned(), line_of(node));
            }
            true
        }
        "lexical_declaration" | "variable_declaration" => {
            let is_top_level = place.parent == "program"
                || (place.parent == "export_statement" && place.grandparent == "program");
            if is_top_level {
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    if child.kind() != "variable_declarator" {
                        continue;
                    }
                    let Some(name_node) = child.child_by_field_name("name") else {
                        continue;
                    };
                    if name_node.kind() != "identifier" {
                        continue;
                    }
                    let name = node_text(name_node, source);
                    let is_fn = child.child_by_field_name("value").is_some_and(|val| {
                        matches!(
                            val.kind(),
                            "arrow_function" | "function_expression" | "generator_function"
                        )
                    });
                    out.push(
                        if is_fn { Kind::Fn } else { Kind::Const },
                        name.to_owned(),
                        line_of(child),
                    );
                }
            }
            false
        }
        "statement_block" => false,
        _ => true,
    }
}

fn extract_python(node: Node<'_>, source: &str, out: &mut Collector) -> bool {
    match node.kind() {
        "class_definition" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Class, name.to_owned(), line_of(node));
            }
            true
        }
        "function_definition" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Fn, name.to_owned(), line_of(node));
            }
            false
        }
        _ => true,
    }
}

fn extract_go(node: Node<'_>, place: Place<'_>, source: &str, out: &mut Collector) -> bool {
    match node.kind() {
        "function_declaration" | "method_declaration" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Fn, name.to_owned(), line_of(node));
            }
            false
        }
        "type_spec" | "type_alias" => {
            if let Some(name) = field_text(node, "name", source) {
                let kind = match node.child_by_field_name("type").map(|t| t.kind()) {
                    Some("struct_type") => Kind::Struct,
                    Some("interface_type") => Kind::Interface,
                    _ => Kind::Type,
                };
                out.push(kind, name.to_owned(), line_of(node));
            }
            false
        }
        "const_declaration" | "var_declaration" => {
            if place.parent == "source_file" {
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    if !matches!(child.kind(), "const_spec" | "var_spec") {
                        continue;
                    }
                    let mut spec_cursor = child.walk();
                    for name_node in child.children_by_field_name("name", &mut spec_cursor) {
                        let name = node_text(name_node, source);
                        if !name.is_empty() && name != "_" {
                            out.push(Kind::Const, name.to_owned(), line_of(name_node));
                        }
                    }
                }
            }
            false
        }
        "block" => false,
        _ => true,
    }
}

fn extract_nix(node: Node<'_>, place: Place<'_>, source: &str, out: &mut Collector) -> bool {
    if node.kind() != "binding" {
        return true;
    }
    // Emit top-level let bindings and shallow attrset bindings (depth <= 2 attrsets), skipping
    // deeply nested option/package trees so large Nix files stay readable.
    if place.attrsets > 2 {
        return false;
    }
    let Some(attrpath) = node.child_by_field_name("attrpath") else {
        return false;
    };
    let name = node_text(attrpath, source).trim();
    if name.is_empty() {
        return false;
    }
    let expr = node.child_by_field_name("expression");
    let kind = match expr.map(|e| e.kind()) {
        Some("function_expression") => Kind::Fn,
        Some("attrset_expression" | "rec_attrset_expression") => Kind::Module,
        _ => Kind::Const,
    };
    out.push(kind, name.to_owned(), line_of(node));
    // Descend one level into attrsets (e.g. `packages`, `checks`, `lib`) and top-level `outputs`
    // functions, but stop deeper inside derivations/lists.
    matches!(
        expr.map(|e| e.kind()),
        Some(
            "attrset_expression"
                | "rec_attrset_expression"
                | "function_expression"
                | "let_expression"
        )
    ) && place.attrsets < 2
}

fn extract_c_family(node: Node<'_>, source: &str, out: &mut Collector) -> bool {
    match node.kind() {
        "function_definition" => {
            if let Some(decl) = node.child_by_field_name("declarator")
                && let Some(name) = c_declarator_name(decl, source)
            {
                out.push(Kind::Fn, name, line_of(node));
            }
            false
        }
        "struct_specifier" | "union_specifier" => {
            if node.child_by_field_name("body").is_some()
                && let Some(name) = field_text(node, "name", source)
            {
                out.push(Kind::Struct, name.to_owned(), line_of(node));
            }
            node.child_by_field_name("body").is_some()
        }
        "class_specifier" => {
            if node.child_by_field_name("body").is_some()
                && let Some(name) = field_text(node, "name", source)
            {
                out.push(Kind::Class, name.to_owned(), line_of(node));
            }
            node.child_by_field_name("body").is_some()
        }
        "enum_specifier" => {
            if node.child_by_field_name("body").is_some()
                && let Some(name) = field_text(node, "name", source)
            {
                out.push(Kind::Enum, name.to_owned(), line_of(node));
            }
            false
        }
        "namespace_definition" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Module, name.to_owned(), line_of(node));
            }
            true
        }
        "type_definition" => {
            if let Some(decl) = node.child_by_field_name("declarator")
                && let Some(name) = c_declarator_name(decl, source)
            {
                out.push(Kind::Type, name, line_of(node));
            }
            false
        }
        "alias_declaration" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Type, name.to_owned(), line_of(node));
            }
            false
        }
        "preproc_function_def" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Fn, name.to_owned(), line_of(node));
            }
            false
        }
        "preproc_def" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Const, name.to_owned(), line_of(node));
            }
            false
        }
        "compound_statement" => false,
        _ => true,
    }
}

fn c_declarator_name(mut node: Node<'_>, source: &str) -> Option<String> {
    for _ in 0..32 {
        match node.kind() {
            "identifier"
            | "type_identifier"
            | "field_identifier"
            | "qualified_identifier"
            | "destructor_name"
            | "operator_name" => {
                let text = node_text(node, source).trim();
                return (!text.is_empty()).then(|| text.to_owned());
            }
            _ => {
                node = node.child_by_field_name("declarator")?;
            }
        }
    }
    None
}

fn extract_bash(node: Node<'_>, source: &str, out: &mut Collector) -> bool {
    if node.kind() == "function_definition" {
        if let Some(name) = field_text(node, "name", source) {
            out.push(Kind::Fn, name.to_owned(), line_of(node));
        }
        return false;
    }
    true
}

fn extract_zig(node: Node<'_>, place: Place<'_>, source: &str, out: &mut Collector) -> bool {
    match node.kind() {
        "function_declaration" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Fn, name.to_owned(), line_of(node));
            }
            false
        }
        "variable_declaration" => {
            let is_container_member = matches!(
                place.parent,
                "source_file" | "struct_declaration" | "enum_declaration" | "union_declaration"
            );
            if is_container_member {
                if let Some(ident) = first_child_of_kind(node, "identifier") {
                    let name = node_text(ident, source).trim();
                    let kind = zig_decl_kind(node);
                    out.push(kind, name.to_owned(), line_of(node));
                    return matches!(kind, Kind::Struct | Kind::Enum);
                }
            }
            false
        }
        "test_declaration" => {
            let label = first_child_of_kind(node, "string")
                .map(|s| node_text(s, source).trim_matches('"').to_owned())
                .unwrap_or_else(|| "test".to_owned());
            out.push(Kind::Fn, format!("test {label}"), line_of(node));
            false
        }
        "block" => false,
        _ => true,
    }
}

fn zig_decl_kind(node: Node<'_>) -> Kind {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "struct_declaration" | "union_declaration" => return Kind::Struct,
            "enum_declaration" => return Kind::Enum,
            _ => {}
        }
    }
    Kind::Const
}

fn extract_java(node: Node<'_>, source: &str, out: &mut Collector) -> bool {
    match node.kind() {
        "class_declaration" | "record_declaration" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Class, name.to_owned(), line_of(node));
            }
            true
        }
        "interface_declaration" | "annotation_type_declaration" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Interface, name.to_owned(), line_of(node));
            }
            true
        }
        "enum_declaration" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Enum, name.to_owned(), line_of(node));
            }
            true
        }
        "method_declaration" | "constructor_declaration" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Fn, name.to_owned(), line_of(node));
            }
            false
        }
        "block" => false,
        _ => true,
    }
}

fn extract_csharp(node: Node<'_>, source: &str, out: &mut Collector) -> bool {
    match node.kind() {
        "namespace_declaration" | "file_scoped_namespace_declaration" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Module, name.to_owned(), line_of(node));
            }
            true
        }
        "class_declaration" | "record_declaration" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Class, name.to_owned(), line_of(node));
            }
            true
        }
        "struct_declaration" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Struct, name.to_owned(), line_of(node));
            }
            true
        }
        "interface_declaration" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Interface, name.to_owned(), line_of(node));
            }
            true
        }
        "enum_declaration" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Enum, name.to_owned(), line_of(node));
            }
            false
        }
        "method_declaration" | "constructor_declaration" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Fn, name.to_owned(), line_of(node));
            }
            false
        }
        "block" => false,
        _ => true,
    }
}

fn extract_ruby(node: Node<'_>, source: &str, out: &mut Collector) -> bool {
    match node.kind() {
        "module" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Module, name.to_owned(), line_of(node));
            }
            true
        }
        "class" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Class, name.to_owned(), line_of(node));
            }
            true
        }
        "method" | "singleton_method" => {
            if let Some(name) = field_text(node, "name", source) {
                out.push(Kind::Fn, name.to_owned(), line_of(node));
            }
            false
        }
        _ => true,
    }
}

fn extract_lua(node: Node<'_>, source: &str, out: &mut Collector) -> bool {
    if node.kind() == "function_declaration" {
        if let Some(name) = field_text(node, "name", source) {
            out.push(Kind::Fn, name.to_owned(), line_of(node));
        }
        return false;
    }
    true
}

fn extract_elixir(node: Node<'_>, source: &str, out: &mut Collector) -> bool {
    if node.kind() != "call" {
        return true;
    }
    let Some(target) = field_text(node, "target", source) else {
        return true;
    };
    let kind = match target {
        "defmodule" => Kind::Module,
        "defprotocol" => Kind::Trait,
        "defimpl" => Kind::Impl,
        "defstruct" => Kind::Struct,
        "def" | "defp" | "defmacro" | "defmacrop" | "defguard" | "defguardp" => Kind::Fn,
        _ => return true,
    };
    if let Some(args) = first_child_of_kind(node, "arguments")
        && let Some(first) = args.named_child(0)
    {
        let raw = node_text(first, source).trim();
        let name = if kind == Kind::Fn {
            // `def foo(a, b)` -> `foo` (strip arguments and `when` guards).
            raw.split(['(', ' ', ',']).next().unwrap_or(raw).trim()
        } else {
            raw
        };
        if !name.is_empty() {
            out.push(kind, name.to_owned(), line_of(node));
        }
    } else if kind == Kind::Struct {
        out.push(Kind::Struct, "defstruct".to_owned(), line_of(node));
    }
    matches!(kind, Kind::Module | Kind::Trait | Kind::Impl)
}

fn extract_toml(node: Node<'_>, source: &str, out: &mut Collector) -> bool {
    if matches!(node.kind(), "table" | "table_array_element") {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if matches!(child.kind(), "bare_key" | "dotted_key" | "quoted_key") {
                let name = node_text(child, source).trim();
                if !name.is_empty() {
                    out.push(Kind::Module, name.to_owned(), line_of(node));
                }
                break;
            }
        }
        return false;
    }
    true
}

fn markdown_outline(text: &str, max: usize) -> (Vec<Symbol>, bool) {
    let mut out = Collector::new(max);
    let mut in_heading: Option<(usize, String)> = None;
    let (mut line, mut counted) = (1, 0);
    for (event, range) in MarkdownParser::new(text).into_offset_iter() {
        match event {
            Event::Start(Tag::Heading { .. }) => {
                line += memchr::memchr_iter(b'\n', &text.as_bytes()[counted..range.start]).count();
                counted = range.start;
                in_heading = Some((line, String::new()));
            }
            Event::Text(chunk) | Event::Code(chunk) => {
                if let Some((_, buf)) = &mut in_heading {
                    buf.push_str(&chunk);
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                if let Some((_, buf)) = &mut in_heading {
                    buf.push(' ');
                }
            }
            Event::End(TagEnd::Heading(_)) => {
                if let Some((line, title)) = in_heading.take() {
                    out.push(Kind::Module, title, line);
                    if out.truncated {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    (out.symbols, out.truncated)
}

#[cfg(test)]
mod tests {
    use super::{Kind, Language, outline};

    fn symbols(language: Language, text: &str) -> Vec<(Kind, String, usize)> {
        outline(language, text, 100)
            .0
            .into_iter()
            .map(|symbol| (symbol.kind, symbol.name, symbol.line))
            .collect()
    }

    #[test]
    fn languages_come_from_extensions() {
        assert_eq!(Language::of("crates/store/src/s3.rs"), Some(Language::Rust));
        assert_eq!(Language::of("web/app.TSX"), Some(Language::TypeScript));
        assert_eq!(Language::of("x.mjs"), Some(Language::JavaScript));
        assert_eq!(Language::of("flake.nix"), Some(Language::Nix));
        assert_eq!(Language::of("Cargo.toml"), Some(Language::Toml));
        assert_eq!(Language::of("README.md"), Some(Language::Markdown));
        assert_eq!(Language::of("src/main.zig"), Some(Language::Zig));
        assert_eq!(Language::of("scripts/run.sh"), Some(Language::Bash));
        assert_eq!(Language::of("Makefile"), None);
        assert_eq!(Language::of("dir.rs/README"), None);
    }

    #[test]
    fn rust_declarations_keep_the_code_views_line_numbers() {
        let text = "//! Object storage.\n\
                    use crate::Pack;\n\
                    \n\
                    pub struct S3Store {\n\
                    \x20   client: Client,\n\
                    }\n\
                    \n\
                    impl<T: Clone> Display for Wrapper<T> where T: Debug {\n\
                    \x20   pub(crate) async fn presign_upload(&self) {}\n\
                    \x20   const fn limit() -> usize { 1 }\n\
                    }\n\
                    /* fn hidden()\n\
                    \x20  struct Hidden */\n\
                    pub(in crate::x) enum Kind { A }\n\
                    pub const MAX_SIZE: usize = 1;\n\
                    const _: () = ();\n\
                    static mut COUNTER: u32 = 0;\n\
                    pub trait Store {}\n\
                    unsafe impl Send for S3Store {}\n\
                    mod tests;\n\
                    pub type Result<T> = std::result::Result<T, Error>;\n\
                    extern \"C\" fn callback() {}\n\
                    fn r#match() {}\n\
                    let impl_thing = 1;\n\
                    // fn commented()\n";
        assert_eq!(
            symbols(Language::Rust, text),
            [
                (Kind::Struct, "S3Store".into(), 4),
                (Kind::Impl, "Display for Wrapper<T>".into(), 8),
                (Kind::Fn, "presign_upload".into(), 9),
                (Kind::Fn, "limit".into(), 10),
                (Kind::Enum, "Kind".into(), 14),
                (Kind::Const, "MAX_SIZE".into(), 15),
                (Kind::Const, "COUNTER".into(), 17),
                (Kind::Trait, "Store".into(), 18),
                (Kind::Impl, "Send for S3Store".into(), 19),
                (Kind::Module, "tests".into(), 20),
                (Kind::Type, "Result".into(), 21),
                (Kind::Fn, "callback".into(), 22),
                (Kind::Fn, "match".into(), 23),
            ]
        );
    }

    #[test]
    fn script_declarations_and_top_level_bindings() {
        let text = "import x from \"y\";\n\
                    export default async function load() {}\n\
                    export interface Props { type: string }\n\
                    type Row = { id: string };\n\
                    export const enum Mode { A }\n\
                    export abstract class Shape {}\n\
                    export const PAGE_ROWS = 50;\n\
                    const handler = async (event) => {};\n\
                    let step = x => x + 1;\n\
                    function* walk() {}\n\
                    function nested() {\n\
                    \x20 const local = 1;\n\
                    }\n\
                    namespace Tools {}\n\
                    /**\n\
                    \x20* function documented() {}\n\
                    \x20*/\n\
                    const str = `\n\
                    function insideTemplate() {}\n\
                    `;\n";
        assert_eq!(
            symbols(Language::TypeScript, text),
            [
                (Kind::Fn, "load".into(), 2),
                (Kind::Interface, "Props".into(), 3),
                (Kind::Type, "Row".into(), 4),
                (Kind::Enum, "Mode".into(), 5),
                (Kind::Class, "Shape".into(), 6),
                (Kind::Const, "PAGE_ROWS".into(), 7),
                (Kind::Fn, "handler".into(), 8),
                (Kind::Fn, "step".into(), 9),
                (Kind::Fn, "walk".into(), 10),
                (Kind::Fn, "nested".into(), 11),
                (Kind::Module, "Tools".into(), 14),
                (Kind::Const, "str".into(), 18),
            ]
        );
    }

    #[test]
    fn python_and_go_declarations() {
        let python =
            "class Store:\n    async def put(self):\n        pass\ndef main():\n    pass\n";
        assert_eq!(
            symbols(Language::Python, python),
            [
                (Kind::Class, "Store".into(), 1),
                (Kind::Fn, "put".into(), 2),
                (Kind::Fn, "main".into(), 4),
            ]
        );
        let go = "package store\n\
                  type Store struct {\n\
                  }\n\
                  type Reader interface {\n\
                  }\n\
                  type ID string\n\
                  func (s *Store) Put(key string) error {\n\
                  }\n\
                  func New() *Store {\n\
                  }\n\
                  const Limit = 10\n";
        assert_eq!(
            symbols(Language::Go, go),
            [
                (Kind::Struct, "Store".into(), 2),
                (Kind::Interface, "Reader".into(), 4),
                (Kind::Type, "ID".into(), 6),
                (Kind::Fn, "Put".into(), 7),
                (Kind::Fn, "New".into(), 9),
                (Kind::Const, "Limit".into(), 11),
            ]
        );
    }

    #[test]
    fn nix_and_config_and_systems_languages() {
        let nix = "{\n\
                   \x20 description = \"demo\";\n\
                   \x20 outputs = { self, nixpkgs }:\n\
                   \x20   let\n\
                   \x20     helper = x: x + 1;\n\
                   \x20   in {\n\
                   \x20     packages = {\n\
                   \x20       default = helper 1;\n\
                   \x20     };\n\
                   \x20   };\n\
                   }\n";
        let nix_syms = symbols(Language::Nix, nix);
        assert!(nix_syms.contains(&(Kind::Const, "description".into(), 2)));
        assert!(nix_syms.contains(&(Kind::Fn, "outputs".into(), 3)));
        assert!(nix_syms.contains(&(Kind::Fn, "helper".into(), 5)));
        assert!(nix_syms.contains(&(Kind::Module, "packages".into(), 7)));

        let cpp = "namespace core {\n\
                   class Engine {\n\
                   \x20 void run() {}\n\
                   };\n\
                   using Size = unsigned long;\n\
                   }\n";
        assert_eq!(
            symbols(Language::Cpp, cpp),
            [
                (Kind::Module, "core".into(), 1),
                (Kind::Class, "Engine".into(), 2),
                (Kind::Fn, "run".into(), 3),
                (Kind::Type, "Size".into(), 5),
            ]
        );

        let zig = "pub const Point = struct {\n\
                   \x20 pub fn norm(self: Point) f64 { return 0; }\n\
                   };\n\
                   pub fn main() void {}\n";
        assert_eq!(
            symbols(Language::Zig, zig),
            [
                (Kind::Struct, "Point".into(), 1),
                (Kind::Fn, "norm".into(), 2),
                (Kind::Fn, "main".into(), 4),
            ]
        );

        let sh = "#!/usr/bin/env bash\nbuild_all() {\n  echo hi\n}\nfunction deploy {\n  :\n}\n";
        assert_eq!(
            symbols(Language::Bash, sh),
            [
                (Kind::Fn, "build_all".into(), 2),
                (Kind::Fn, "deploy".into(), 5),
            ]
        );

        let toml = "[package]\nname = \"demo\"\n[inputs.nixpkgs]\nurl = \"x\"\n";
        assert_eq!(
            symbols(Language::Toml, toml),
            [
                (Kind::Module, "package".into(), 1),
                (Kind::Module, "inputs.nixpkgs".into(), 3),
            ]
        );

        let md = "# Title\n```md\n# Not a heading\n```\n## Section Two\n";
        assert_eq!(
            symbols(Language::Markdown, md),
            [
                (Kind::Module, "Title".into(), 1),
                (Kind::Module, "Section Two".into(), 5),
            ]
        );
    }

    #[test]
    fn additional_languages_extract_declarations() {
        let java = "public class App {\n  void start() {}\n}\ninterface Repo {}\n";
        assert_eq!(
            symbols(Language::Java, java),
            [
                (Kind::Class, "App".into(), 1),
                (Kind::Fn, "start".into(), 2),
                (Kind::Interface, "Repo".into(), 4),
            ]
        );

        let cs = "namespace Demo;\npublic struct Vec2 {}\npublic class Runner {\n  public void Go() {}\n}\n";
        assert_eq!(
            symbols(Language::CSharp, cs),
            [
                (Kind::Module, "Demo".into(), 1),
                (Kind::Struct, "Vec2".into(), 2),
                (Kind::Class, "Runner".into(), 3),
                (Kind::Fn, "Go".into(), 4),
            ]
        );

        let ruby = "module Net\n  class Client\n    def fetch\n    end\n  end\nend\n";
        assert_eq!(
            symbols(Language::Ruby, ruby),
            [
                (Kind::Module, "Net".into(), 1),
                (Kind::Class, "Client".into(), 2),
                (Kind::Fn, "fetch".into(), 3),
            ]
        );

        let lua = "local function helper(x)\n  return x\nend\nfunction M.run()\nend\n";
        assert_eq!(
            symbols(Language::Lua, lua),
            [
                (Kind::Fn, "helper".into(), 1),
                (Kind::Fn, "M.run".into(), 4),
            ]
        );

        let elixir =
            "defmodule Demo.Worker do\n  def start(arg), do: arg\n  defp step(x), do: x\nend\n";
        assert_eq!(
            symbols(Language::Elixir, elixir),
            [
                (Kind::Module, "Demo.Worker".into(), 1),
                (Kind::Fn, "start".into(), 2),
                (Kind::Fn, "step".into(), 3),
            ]
        );
    }

    #[test]
    fn outlines_stop_at_the_cap() {
        let text = "fn a() {}\nfn b() {}\nfn c() {}\n";
        let (symbols, truncated) = outline(Language::Rust, text, 2);
        assert_eq!(symbols.len(), 2);
        assert!(truncated);
        let (symbols, truncated) = outline(Language::Rust, text, 3);
        assert_eq!(symbols.len(), 3);
        assert!(!truncated);
    }
}
