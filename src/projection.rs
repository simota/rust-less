//! Structured-view projection: column derivation, per-line projection
//! (tabular row / expanded JSON tree / raw fallback) and assembly of a
//! window of projected rows from a `Buffer`. This is the structured
//! counterpart of `screen::render_window`; `command` only paints the
//! result.
//!
//! Every byte that comes from the input is escaped before it reaches the
//! terminal: control characters become caret notation (`^G`, `^M`, `^[`),
//! as in the core view. With `-R`, ESC is let through so ANSI colour
//! survives, the same choice `-R` makes for the core view.

use crate::buffer::Buffer;
use crate::fields::{FieldSpan, FieldType, StructuralClassifier};
use crate::sniffer::DetectedFormat;
use crate::view::ViewIndex;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Debug, Clone)]
pub struct ColumnInfo {
    pub name: String,
    pub width: usize,
    pub pinned: bool,
    pub hidden: bool,
}

/// A window of projected rows, ready to paint. Rows are already escaped
/// and clipped to the terminal width.
pub struct ProjectedWindow {
    /// Sticky header row (column names in display order), if shown.
    pub header: Option<String>,
    pub rows: Vec<String>,
    /// Buffer line that the last displayed row belongs to; `None` when
    /// the window shows no row.
    pub bottom_line: Option<usize>,
    /// True when nothing follows the last displayed row.
    pub at_eof: bool,
}

/// How `ProjectionEngine::render_window` lays a window out. The caller
/// owns this state (it also applies to the plain text view); the engine
/// only reads it.
pub struct Layout<'a> {
    /// Terminal width in display columns.
    pub width: usize,
    /// Table view (`c`): a line is drawn as cells under the columns.
    pub tabular: bool,
    /// Display columns scrolled off to the left (horizontal scroll).
    pub hscroll: usize,
    /// The column the view is sorted by and whether descending, marked
    /// with an arrow in the sticky header.
    pub sorted_by: Option<(&'a str, bool)>,
}

/// The structured view of one file: its format, the columns derived from
/// it (with their pin / hide state) and which lines are expanded.
pub struct ProjectionEngine {
    pub format: DetectedFormat,
    pub columns: Vec<ColumnInfo>,
    /// Buffer lines shown as an expanded JSON tree (`z`).
    pub expanded_lines: HashSet<usize>,
    pub sticky_header: bool,
    /// `-R`: keep ESC (ANSI colour) in projected text instead of escaping it.
    raw_ansi: bool,
    /// Scratch space for the fields of the line being projected.
    spans: Vec<FieldSpan>,
}

impl ProjectionEngine {
    pub fn new(format: DetectedFormat, raw_ansi: bool) -> Self {
        Self {
            format,
            columns: Vec::new(),
            expanded_lines: HashSet::new(),
            sticky_header: false,
            raw_ansi,
            spans: Vec::new(),
        }
    }

    pub fn set_format(&mut self, format: DetectedFormat) {
        self.format = format;
        self.columns.clear();
        self.expanded_lines.clear();
    }

    pub fn toggle_expand(&mut self, buffer_line: usize) {
        if self.expanded_lines.contains(&buffer_line) {
            self.expanded_lines.remove(&buffer_line);
        } else {
            self.expanded_lines.insert(buffer_line);
        }
    }

    /// Visible columns in the order they are drawn: pinned columns first,
    /// then the rest, each group in its original order. The header and
    /// every table row use this one ordering, so they cannot disagree.
    pub fn display_columns(&self) -> impl Iterator<Item = &ColumnInfo> {
        let visible = |pinned: bool| {
            self.columns
                .iter()
                .filter(move |c| c.pinned == pinned && !c.hidden)
        };
        visible(true).chain(visible(false))
    }

    /// Display width of the pinned cells at the start of every table row
    /// (each cell plus its separator); they stay put when the table
    /// scrolls sideways.
    pub fn pinned_width(&self) -> usize {
        self.display_columns()
            .filter(|c| c.pinned)
            .map(|c| c.width + 1)
            .sum()
    }

