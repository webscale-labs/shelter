//! The outline of a source file for the Code page's Symbols tab: its declarations, in file
//! order, with 1-based line numbers.
//!
//! This is a **line matcher, not a parser**. Each supported language has a few patterns for the
//! start of a declaration at the beginning of a line (after indentation, visibility and
//! modifiers): Rust (`fn`, `struct`, `enum`, `trait`, `impl`, `mod`, `const`, `static`,
//! `type`), TypeScript and JavaScript (`function`, `class`, `interface`, `type`, `enum`,
//! `namespace`, and top-level `const`/`let`/`var`), Python (`def`, `class`), and Go (`func`,
//! `type`, top-level `const`/`var`). A declaration split before its name, or one inside a string
//! that spans lines, is missed or misread; lines in Rust, TypeScript, JavaScript and Go block
//! comments and `//` comments are skipped. Other languages have no outline.
//!
//! Lines are counted as the code view counts them: by `\n`, the first line is 1.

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
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Symbol {
    pub name: String,
    pub kind: Kind,
    /// 1-based.
    pub line: usize,
}

/// The languages with a matcher.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Language {
    Rust,
    TypeScript,
    JavaScript,
    Python,
    Go,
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
        }
    }

    fn c_comments(self) -> bool {
        !matches!(self, Self::Python)
    }
}

/// The declarations of `text` in `language`, at most `max` of them; `true` when there were more.
pub fn outline(language: Language, text: &str, max: usize) -> (Vec<Symbol>, bool) {
    let mut symbols = Vec::new();
    let mut in_comment = false;
    for (index, line) in text.split('\n').enumerate() {
        let trimmed = line.trim_start();
        if language.c_comments() {
            if in_comment {
                in_comment = !line.contains("*/");
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("/*") {
                in_comment = !rest.contains("*/");
                continue;
            }
            if trimmed.starts_with("//") || trimmed.starts_with('*') {
                continue;
            }
        }
        let top_level = trimmed.len() == line.len();
        let found = match language {
            Language::Rust => rust(trimmed),
            Language::TypeScript | Language::JavaScript => script(trimmed, top_level),
            Language::Python => python(trimmed),
            Language::Go => go(trimmed, top_level),
        };
        if let Some((kind, name)) = found {
            if symbols.len() == max {
                return (symbols, true);
            }
            symbols.push(Symbol {
                name,
                kind,
                line: index + 1,
            });
        }
    }
    (symbols, false)
}

/// `text` without the keyword `word` and the whitespace after it, when it starts with them.
fn keyword<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let rest = text.strip_prefix(word)?;
    let after = rest.trim_start();
    (after.len() < rest.len()).then_some(after)
}

/// The identifier at the start of `text`.
fn ident(text: &str) -> Option<&str> {
    let end = text
        .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
        .unwrap_or(text.len());
    let name = &text[..end];
    name.chars()
        .next()
        .is_some_and(|c| !c.is_ascii_digit())
        .then_some(name)
}

/// Strips each of `words` (in any order, each at most once) from the start of `text`.
fn modifiers<'a>(mut text: &'a str, words: &[&str]) -> &'a str {
    loop {
        let before = text;
        for word in words {
            if let Some(rest) = keyword(text, word) {
                text = rest;
            }
        }
        if text.len() == before.len() {
            return text;
        }
    }
}

fn rust(line: &str) -> Option<(Kind, String)> {
    let mut text = line;
    if let Some(rest) = text.strip_prefix("pub") {
        text = match rest.strip_prefix('(') {
            Some(scope) => scope.split_once(')')?.1.trim_start(),
            None if rest.starts_with(char::is_whitespace) => rest.trim_start(),
            None => return None,
        };
    }
    if let Some(rest) = keyword(text, "const") {
        if keyword(rest, "fn").is_none()
            && keyword(rest, "unsafe").is_none()
            && keyword(rest, "async").is_none()
            && keyword(rest, "extern").is_none()
        {
            let name = ident(rest.strip_prefix("r#").unwrap_or(rest))?;
            return (name != "_").then(|| (Kind::Const, name.to_owned()));
        }
    }
    if let Some(rest) = keyword(text, "static") {
        let rest = keyword(rest, "mut").unwrap_or(rest);
        return Some((Kind::Const, ident(rest)?.to_owned()));
    }
    text = modifiers(text, &["default", "const", "async", "unsafe", "auto"]);
    if let Some(rest) = keyword(text, "extern") {
        text = match rest.strip_prefix('"') {
            Some(abi) => abi.split_once('"')?.1.trim_start(),
            None => rest,
        };
    }
    if let Some(rest) = text.strip_prefix("impl") {
        if !(rest.starts_with('<') || rest.starts_with(char::is_whitespace)) {
            return None;
        }
        return Some((Kind::Impl, impl_name(rest)?));
    }
    for (word, kind) in [
        ("fn", Kind::Fn),
        ("struct", Kind::Struct),
        ("union", Kind::Struct),
        ("enum", Kind::Enum),
        ("trait", Kind::Trait),
        ("mod", Kind::Module),
        ("type", Kind::Type),
    ] {
        if let Some(rest) = keyword(text, word) {
            let name = ident(rest.strip_prefix("r#").unwrap_or(rest))?;
            return Some((kind, name.to_owned()));
        }
    }
    None
}

