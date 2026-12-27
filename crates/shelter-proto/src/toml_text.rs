//! Reads TOML that anyone can push. The `toml` crate builds and drops values with a recursion for
//! each level, and a few kilobytes of brackets and dotted keys make thousands of levels, which
//! overflows a thread's stack. [`parse`] therefore counts them in the tokens first, without any
//! recursion. Every reader of a repository's TOML has to use it instead of the crate.

use toml::{Table, Value};
use toml_parser::Source;
use toml_parser::lexer::TokenKind;

/// Longest text that is read.
pub const MAX_TOML_BYTES: usize = 2 << 20;

/// Most brackets that are open at once.
const MAX_BRACKETS: usize = 8;

/// Most names in a dotted key. Each is a level, as each bracket is.
const MAX_KEY_NAMES: usize = 8;

/// Longest name, in bytes: readers copy the names of what is around an entry for each.
const MAX_NAME: usize = 256;

/// The table in `text`. `Err` says what the text is instead, and is short.
pub fn parse(text: &str) -> Result<Table, String> {
    if text.len() > MAX_TOML_BYTES {
        return Err(format!("is larger than {MAX_TOML_BYTES} bytes"));
    }
    check_nesting(text)?;
    let table: Table =
        toml::from_str(text).map_err(|err| format!("is not valid TOML: {}", err.message()))?;
    check_names(&table)?;
    Ok(table)
}

fn check_nesting(text: &str) -> Result<(), String> {
    let mut open: Vec<TokenKind> = Vec::with_capacity(MAX_BRACKETS);
    let mut names = 1;
    for token in Source::new(text).lex() {
        match token.kind() {
            kind @ (TokenKind::LeftSquareBracket | TokenKind::LeftCurlyBracket) => {
                if open.len() == MAX_BRACKETS {
                    return Err(format!("nests more than {MAX_BRACKETS} brackets"));
                }
                open.push(kind);
                names = 1;
            }
            kind @ (TokenKind::RightSquareBracket | TokenKind::RightCurlyBracket) => {
                let opened = match kind {
                    TokenKind::RightSquareBracket => TokenKind::LeftSquareBracket,
                    _ => TokenKind::LeftCurlyBracket,
                };
                // The parser goes on after such an error, so what is open can't be told any more.
                if open.pop() != Some(opened) {
                    return Err("is not valid TOML: a bracket closes nothing".to_owned());
                }
                names = 1;
            }
            TokenKind::Dot => {
                names += 1;
                if names > MAX_KEY_NAMES {
                    return Err(format!("has a key of more than {MAX_KEY_NAMES} names"));
                }
            }
            TokenKind::Equals | TokenKind::Comma | TokenKind::Newline => names = 1,
            _ => {}
        }
    }
    Ok(())
}

/// [`check_nesting`] limits the recursion.
fn check_names(table: &Table) -> Result<(), String> {
    for (name, value) in table {
        if name.len() > MAX_NAME {
            return Err(format!("has a name of more than {MAX_NAME} bytes"));
        }
        check_value(value)?;
    }
    Ok(())
}

fn check_value(value: &Value) -> Result<(), String> {
    match value {
        Value::Table(table) => check_names(table),
        Value::Array(items) => items.iter().try_for_each(check_value),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `work` as Tokio's blocking threads do, and fails if it takes long.
    fn on_small_stack<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
        let start = std::time::Instant::now();
        let thread = std::thread::Builder::new().stack_size(2 << 20);
        let done = thread.spawn(work).unwrap().join().unwrap();
        let took = start.elapsed();
        assert!(took < std::time::Duration::from_secs(10), "{took:?}");
        done
    }

    fn refused(text: String, why: &str) {
        let error = on_small_stack(move || parse(&text)).unwrap_err();
        assert!(error.contains(why) && error.len() < 1_000, "{error}");
    }

    #[test]
    fn deep_values_are_refused_without_recursion() {
        let key = vec!["a"; 80].join(".");
        // 6,400 levels in 13 kB.
        refused(
            format!("{}a=1{}", format!("{key}={{").repeat(80), "}".repeat(80)),
            "names",
        );
        for (open, close) in [("a={", "}"), ("a=[{", "}]")] {
            let depth = 100_000;
            refused(
                format!("{}a=1{}", open.repeat(depth), close.repeat(depth)),
                "brackets",
            );
        }
        refused(
            format!("a = {}{}", "[".repeat(900_000), "]".repeat(900_000)),
            "brackets",
        );
        refused(format!("[{}]", vec!["a"; 900_000].join(".")), "names");
        refused(format!("{} = 1", vec!["'a'"; 300_000].join(" . ")), "names");
        // Closing what isn't open doesn't hide what is.
        refused(
            "a = [ } [ } [ } [ } [ } [ } [ } [ } [ } [ } [".to_owned(),
            "closes nothing",
        );
        refused(format!("{}\n", "x".repeat(3 << 20)), "larger than");
        refused(
            format!("{} = 1", "x".repeat(1_000_000)),
            "name of more than",
        );
        refused(
            format!("a = [{{ {} = 1 }}]", "x".repeat(300)),
            "name of more than",
        );
    }

    #[test]
    fn the_deepest_values_that_are_allowed_fit_on_a_small_stack() {
        let key = vec!["a"; MAX_KEY_NAMES].join(".");
        let open = format!("{key}={{").repeat(MAX_BRACKETS);
        let deepest = format!("[{key}]\n{open}{key}=1{}", "}".repeat(MAX_BRACKETS));
        // The parser itself allows no more than 80 levels of some kinds, which is an error, too.
        let read = on_small_stack(move || parse(&deepest).map(|table| table.len()));
        assert!(read.is_ok() || read.unwrap_err().contains("not valid TOML"));
        let table = parse(
            "a.b.c = 1.5\nd = [[1, 2], [3]] # [[[[[[[[[[\ns = '[[[[[[[[[[ a.a.a.a.a.a.a.a.a.a'\n\
             [x.y]\nurls = ['a', '[[[[[[[[[[']\n[[z]]\nt = 2027-01-01\n",
        );
        assert_eq!(table.unwrap().len(), 5);
        assert!(parse("a = ").unwrap_err().contains("not valid TOML"));
    }

    #[test]
    fn long_texts_are_read_quickly() {
        let lines: String = (0..200_000).map(|at| format!("a{at}={{}}\n")).collect();
        let read = on_small_stack(move || parse(&format!("[inputs.g]\n{lines}")).unwrap().len());
        assert_eq!(read, 1);
    }
}