    /// Derives or updates column definitions from a set of lines.
    ///
    /// CSV/TSV: the first sampled line names the columns when no columns
    /// exist yet. Every sampled line, the header included, then widens the
    /// column it fills, so a value longer than its header is not cut.
    pub fn update_columns_from_lines<B: AsRef<[u8]>>(&mut self, lines: &[B]) {
        if !self.format.is_structured() || lines.is_empty() {
            return;
        }

        let is_delimited = self.format.has_header_line();
        let mut seen_keys: Vec<String> = Vec::new();
        let mut key_widths: BTreeMap<String, usize> = BTreeMap::new();
        let mut spans = Vec::new();

        for (i, line_ref) in lines.iter().enumerate() {
            let line = line_ref.as_ref();
            StructuralClassifier::scan_fields(self.format, line, &mut spans);
            for (col_idx, span) in spans.iter().enumerate() {
                let (name, width) = if is_delimited {
                    let name = if i == 0 && self.columns.is_empty() {
                        let raw = String::from_utf8_lossy(span.value(line));
                        let clean = raw.trim_matches('"');
                        if clean.is_empty() {
                            format!("col_{}", col_idx + 1)
                        } else {
                            clean.to_string()
                        }
                    } else if let Some(col) = self.columns.get(col_idx) {
                        col.name.clone()
                    } else if let Some(header) = seen_keys.get(col_idx) {
                        header.clone()
                    } else {
                        format!("col_{}", col_idx + 1)
                    };
                    (name, span.display_width as usize)
                } else {
                    let name = String::from_utf8_lossy(span.key(line)).to_string();
                    let width = display_width_strip_ansi(span.value(line)).max(name.len());
                    (name, width)
                };
                // Cells show control characters escaped (`^G` is 2 cells),
                // so size the column for the escaped text.
                let width = width + self.escape_overhead(span.value(line));
                if !seen_keys.contains(&name) {
                    seen_keys.push(name.clone());
                }
                let entry = key_widths.entry(name).or_default();
                *entry = (*entry).max(width);
            }
        }

        if self.columns.is_empty() {
            self.columns = seen_keys
                .into_iter()
                .map(|name| {
                    let w = key_widths.get(&name).copied().unwrap_or(8).clamp(4, 40);
                    ColumnInfo {
                        name,
                        width: w,
                        pinned: false,
                        hidden: false,
                    }
                })
                .collect();
        } else {
            for col in &mut self.columns {
                if let Some(&w) = key_widths.get(&col.name) {
                    col.width = col.width.max(w).min(40);
                }
            }
        }
    }

    /// The sticky header row: column names in display order, the sorted
    /// column (`sorted_by`) marked with an arrow.
    fn header_text(&self, sorted_by: Option<(&str, bool)>) -> String {
        let mut header = String::new();
        for col in self.display_columns() {
            let name = self.escape(&col.name);
            let label = match sorted_by {
                Some((c, desc)) if c == col.name => {
                    Cow::Owned(format!("{name}{}", if desc { "↓" } else { "↑" }))
                }
                _ => name,
            };
            header.push_str(&pad_or_truncate_cell(&label, col.width));
            header.push('│');
        }
        header
    }

    /// Extra display columns `escape` adds to `value`.
    fn escape_overhead(&self, value: &[u8]) -> usize {
        let text = String::from_utf8_lossy(value);
        if !text.chars().any(char::is_control) {
            return 0;
        }
        let escaped = display_width_strip_ansi(self.escape(&text).as_bytes());
        escaped.saturating_sub(display_width_strip_ansi(text.as_bytes()))
    }