/// What an `impl` block implements, as written after `impl` and its generics, up to `where` or
/// `{`: `Display for S3Store`.
fn impl_name(text: &str) -> Option<String> {
    let mut rest = text.trim_start();
    if rest.starts_with('<') {
        let mut depth = 0usize;
        let end = rest.char_indices().find_map(|(at, c)| {
            match c {
                '<' => depth += 1,
                '>' => depth = depth.saturating_sub(1),
                _ => {}
            }
            (depth == 0).then_some(at)
        })?;
        rest = rest[end + 1..].trim_start();
    }
    let end = [rest.find('{'), rest.find(" where")]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(rest.len());
    let name = rest[..end].trim();
    (!name.is_empty()).then(|| name.to_owned())
}

fn script(line: &str, top_level: bool) -> Option<(Kind, String)> {
    let text = modifiers(line, &["export", "default", "declare", "abstract", "async"]);
    if let Some(rest) = keyword(text, "function").or_else(|| text.strip_prefix("function*")) {
        let rest = rest.trim_start_matches(['*', ' ']);
        return Some((Kind::Fn, ident(rest)?.to_owned()));
    }
    for (word, kind) in [
        ("class", Kind::Class),
        ("interface", Kind::Interface),
        ("namespace", Kind::Module),
        ("module", Kind::Module),
        ("enum", Kind::Enum),
    ] {
        if let Some(rest) = keyword(text, word) {
            return Some((kind, ident(rest)?.to_owned()));
        }
    }
    if let Some(rest) = keyword(text, "type") {
        let name = ident(rest)?;
        let after = rest[name.len()..].trim_start();
        return (after.starts_with('=') || after.starts_with('<'))
            .then(|| (Kind::Type, name.to_owned()));
    }
    if let Some(rest) = keyword(text, "const") {
        if let Some(rest) = keyword(rest, "enum") {
            return Some((Kind::Enum, ident(rest)?.to_owned()));
        }
    }
    if !top_level {
        return None;
    }
    let rest = ["const", "let", "var"]
        .into_iter()
        .find_map(|word| keyword(text, word))?;
    let name = ident(rest)?;
    let value = rest[name.len()..]
        .split_once('=')
        .map_or("", |(_, value)| value.trim_start());
    let value = keyword(value, "async").unwrap_or(value);
    let function = value.starts_with("function")
        || (value.starts_with('(') && value.contains("=>"))
        || ident(value).is_some_and(|param| value[param.len()..].trim_start().starts_with("=>"));
    Some((
        if function { Kind::Fn } else { Kind::Const },
        name.to_owned(),
    ))
}

fn python(line: &str) -> Option<(Kind, String)> {
    let text = keyword(line, "async").unwrap_or(line);
    if let Some(rest) = keyword(text, "def") {
        return Some((Kind::Fn, ident(rest)?.to_owned()));
    }
    let rest = keyword(text, "class")?;
    Some((Kind::Class, ident(rest)?.to_owned()))
}

fn go(line: &str, top_level: bool) -> Option<(Kind, String)> {
    if let Some(rest) = keyword(line, "func").or_else(|| line.strip_prefix("func(")) {
        // A method: `func (s *Store) Name(`.
        let rest = match rest.strip_prefix('(') {
            Some(receiver) => receiver.split_once(')')?.1.trim_start(),
            None if line.starts_with("func(") => rest.split_once(')')?.1.trim_start(),
            None => rest,
        };
        return Some((Kind::Fn, ident(rest)?.to_owned()));
    }
    if let Some(rest) = keyword(line, "type") {
        let name = ident(rest)?;
        let after = rest[name.len()..].trim_start();
        let word = |word: &str| {
            after
                .strip_prefix(word)
                .is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
        };
        let kind = if word("struct") {
            Kind::Struct
        } else if word("interface") {
            Kind::Interface
        } else {
            Kind::Type
        };
        return Some((kind, name.to_owned()));
    }
    if !top_level {
        return None;
    }
    let rest = keyword(line, "const").or_else(|| keyword(line, "var"))?;
    Some((Kind::Const, ident(rest)?.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::Kind;
    use super::Language;
    use super::outline;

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
        assert_eq!(Language::of("flake.nix"), None);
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
                    \x20 const local = 1;\n\
                    namespace Tools {}\n\
                    /**\n\
                    \x20* function documented() {}\n\
                    \x20*/\n";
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
                (Kind::Module, "Tools".into(), 12),
            ]
        );
    }

    #[test]
    fn python_and_go_declarations() {
        let python = "class Store:\n    async def put(self):\n        pass\ndef main():\n";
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
                  func New() *Store {\n\
                  const Limit = 10\n";
        assert_eq!(
            symbols(Language::Go, go),
            [
                (Kind::Struct, "Store".into(), 2),
                (Kind::Interface, "Reader".into(), 4),
                (Kind::Type, "ID".into(), 6),
                (Kind::Fn, "Put".into(), 7),
                (Kind::Fn, "New".into(), 8),
                (Kind::Const, "Limit".into(), 9),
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
