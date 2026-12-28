//! Formatting of values for terminal output.

use std::borrow::Cow;
use std::io::IsTerminal as _;
use std::io::Write as _;

use itertools::Itertools as _;
use jj_cli::command_error::CommandError;
use jj_cli::ui::Ui;
use serde_json::Value;

/// `bytes` in binary units with one decimal, e.g. `1.5 MiB`.
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// The date of an RFC 3339 time, or the time as given.
pub fn date(time: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(time)
        .map(|time| time.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|_| time.to_owned())
}

/// `text` of several lines without what a terminal acts on: escape sequences, control characters
/// other than line breaks and tabs, and those that reorder text.
pub fn plain(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                // A control sequence ends with a letter or one of `@[\]^_`{|}~`.
                Some('[') => while chars.next_if(|c| !matches!(c, '@'..='~')).is_some() {},
                // A string sequence, such as a title, ends with BEL or ESC \.
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    while chars
                        .next_if(|c| !matches!(c, '\u{7}' | '\u{1b}' | '\n'))
                        .is_some()
                    {}
                    if chars.next_if_eq(&'\u{1b}').is_some() {
                        chars.next_if_eq(&'\\');
                    }
                    continue;
                }
                _ => continue,
            },
            // A progress bar rewrites its line; here each state gets its own.
            '\r' if chars.peek() == Some(&'\n') => continue,
            '\r' => {
                plain.push('\n');
                continue;
            }
            '\u{61c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => {
                continue;
            }
            '\n' | '\t' => {
                plain.push(c);
                continue;
            }
            c if c.is_control() => continue,
            c => {
                plain.push(c);
                continue;
            }
        }
        // The last character of a control sequence.
        chars.next();
    }
    plain
}

/// Output of a server or a sandbox for stdout: as it is for a program, [`plain`] for a terminal.
pub fn for_stdout(text: &str) -> Cow<'_, str> {
    for_stream(text, std::io::stdout().is_terminal())
}

/// [`for_stdout`] for stderr.
pub fn for_stderr(text: &str) -> Cow<'_, str> {
    for_stream(text, std::io::stderr().is_terminal())
}

fn for_stream(text: &str, terminal: bool) -> Cow<'_, str> {
    if terminal {
        Cow::Owned(plain(text))
    } else {
        Cow::Borrowed(text)
    }
}

/// Prints the answer of a server for `--json`.
pub fn print_json(ui: &Ui, value: &Value) -> Result<(), CommandError> {
    writeln!(ui.stdout(), "{}", for_stdout(&format!("{value:#}")))?;
    Ok(())
}

/// Says that the server cut `what`, if its answer `value` is marked so.
pub fn warn_truncated(ui: &Ui, value: &Value, what: &str) -> std::io::Result<()> {
    if value["truncated"].as_bool().unwrap_or(false) {
        writeln!(
            ui.warning_default(),
            "The server cut {what}, which is too long."
        )?;
    }
    Ok(())
}

/// Prints `rows` below `header` on stdout, in aligned columns.
pub fn print_table<const N: usize>(
    ui: &Ui,
    header: [&str; N],
    rows: impl Iterator<Item = [String; N]>,
) -> std::io::Result<()> {
    let rows: Vec<_> = std::iter::once(header.map(str::to_owned))
        .chain(rows)
        .collect();
    let mut widths = [0; N];
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut stdout = ui.stdout();
    for row in &rows {
        let line = row
            .iter()
            .zip(widths)
            .map(|(cell, width)| format!("{cell:width$}"))
            .join("  ");
        writeln!(stdout, "{}", line.trim_end())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::plain;

    #[test]
    fn plain_text_has_nothing_that_a_terminal_acts_on() {
        let text = "\u{1b}[31mred\u{1b}[0m\tok\r\n\u{1b}]0;title\u{7}10%\r20%\u{1b}]8;;x\u{1b}\\!\u{9b}2J\u{202e}\u{8}é";
        assert_eq!(plain(text), "red\tok\n10%\n20%!2Jé");
        assert_eq!(plain("cut \u{1b}["), "cut ");
        assert_eq!(plain("\u{1b}]0;no end\nnext"), "\nnext");
    }
}