    fn escape<'a>(&self, text: &'a str) -> Cow<'a, str> {
        escape_controls(text, self.raw_ansi)
    }

    /// Projects a single raw line into one or more rendered display lines.
    pub fn project_line(
        &mut self,
        line: &[u8],
        buffer_line_idx: usize,
        tabular: bool,
    ) -> Vec<String> {
        let raw_row = |this: &Self| vec![this.escape(&String::from_utf8_lossy(line)).into_owned()];
        if !self.format.is_structured() {
            return raw_row(self);
        }

        StructuralClassifier::scan_fields(self.format, line, &mut self.spans);

        if self.spans.is_empty() {
            return raw_row(self);
        }

        let is_expanded = self.expanded_lines.contains(&buffer_line_idx);

        if is_expanded && self.format == DetectedFormat::JsonLines {
            let mut out_rows = Vec::new();
            out_rows.push(format!("{{ /* line {} */", buffer_line_idx));
            let last = self.spans.len() - 1;
            for (i, span) in self.spans.iter().enumerate() {
                let (key, val) = (
                    String::from_utf8_lossy(span.key(line)),
                    String::from_utf8_lossy(span.value(line)),
                );
                let (key, val) = (self.escape(&key), self.escape(&val));
                if span.val_type == FieldType::Object || span.val_type == FieldType::Array {
                    out_rows.push(format!("  \"{}\": {} ...", key, val));
                } else {
                    let comma = if i == last { "" } else { "," };
                    out_rows.push(format!("  \"{}\": {}{}", key, val, comma));
                }
            }
            out_rows.push("}".to_string());
            return out_rows;
        }

        if tabular && !self.columns.is_empty() {
            // The reset after each cell only matters when `-R` lets colour
            // through: it stops a cell's colour bleeding into the next one.
            let separator = if self.raw_ansi { "\x1b[0m│" } else { "│" };
            let mut row_buf = String::new();
            for col in self.display_columns() {
                let value = self
                    .column_span(&col.name, line, &self.spans)
                    .map_or(Cow::Borrowed(""), |span| unquoted_value(span, line));
                row_buf.push_str(&pad_or_truncate_cell(&self.escape(&value), col.width));
                row_buf.push_str(separator);
            }
            return vec![row_buf];
        }

        raw_row(self)
    }

    /// The field of `line` (scanned into `spans`) that column `col_name`
    /// shows: by position on a CSV/TSV line, by key otherwise.
    fn column_span<'s>(
        &self,
        col_name: &str,
        line: &[u8],
        spans: &'s [FieldSpan],
    ) -> Option<&'s FieldSpan> {
        if self.format.has_header_line() {
            let index = self.columns.iter().position(|c| c.name == col_name)?;
            spans.get(index)
        } else {
            // Compared borrowed: no String per span per cell.
            spans
                .iter()
                .find(|s| String::from_utf8_lossy(s.key(line)) == col_name)
        }
    }

    /// Assembles a window: the optional sticky header, then projected rows
    /// of the lines `lines` yields (every line from a top line, or the
    /// lines of a filtered/sorted view from a position), until
    /// `content_rows` rows are filled or the lines run out. Read errors are
    /// returned, not swallowed, as `screen::render_window` does.
    pub fn render_window(
        &mut self,
        buffer: &mut Buffer,
        mut lines: WindowLines<'_>,
        content_rows: usize,
        layout: &Layout,
    ) -> Result<ProjectedWindow, String> {
        let Layout {
            width,
            tabular,
            hscroll,
            sorted_by,
        } = *layout;
        let frozen = self.pinned_width();
        let header = (self.sticky_header && !self.columns.is_empty()).then(|| {
            clip_to_width(
                scroll_keeping(self.header_text(sorted_by), frozen, hscroll),
                width,
            )
        });
        let capacity = content_rows.saturating_sub(header.is_some() as usize);
        // A CSV/TSV file's first line is the header row the column names
        // came from; under the sticky header it would show twice.
        let header_line = (header.is_some() && self.format.has_header_line()).then_some(1);

        let mut rows = Vec::new();
        let mut bottom_line = None;
        let mut at_eof = false;
        let mut cut_short = false;
        while rows.len() < capacity {
            let Some(line_no) = lines.next(buffer)? else {
                at_eof = true;
                break;
            };
            if Some(line_no) == header_line {
                continue;
            }
            let raw = buffer.line(line_no).expect("yielded lines are read");
            let sub_rows = self.project_line(raw, line_no, tabular);
            let room = capacity - rows.len();
            cut_short = sub_rows.len() > room;
            // Table rows keep their pinned cells in place; an expanded
            // JSON line is a tree, not table-shaped, so all of it scrolls.
            let keep = if tabular && !self.expanded_lines.contains(&line_no) {
                frozen
            } else {
                0
            };
            rows.extend(
                sub_rows
                    .into_iter()
                    .take(room)
                    .map(|row| clip_to_width(scroll_keeping(row, keep, hscroll), width)),
            );
            bottom_line = Some(line_no);
        }
        if !at_eof && !cut_short {
            // The window filled exactly: peek one line to know whether the
            // input ends here (the same peek `screen::render_window` does).
            at_eof = lines.peek(buffer)?.is_none();
        }

        Ok(ProjectedWindow {
            header,
            rows,
            bottom_line,
            at_eof,
        })
    }

    /// The value of column `col_name` in `line` (quotes trimmed), or `None`
    /// when the line has no such field or it is empty `null`-typed (a
    /// missing CSV/TSV cell). `spans` is scratch space.
    pub fn field_value(
        &self,
        col_name: &str,
        line: &[u8],
        spans: &mut Vec<FieldSpan>,
    ) -> Option<String> {
        StructuralClassifier::scan_fields(self.format, line, spans);
        let span = self.column_span(col_name, line, spans)?;
        if span.val_type == FieldType::Null && span.value(line).is_empty() {
            return None;
        }
        Some(unquoted_value(span, line).into_owned())
    }
}

