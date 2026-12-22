//! Plain-text URL detection and Ctrl+Shift+O label mode.
//!
//! URLs are scanned only in the current viewport. Soft-wrapped rows are joined
//! before matching, and each match remembers the display-cell spans it covers
//! so the renderer can underline wrapped links and place its label on the first
//! cell.

use super::Terminal;

/// Foot/waittide-style home-row-first label order, extended to all letters so
/// every URL in a typical viewport gets its own single-key label.
const LABELS: &str = "sadfjklewcmpghbinoqrtuvxyz";

/// Explicit URI schemes, longest first so `ssh://` is preferred over `ssh:`.
const SCHEMES: &[&str] = &[
    "https://",
    "http://",
    "ftps://",
    "ftp://",
    "file://",
    "file:",
    "gemini://",
    "gopher://",
    "git://",
    "ssh://",
    "ssh:",
    "sftp://",
    "ircs://",
    "irc://",
    "ws://",
    "wss://",
    "mailto:",
    "tel:",
    "magnet:",
    "ipfs://",
    "ipns://",
    "news:",
    "www.",
];

/// A contiguous run of cells on one viewport row covered by a URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UrlSpan {
    pub row: usize,
    pub start_col: usize,
    pub end_col: usize,
}

/// One detected URL and the key that opens it while URL mode is active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlHint {
    pub label: char,
    pub uri: String,
    pub row: usize,
    pub col: usize,
    pub spans: Vec<UrlSpan>,
}

#[derive(Debug)]
pub(super) struct UrlMode {
    pub(super) hints: Vec<UrlHint>,
}

#[derive(Debug, Clone, Copy)]
struct MappedChar {
    byte: usize,
    row: usize,
    col: usize,
    width: usize,
}

impl Terminal {
    /// Scan visible plain-text URLs and enter URL mode if at least one exists.
    /// Returns whether URL mode is now active.
    pub fn enter_url_mode(&mut self) -> bool {
        // The visible frame is frozen during a synchronized update, so hints
        // scanned from the newer model would not match what is on screen.
        if self.sync_deadline.is_some() {
            return false;
        }
        let hints = self.scan_url_hints();
        if hints.is_empty() {
            self.clear_url_mode();
            false
        } else {
            self.url_mode = Some(UrlMode { hints });
            self.url_mode_revision = self.url_mode_revision.wrapping_add(1);
            true
        }
    }

    pub fn exit_url_mode(&mut self) {
        self.clear_url_mode();
    }

    pub fn url_mode_active(&self) -> bool {
        self.url_mode.is_some()
    }

    pub(crate) fn url_mode_revision(&self) -> u64 {
        self.url_mode_revision
    }

    pub fn url_hints(&self) -> &[UrlHint] {
        self.url_mode
            .as_ref()
            .map_or(&[], |mode| mode.hints.as_slice())
    }

    /// Match a label (case-insensitively), leave URL mode, and return the URI.
    pub fn open_url_hint(&mut self, ch: char) -> Option<String> {
        let selected = self
            .url_mode
            .as_ref()?
            .hints
            .iter()
            .find(|hint| hint.label.eq_ignore_ascii_case(&ch))
            .cloned()?;
        // Defense in depth: never open a stale label if the viewport changed
        // without going through an invalidation path.
        if !self
            .scan_url_hints()
            .into_iter()
            .any(|hint| hint == selected)
        {
            self.clear_url_mode();
            return None;
        }
        self.clear_url_mode();
        Some(selected.uri)
    }

