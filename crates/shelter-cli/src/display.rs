//! Formatting of values for terminal output.

use std::io::Write as _;

use itertools::Itertools as _;
use jj_cli::ui::Ui;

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