/// A field's value as text, surrounding quotes removed.
fn unquoted_value<'l>(span: &FieldSpan, line: &'l [u8]) -> Cow<'l, str> {
    match String::from_utf8_lossy(span.value(line)) {
        Cow::Borrowed(s) => Cow::Borrowed(s.trim_matches('"')),
        Cow::Owned(s) => Cow::Owned(s.trim_matches('"').to_string()),
    }
}

/// The lines a projected window draws, in order.
pub enum WindowLines<'a> {
    /// Every buffer line from this one on.
    From(usize),
    /// The lines of a filtered or sorted view, from this position on.
    View(&'a mut ViewIndex, usize),
}

impl WindowLines<'_> {
    fn peek(&mut self, buffer: &mut Buffer) -> Result<Option<usize>, String> {
        match self {
            WindowLines::From(n) => {
                let n = (*n).max(1);
                buffer.ensure_lines_read(n)?;
                Ok(buffer.line(n).map(|_| n))
            }
            WindowLines::View(view, pos) => view.line_at(buffer, *pos),
        }
    }

    fn next(&mut self, buffer: &mut Buffer) -> Result<Option<usize>, String> {
        let line = self.peek(buffer)?;
        if line.is_some() {
            match self {
                WindowLines::From(n) => *n = (*n).max(1) + 1,
                WindowLines::View(_, pos) => *pos += 1,
            }
        }
        Ok(line)
    }
}

/// A piece of projected text: an escape sequence, which takes no columns
/// (only `-R` leaves any in projected text), or one character and its
/// display width.
#[derive(Clone, Copy)]
enum Piece<'a> {
    /// From ESC through the next ASCII letter (or the end of the text).
    Escape(&'a str),
    Char(char, usize),
}

/// The pieces of `text`, each with its byte offset. Every function below
/// that measures or cuts projected text walks it this way, so they agree
/// on where escape sequences end.
fn pieces(text: &str) -> impl Iterator<Item = (usize, Piece<'_>)> {
    let mut chars = text.char_indices();
    std::iter::from_fn(move || {
        let (i, ch) = chars.next()?;
        if ch != '\x1b' {
            let width = UnicodeWidthChar::width(ch).unwrap_or(0);
            return Some((i, Piece::Char(ch, width)));
        }
        let end = chars
            .by_ref()
            .find(|(_, c)| c.is_ascii_alphabetic())
            .map_or(text.len(), |(j, c)| j + c.len_utf8());
        Some((i, Piece::Escape(&text[i..end])))
    })
}