    fn scan_url_hints(&self) -> Vec<UrlHint> {
        let grid = &self.screen().grid;
        let mut hints = Vec::new();
        let mut labels = LABELS.chars();
        let mut y = 0;
        while y < grid.rows {
            let mut text = String::new();
            let mut mapped = Vec::new();
            loop {
                let row = grid.row(y);
                for (col, cell) in row.cells.iter().enumerate() {
                    if cell.width == 0 {
                        continue;
                    }
                    let byte = text.len();
                    text.push(cell.ch);
                    mapped.push(MappedChar {
                        byte,
                        row: y,
                        col,
                        width: usize::from(cell.width),
                    });
                    for ch in cell.extra.chars() {
                        let byte = text.len();
                        text.push(ch);
                        mapped.push(MappedChar {
                            byte,
                            row: y,
                            col,
                            width: 0,
                        });
                    }
                }
                let wrapped = row.wrapped;
                y += 1;
                if !wrapped || y >= grid.rows {
                    break;
                }
            }

            let mut cursor = 0;
            while cursor < text.len() {
                let Some((start, prefix_len)) = find_scheme(&text, cursor) else {
                    break;
                };
                let end = url_end(&text, start);
                if end <= start + prefix_len {
                    cursor = start + prefix_len;
                    continue;
                }
                let Some(label) = labels.next() else {
                    return hints;
                };
                let spans = spans_for(&mapped, start, end);
                if let Some(first) = spans.first().copied() {
                    let uri_text = &text[start..end];
                    let uri = if starts_with_ignore_ascii_case(uri_text, "www.") {
                        format!("https://{uri_text}")
                    } else {
                        uri_text.to_string()
                    };
                    hints.push(UrlHint {
                        label,
                        uri,
                        row: first.row,
                        col: first.start_col,
                        spans,
                    });
                }
                cursor = end;
            }
        }
        hints
    }
}

