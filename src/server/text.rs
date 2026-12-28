//! Text that is stored or shown in a limited size.

/// `text` in at most `max` bytes.
pub fn truncated(mut text: String, max: usize) -> String {
    if text.len() > max {
        text.truncate(text.floor_char_boundary(max.saturating_sub(3)));
        text.push_str("...");
    }
    text
}