/// Sideways scroll that leaves the first `keep` display columns (the
/// pinned cells of a table row) in place and scrolls only what follows.
fn scroll_keeping(text: String, keep: usize, cols: usize) -> String {
    if keep == 0 || cols == 0 {
        return skip_columns(text, cols);
    }
    let mut used = 0;
    let split = pieces(&text)
        .find_map(|(i, piece)| match piece {
            Piece::Char(..) if used >= keep => Some(i),
            Piece::Char(_, width) => {
                used += width;
                None
            }
            Piece::Escape(_) => None,
        })
        .unwrap_or(text.len());
    let rest = text[split..].to_string();
    let mut out = text[..split].to_string();
    out.push_str(&skip_columns(rest, cols));
    out
}

/// Drops the first `cols` display columns of projected text (horizontal
/// scroll). Escape sequences (only present with `-R`) are kept so colour
/// state survives the cut.
fn skip_columns(text: String, cols: usize) -> String {
    if cols == 0 {
        return text;
    }
    let mut out = String::with_capacity(text.len());
    let mut used = 0;
    for (_, piece) in pieces(&text) {
        match piece {
            Piece::Escape(seq) => out.push_str(seq),
            Piece::Char(ch, _) if used >= cols => out.push(ch),
            Piece::Char(_, width) => used += width,
        }
    }
    out
}

/// Replaces control characters with caret notation (`\x07` → `^G`,
/// DEL → `^?`) so input bytes cannot move the cursor, ring the bell or
/// start an escape sequence. Tab becomes one space (cells are fixed width).
/// With `keep_esc`, ESC passes through so `-R` colour still works.
pub fn escape_controls(text: &str, keep_esc: bool) -> Cow<'_, str> {
    // Byte-level pre-check: every control character is a C0 byte, DEL, or
    // (C1, U+0080..U+009F) starts with lead byte 0xC2. A 0xC2 that turns
    // out to be ordinary Latin-1 just takes the exact path below.
    if !text.bytes().any(|b| b < 0x20 || b == 0x7f || b == 0xc2) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        match c {
            '\t' => out.push(' '),
            '\x1b' if keep_esc => out.push(c),
            '\x00'..='\x1f' | '\x7f' => {
                out.push('^');
                out.push(((c as u8) ^ 0x40) as char);
            }
            // C1 controls (U+0080..U+009F) can also act as escapes on some
            // terminals; show them as their code point.
            c if c.is_control() => out.push_str(&format!("<U+{:04X}>", c as u32)),
            c => out.push(c),
        }
    }
    Cow::Owned(out)
}

/// Cuts `text` to at most `width` display columns. A cut row ends in `>`,
/// the marker the core view's `-S` uses for a chopped line. Escape
/// sequences (only present with `-R`) take no width; a cut inside coloured
/// text is followed by a reset.
pub fn clip_to_width(text: String, width: usize) -> String {
    if display_width(&text) <= width {
        return text;
    }
    let limit = width.saturating_sub(1);
    let mut out = String::with_capacity(text.len().min(width * 4));
    let mut used = 0;
    let mut saw_esc = false;
    for (_, piece) in pieces(&text) {
        match piece {
            Piece::Escape(seq) => {
                saw_esc = true;
                out.push_str(seq);
            }
            Piece::Char(ch, w) => {
                if used + w > limit {
                    break;
                }
                out.push(ch);
                used += w;
            }
        }
    }
    if saw_esc {
        out.push_str("\x1b[0m");
    }
    if width > 0 {
        out.push('>');
    }
    out
}

/// Display width of already-escaped projected text (no control characters
/// other than ESC), escape sequences excluded, without allocating.
fn display_width(text: &str) -> usize {
    if !text.contains('\x1b') {
        // Projected text is already escaped, so ASCII here is printable:
        // one column per byte.
        return if text.is_ascii() {
            text.len()
        } else {
            UnicodeWidthStr::width(text)
        };
    }
    pieces(text)
        .map(|(_, piece)| match piece {
            Piece::Char(_, w) => w,
            Piece::Escape(_) => 0,
        })
        .sum()
}