fn starts_with_ignore_ascii_case(text: &str, prefix: &str) -> bool {
    text.len() >= prefix.len()
        && text.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

fn find_scheme(text: &str, from: usize) -> Option<(usize, usize)> {
    for (offset, _) in text[from..].char_indices() {
        let at = from + offset;
        if text[..at]
            .chars()
            .next_back()
            .is_some_and(|ch| ch.is_alphanumeric() || ch == '_' || ch == '-')
        {
            continue;
        }
        for scheme in SCHEMES {
            if starts_with_ignore_ascii_case(&text[at..], scheme) {
                return Some((at, scheme.len()));
            }
        }
    }
    None
}

fn is_url_boundary(ch: char) -> bool {
    ch.is_whitespace()
        || ch.is_control()
        || matches!(
            ch,
            '<' | '>' | '"' | '\'' | '`' | '。' | '，' | '、' | '；' | '：' | '！' | '？'
        )
}

fn url_end(text: &str, start: usize) -> usize {
    let mut end = start;
    let mut paren_balance = 0isize;
    let mut bracket_balance = 0isize;
    let mut brace_balance = 0isize;
    for (offset, ch) in text[start..].char_indices() {
        if is_url_boundary(ch) {
            break;
        }
        match ch {
            '(' => paren_balance += 1,
            ')' => paren_balance -= 1,
            '[' => bracket_balance += 1,
            ']' => bracket_balance -= 1,
            '{' => brace_balance += 1,
            '}' => brace_balance -= 1,
            _ => {}
        }
        end = start + offset + ch.len_utf8();
    }

    while end > start {
        let last = text[start..end].chars().next_back().unwrap();
        let trim = match last {
            '.' | ',' | ';' | ':' | '!' | '?' => true,
            ')' => paren_balance < 0,
            ']' => bracket_balance < 0,
            '}' => brace_balance < 0,
            _ => false,
        };
        if !trim {
            break;
        }
        match last {
            ')' => paren_balance += 1,
            ']' => bracket_balance += 1,
            '}' => brace_balance += 1,
            _ => {}
        }
        end -= last.len_utf8();
    }
    end
}

fn spans_for(mapped: &[MappedChar], start: usize, end: usize) -> Vec<UrlSpan> {
    let mut spans: Vec<UrlSpan> = Vec::new();
    for item in mapped
        .iter()
        .filter(|item| item.byte >= start && item.byte < end && item.width != 0)
    {
        let item_end = item.col + item.width;
        if let Some(last) = spans.last_mut()
            && last.row == item.row
            && item.col <= last.end_col
            && item_end >= last.start_col
        {
            last.end_col = last.end_col.max(item_end);
            continue;
        }
        spans.push(UrlSpan {
            row: item.row,
            start_col: item.col,
            end_col: item_end,
        });
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::WindowSize;

    fn terminal(cols: u16, rows: u16, input: &[u8]) -> Terminal {
        let mut term = Terminal::new(WindowSize {
            num_cols: cols,
            num_lines: rows,
            cell_width: 8,
            cell_height: 16,
        });
        term.feed(input);
        term
    }

    #[test]
    fn scans_multiple_urls_and_trims_punctuation() {
        let mut term = terminal(
            80,
            3,
            b"see (https://example.com/a_(b)). and http://foo.test/x,\r\nmailto:user@example.com",
        );
        assert!(term.enter_url_mode());
        let hints = term.url_hints();
        let uris: Vec<&str> = hints.iter().map(|hint| hint.uri.as_str()).collect();
        assert_eq!(
            uris,
            [
                "https://example.com/a_(b)",
                "http://foo.test/x",
                "mailto:user@example.com",
            ]
        );
        assert_eq!(hints[0].label, 's');
        assert_eq!(hints[1].label, 'a');
        assert_eq!(hints[2].label, 'd');
        assert_eq!(hints[0].row, 0);
        assert_eq!(hints[2].row, 1);
        assert_eq!(
            hints[0].spans,
            [UrlSpan {
                row: 0,
                start_col: 5,
                end_col: 30,
            }]
        );
        assert_eq!(hints[0].col, 5);
    }

    #[test]
    fn recognises_schemes_www_and_rejects_embedded_schemes() {
        let term = terminal(
            100,
            3,
            b"www.example.com ftp://host/file file:///tmp/a ssh://host xhttps://bad.test",
        );
        let hints = term_scan(&term);
        let uris: Vec<String> = hints.into_iter().map(|hint| hint.uri).collect();
        assert_eq!(
            uris,
            [
                "https://www.example.com",
                "ftp://host/file",
                "file:///tmp/a",
                "ssh://host",
            ]
        );
    }

    #[test]
    fn www_hint_opens_with_https_prefix() {
        let mut term = terminal(60, 2, b"www.example.com/path");
        assert!(term.enter_url_mode());
        assert_eq!(term.url_hints()[0].uri, "https://www.example.com/path");
        assert_eq!(term.url_hints()[0].label, 's');
        assert_eq!(
            term.open_url_hint('s').as_deref(),
            Some("https://www.example.com/path")
        );
    }

    #[test]
    fn trims_cjk_punctuation_and_backtick_delimiters() {
        let mut term = terminal(
            120,
            2,
            "见 https://example.com/a。和 `https://例子.test/b`，以及 https://foo.test/c！？；：、"
                .as_bytes(),
        );
        assert!(term.enter_url_mode());
        let hints = term.url_hints();
        let uris: Vec<&str> = hints.iter().map(|hint| hint.uri.as_str()).collect();
        assert_eq!(
            uris,
            [
                "https://example.com/a",
                "https://例子.test/b",
                "https://foo.test/c",
            ]
        );
        assert_eq!(
            hints.iter().map(|hint| hint.label).collect::<Vec<_>>(),
            ['s', 'a', 'd']
        );
    }

    #[test]
    fn url_end_trims_unbalanced_brackets_in_one_pass() {
        let text = "https://example.com/a(b))) rest";
        assert_eq!(&text[..url_end(text, 0)], "https://example.com/a(b)");
        let text = "https://example.com/a[bc]]";
        assert_eq!(&text[..url_end(text, 0)], "https://example.com/a[bc]");
        let long = format!("https://example.com/{}", ")".repeat(1024));
        assert_eq!(url_end(&long, 0), "https://example.com/".len());
    }

    #[test]
    fn wrapped_url_keeps_uri_and_spans_each_row() {
        let term = terminal(10, 4, b"https://abcdefghijklmnop");
        let hints = term_scan(&term);
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].uri, "https://abcdefghijklmnop");
        assert_eq!(
            hints[0].spans,
            [
                UrlSpan {
                    row: 0,
                    start_col: 0,
                    end_col: 10,
                },
                UrlSpan {
                    row: 1,
                    start_col: 0,
                    end_col: 10,
                },
                UrlSpan {
                    row: 2,
                    start_col: 0,
                    end_col: 4,
                },
            ]
        );
    }

    #[test]
    fn wide_glyphs_expand_the_url_span() {
        let term = terminal(20, 2, "https://例子.test".as_bytes());
        let hints = term_scan(&term);
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].uri, "https://例子.test");
        let span = hints[0].spans[0];
        assert_eq!(span.start_col, 0);
        // https:// is 8 cells, each CJK glyph is two cells, and ".test" is 5.
        assert_eq!(span.end_col, 8 + 4 + 5);
    }

    #[test]
    fn labels_match_case_insensitively_and_exit_on_open() {
        let mut term = terminal(40, 2, b"https://example.com");
        assert!(!term.url_mode_active());
        assert!(term.enter_url_mode());
        assert!(term.url_mode_active());
        assert_eq!(term.open_url_hint('x'), None);
        assert!(term.url_mode_active());
        assert_eq!(
            term.open_url_hint('S').as_deref(),
            Some("https://example.com")
        );
        assert!(!term.url_mode_active());
        assert!(term.url_hints().is_empty());
    }

    #[test]
    fn no_urls_does_not_activate_and_exit_cancels() {
        let mut term = terminal(20, 2, b"plain text only");
        assert!(!term.enter_url_mode());
        assert!(!term.url_mode_active());

        term.feed(b" https://example.com");
        assert!(term.enter_url_mode());
        term.exit_url_mode();
        assert!(!term.url_mode_active());
        assert!(term.url_hints().is_empty());
    }

    #[test]
    fn background_output_invalidates_url_mode_and_rejects_old_labels() {
        let mut term = terminal(40, 2, b"https://one.test");
        assert!(term.enter_url_mode());
        let revision = term.url_mode_revision();

        term.feed(b"\x1b[H\x1b[2Khttps://two.test");
        assert!(!term.url_mode_active());
        assert!(term.url_mode_revision() > revision);
        assert_eq!(term.open_url_hint('s'), None);

        assert!(term.enter_url_mode());
        assert_eq!(term.open_url_hint('s').as_deref(), Some("https://two.test"));
    }

    #[test]
    fn hard_line_break_that_breaks_soft_wrap_invalidates_url_mode() {
        let mut term = terminal(10, 3, b"https://abcdefghij");
        assert!(term.enter_url_mode());
        term.feed(b"\x1b[1;1H\n");
        assert!(!term.url_mode_active());
    }

    #[test]
    fn open_url_hint_rejects_a_stale_hint_snapshot() {
        let mut term = terminal(40, 2, b"https://one.test");
        assert!(term.enter_url_mode());
        term.url_mode.as_mut().unwrap().hints[0].uri = "https://stale.test".into();
        let revision = term.url_mode_revision();

        assert_eq!(term.open_url_hint('s'), None);
        assert!(!term.url_mode_active());
        assert!(term.url_mode_revision() > revision);
    }

    #[test]
    fn synchronized_update_blocks_entering_url_mode() {
        let mut term = terminal(40, 2, b"https://example.com");
        term.feed(b"\x1b[?2026h");
        assert!(!term.enter_url_mode());
        assert!(!term.url_mode_active());

        term.feed(b"\x1b[?2026l");
        assert!(term.enter_url_mode());
    }

    #[test]
    fn scans_only_the_visible_viewport_and_clears_on_scroll_or_output() {
        let mut term = terminal(
            20,
            2,
            b"https://one.test\r\nhttps://two.test\r\nhttps://three.test",
        );
        let hints = term_scan(&term);
        let uris: Vec<String> = hints.into_iter().map(|hint| hint.uri).collect();
        assert_eq!(uris, ["https://two.test", "https://three.test"]);

        assert!(term.enter_url_mode());
        term.feed(b"x");
        assert!(!term.url_mode_active());

        term.scroll(1);
        let hints = term_scan(&term);
        assert!(hints.iter().any(|hint| hint.uri == "https://one.test"));
        assert!(term.enter_url_mode());
        term.scroll(-1);
        assert!(!term.url_mode_active());
    }

    fn term_scan(term: &Terminal) -> Vec<UrlHint> {
        term.scan_url_hints()
    }
}
