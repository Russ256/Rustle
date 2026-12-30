//! Picks the lines shown around a symbol.

/// Returns up to `context` lines on each side of `line`, which counts from 1.
pub fn window(source: &str, line: usize, context: usize) -> Vec<&str> {
    let lines: Vec<&str> = source.lines().collect();
    let start = line - 1 - context;
    let end = line + context;
    lines[start..end].to_vec()
}

/// Shortens `text` to at most `max` bytes for display.
pub fn shorten(text: &str, max: usize) -> &str {
    if text.len() <= max {
        text
    } else {
        &text[..max]
    }
}