/// Display width of a raw field value (it may hold control characters),
/// escape sequences excluded; the byte length when it is not UTF-8.
fn display_width_strip_ansi(bytes: &[u8]) -> usize {
    let Ok(s) = std::str::from_utf8(bytes) else {
        return bytes.len();
    };
    let stripped: String = pieces(s)
        .filter_map(|(_, piece)| match piece {
            Piece::Char(ch, _) => Some(ch),
            Piece::Escape(_) => None,
        })
        .collect();
    UnicodeWidthStr::width(stripped.as_str())
}

/// `text` (escaped projected text) padded with spaces, or cut with `…`, to
/// exactly `target_width` display columns.
fn pad_or_truncate_cell(text: &str, target_width: usize) -> String {
    let cur_width = display_width(text);
    let mut out = String::with_capacity(text.len() + target_width);
    if cur_width <= target_width {
        out.push_str(text);
        out.extend(std::iter::repeat_n(' ', target_width - cur_width));
        return out;
    }
    let max_content_width = target_width.saturating_sub(1);
    let mut w = 0;
    let mut open_escape = false;
    for (_, piece) in pieces(text) {
        match piece {
            Piece::Escape(seq) => {
                out.push_str(seq);
                // Only an escape cut off by the end of the text is open.
                open_escape = !seq.ends_with(|c: char| c.is_ascii_alphabetic());
            }
            Piece::Char(ch, ch_w) => {
                if w + ch_w > max_content_width {
                    out.push('…');
                    w += 1;
                    break;
                }
                out.push(ch);
                w += ch_w;
            }
        }
    }
    if open_escape {
        out.push_str("\x1b[0m");
    }
    out.extend(std::iter::repeat_n(' ', target_width.saturating_sub(w)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(width: usize) -> Layout<'static> {
        Layout {
            width,
            tabular: true,
            hscroll: 0,
            sorted_by: None,
        }
    }

    #[test]
    fn projects_tabular_jsonl_with_cjk_alignment() {
        let mut proj = ProjectionEngine::new(DetectedFormat::JsonLines, false);
        let line1 = r#"{"user":"田中太郎","status":200,"role":"admin"}"#;
        let line2 = r#"{"user":"Bob","status":500,"role":"dev"}"#;
        let lines = vec![line1.as_bytes(), line2.as_bytes()];
        proj.update_columns_from_lines(&lines);

        let row1 = proj.project_line(lines[0], 1, true);
        assert_eq!(row1.len(), 1);
        assert!(row1[0].contains("田中太郎"));
        assert!(row1[0].contains("200"));
    }

    #[test]
    fn expands_inline_json_tree() {
        let mut proj = ProjectionEngine::new(DetectedFormat::JsonLines, false);
        let line = br#"{"level":"error","req":{"path":"/login"},"code":500}"#;
        proj.toggle_expand(1);

        let rows = proj.project_line(line, 1, false);
        assert!(rows.len() >= 4);
        assert_eq!(rows[0], "{ /* line 1 */");
        assert!(rows.iter().any(|r| r.contains("\"level\": \"error\"")));
        assert!(
            rows.iter()
                .any(|r| r.contains("\"req\": {\"path\":\"/login\"} ..."))
        );
        assert_eq!(rows.last().unwrap(), "}");
    }

    #[test]
    fn pad_or_truncate_cell_exact_width_cjk() {
        let text = "こんにちは世界";
        let target_width = 10;
        let padded = pad_or_truncate_cell(text, target_width);
        let actual_width = display_width_strip_ansi(padded.as_bytes());
        assert_eq!(actual_width, target_width);
        assert_eq!(padded, "こんにち… ");
    }

    #[test]
    fn control_characters_are_escaped_like_the_core_view() {
        assert_eq!(escape_controls("plain", false), "plain");
        assert_eq!(
            escape_controls("a\x07b\rc\x1b[2Jd\x7f", false),
            "a^Gb^Mc^[[2Jd^?"
        );
        assert_eq!(escape_controls("a\tb", false), "a b");
        assert_eq!(escape_controls("\u{9b}x", false), "<U+009B>x");
        // -R keeps ESC (colour), still escapes the rest.
        assert_eq!(escape_controls("\x1b[31mred\x07", true), "\x1b[31mred^G");
    }

    #[test]
    fn tabular_and_raw_rows_never_carry_raw_control_bytes() {
        let mut proj = ProjectionEngine::new(DetectedFormat::JsonLines, false);
        let lines: [&[u8]; 2] = [br#"{"msg":"bell\u0007"}"#, b"{\"msg\":\"cr\rX\x1b[2J\"}"];
        proj.update_columns_from_lines(&lines);
        for line in lines {
            for tabular in [true, false] {
                for row in proj.project_line(line, 1, tabular) {
                    assert!(!row.chars().any(char::is_control), "{row:?}");
                }
            }
        }
        proj.toggle_expand(2);
        for row in proj.project_line(lines[1], 2, false) {
            assert!(!row.chars().any(char::is_control), "{row:?}");
        }
    }

    #[test]
    fn clip_to_width_marks_cut_rows_and_respects_wide_characters() {
        assert_eq!(clip_to_width("abc".into(), 3), "abc");
        assert_eq!(clip_to_width("abcdef".into(), 4), "abc>");
        // 3 double-width chars = 6 columns; 5 columns leave room for 2 + '>'.
        assert_eq!(clip_to_width("日本語".into(), 5), "日本>");
        assert_eq!(
            clip_to_width("\x1b[31mabcdef".into(), 3),
            "\x1b[31mab\x1b[0m>"
        );
    }

    #[test]
    fn csv_columns_come_from_the_header_and_fit_their_values() {
        let mut proj = ProjectionEngine::new(DetectedFormat::Csv, false);
        let lines: [&[u8]; 3] = [b"name,age,city", b"alice,30,tokyo", b"bob,25,osaka"];
        proj.update_columns_from_lines(&lines);
        let cols: Vec<_> = proj
            .columns
            .iter()
            .map(|c| (c.name.as_str(), c.width))
            .collect();
        assert_eq!(cols, [("name", 5), ("age", 4), ("city", 5)]);
        assert_eq!(proj.project_line(lines[1], 2, true), ["alice│30  │tokyo│"]);
    }

    #[test]
    fn header_and_rows_share_the_pinned_first_display_order() {
        let mut proj = ProjectionEngine::new(DetectedFormat::JsonLines, false);
        let lines: [&[u8]; 1] = [br#"{"a":"1","b":"2","c":"3"}"#];
        proj.update_columns_from_lines(&lines);
        proj.columns[2].pinned = true;
        proj.columns[0].hidden = true;
        let order: Vec<_> = proj.display_columns().map(|c| c.name.as_str()).collect();
        assert_eq!(order, ["c", "b"]);
        assert_eq!(proj.header_text(None), "c   │b   │");
        assert_eq!(proj.project_line(lines[0], 1, true), ["3   │2   │"]);
    }

    #[test]
    fn csv_header_line_is_not_repeated_under_the_sticky_header() {
        let path =
            std::env::temp_dir().join(format!("rust-less-proj-csv-{}.csv", std::process::id()));
        std::fs::write(&path, "name,age\nalice,30\nbob,25\n").unwrap();
        let mut buf = Buffer::new(crate::buffer::Source::File(path.clone()));
        let mut proj = ProjectionEngine::new(DetectedFormat::Csv, false);
        proj.update_columns_from_lines(&[b"name,age", b"alice,30"]);
        let win = proj
            .render_window(&mut buf, WindowLines::From(1), 5, &table(80))
            .unwrap();
        assert_eq!(win.header, None);
        assert_eq!(win.rows[0], "name │age │", "no sticky header: line 1 stays");
        proj.sticky_header = true;
        let win = proj
            .render_window(&mut buf, WindowLines::From(1), 5, &table(80))
            .unwrap();
        assert_eq!(win.header.as_deref(), Some("name │age │"));
        assert_eq!(win.rows, ["alice│30  │", "bob  │25  │"]);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn expanded_json_has_no_trailing_comma() {
        let mut proj = ProjectionEngine::new(DetectedFormat::JsonLines, false);
        proj.toggle_expand(1);
        let rows = proj.project_line(br#"{"a":1,"b":2}"#, 1, false);
        assert_eq!(rows, ["{ /* line 1 */", "  \"a\": 1,", "  \"b\": 2", "}"]);
    }

    #[test]
    fn render_window_reports_the_last_displayed_line_under_a_header() {
        let path =
            std::env::temp_dir().join(format!("rust-less-proj-{}.jsonl", std::process::id()));
        let content: String = (1..=10).map(|i| format!("{{\"n\":{i}}}\n")).collect();
        std::fs::write(&path, content).unwrap();
        let mut buf = Buffer::new(crate::buffer::Source::File(path.clone()));
        let mut proj = ProjectionEngine::new(DetectedFormat::JsonLines, false);
        proj.update_columns_from_lines(&[br#"{"n":1}"#]);
        proj.sticky_header = true;

        let win = proj
            .render_window(&mut buf, WindowLines::From(1), 5, &table(80))
            .unwrap();
        assert!(win.header.is_some());
        assert_eq!(win.rows.len(), 4, "header takes one of the 5 rows");
        assert_eq!(win.bottom_line, Some(4));
        assert!(!win.at_eof);

        let win = proj
            .render_window(&mut buf, WindowLines::From(7), 5, &table(80))
            .unwrap();
        assert_eq!(win.bottom_line, Some(10));
        assert!(win.at_eof, "the window ends exactly at the last line");

        let mut only_even = crate::view::ViewIndex::filtered(
            crate::view::LineFilter::new(".n >= 9", false),
            DetectedFormat::JsonLines,
            Vec::new(),
            false,
        );
        let win = proj
            .render_window(
                &mut buf,
                WindowLines::View(&mut only_even, 0),
                5,
                &table(80),
            )
            .unwrap();
        assert_eq!(win.rows.len(), 2);
        assert_eq!(win.bottom_line, Some(10));
        assert!(win.at_eof);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_column_reads_the_same_field_for_cells_and_for_values() {
        // A quoted logfmt key names its column as written, quotes and all;
        // table cells and `field_value` (sort, statistics) must agree.
        let mut proj = ProjectionEngine::new(DetectedFormat::Logfmt, false);
        let line: &[u8] = br#""a"=1 b=2"#;
        proj.update_columns_from_lines(&[line]);
        let names: Vec<_> = proj.columns.iter().map(|c| c.name.clone()).collect();
        assert_eq!(names, ["\"a\"", "b"]);
        let mut spans = Vec::new();
        assert_eq!(
            proj.field_value("\"a\"", line, &mut spans).as_deref(),
            Some("1")
        );
        assert_eq!(
            proj.field_value("b", line, &mut spans).as_deref(),
            Some("2")
        );
        assert_eq!(proj.project_line(line, 1, true), ["1   │2   │"]);
        assert_eq!(proj.field_value("missing", line, &mut spans), None);
    }

    #[test]
    fn sideways_scroll_keeps_pinned_cells_in_place() {
        assert_eq!(scroll_keeping("ab|cdefgh".to_string(), 3, 2), "ab|efgh");
        assert_eq!(scroll_keeping("ab|cdefgh".to_string(), 0, 2), "|cdefgh");
        assert_eq!(scroll_keeping("ab|cd".to_string(), 3, 0), "ab|cd");
        // Escapes before the cut stay with the pinned part.
        assert_eq!(
            scroll_keeping("\x1b[1mab|cdef".to_string(), 3, 1),
            "\x1b[1mab|def"
        );
    }
}
