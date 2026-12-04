//! Detects the format of an input (JSON lines, CSV, TSV, logfmt, or plain
//! text) from its first lines.
//!
//! A format is chosen when at least `CONFIDENCE_THRESHOLD` of the non-blank
//! sampled lines look like it; the formats are tried in the order JSON
//! lines, TSV, CSV, logfmt, and plain text is the fallback.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DetectedFormat {
    #[default]
    PlainText,
    JsonLines,
    Csv,
    Tsv,
    Logfmt,
}

impl DetectedFormat {
    pub fn name(&self) -> &'static str {
        match self {
            Self::PlainText => "plain",
            Self::JsonLines => "jsonl",
            Self::Csv => "csv",
            Self::Tsv => "tsv",
            Self::Logfmt => "logfmt",
        }
    }

    pub fn is_structured(&self) -> bool {
        !matches!(self, Self::PlainText)
    }

    /// CSV and TSV: fields are positional, and the first line of the input
    /// is the header row that names them. (JSON-lines and logfmt fields
    /// carry their own keys.)
    pub fn has_header_line(&self) -> bool {
        matches!(self, Self::Csv | Self::Tsv)
    }

    pub fn next_cycle(&self) -> Self {
        match self {
            Self::PlainText => Self::JsonLines,
            Self::JsonLines => Self::Csv,
            Self::Csv => Self::Tsv,
            Self::Tsv => Self::Logfmt,
            Self::Logfmt => Self::PlainText,
        }
    }
}

/// How many leading lines `sniff` looks at; callers that sample an input
/// for detection (and for deriving its columns) read this many.
pub const SAMPLE_LINES: usize = 16;

/// Share of the non-blank sampled lines that must look like a format.
const CONFIDENCE_THRESHOLD: f64 = 0.80;

/// The format of an input whose first lines are `sample_lines` (only the
/// first `SAMPLE_LINES` are looked at).
pub fn sniff<B: AsRef<[u8]>>(sample_lines: &[B]) -> DetectedFormat {
    let sample = &sample_lines[..sample_lines.len().min(SAMPLE_LINES)];

    let mut json_hits = 0;
    let mut csv_comma_hits = 0;
    let mut csv_tab_hits = 0;
    let mut logfmt_hits = 0;
    let mut non_empty_lines = 0;

    // A delimited line counts only if it has as many delimiters as the
    // first line that has any.
    let mut first_comma_count: Option<usize> = None;
    let mut first_tab_count: Option<usize> = None;

    for line_ref in sample {
        let trimmed = line_ref.as_ref().trim_ascii();
        if trimmed.is_empty() {
            continue;
        }
        non_empty_lines += 1;

        if is_likely_json_line(trimmed) {
            json_hits += 1;
        }

        if is_likely_logfmt_line(trimmed) {
            logfmt_hits += 1;
        }

        let comma_count = trimmed.iter().filter(|&&b| b == b',').count();
        if comma_count > 0 && *first_comma_count.get_or_insert(comma_count) == comma_count {
            csv_comma_hits += 1;
        }

        let tab_count = trimmed.iter().filter(|&&b| b == b'\t').count();
        if tab_count > 0 && *first_tab_count.get_or_insert(tab_count) == tab_count {
            csv_tab_hits += 1;
        }
    }

    if non_empty_lines == 0 {
        return DetectedFormat::PlainText;
    }

    // Positive whenever there is a non-blank line, so a format with no
    // hits at all is never chosen.
    let thresh = (non_empty_lines as f64) * CONFIDENCE_THRESHOLD;

    if (json_hits as f64) >= thresh {
        return DetectedFormat::JsonLines;
    }

    if (csv_tab_hits as f64) >= thresh {
        return DetectedFormat::Tsv;
    }

    if (csv_comma_hits as f64) >= thresh {
        return DetectedFormat::Csv;
    }

    if (logfmt_hits as f64) >= thresh {
        return DetectedFormat::Logfmt;
    }

    DetectedFormat::PlainText
}

fn is_likely_json_line(line: &[u8]) -> bool {
    if line.len() < 2 {
        return false;
    }
    (line[0] == b'{' && line[line.len() - 1] == b'}')
        || (line[0] == b'[' && line[line.len() - 1] == b']')
}

fn is_likely_logfmt_line(line: &[u8]) -> bool {
    let mut equals_count = 0;
    let mut in_quote = false;
    let mut prev_char = b' ';

    for &b in line {
        if b == b'"' && prev_char != b'\\' {
            in_quote = !in_quote;
        } else if !in_quote && b == b'=' {
            equals_count += 1;
        }
        prev_char = b;
    }

    equals_count >= 2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_jsonlines() {
        let lines = vec![
            r#"{"ts":"2026-08-23T00:00:00Z","level":"info","msg":"service started"}"#,
            r#"{"ts":"2026-08-23T00:00:01Z","level":"warn","msg":"slow query","duration_ms":42}"#,
            r#"{"ts":"2026-08-23T00:00:02Z","level":"error","msg":"db failure","code":500}"#,
        ];
        assert_eq!(sniff(&lines), DetectedFormat::JsonLines);
    }

    #[test]
    fn detects_csv_with_consistent_commas() {
        let lines = vec![
            "id,name,role,department",
            "1,Alice,Engineer,Platform",
            "2,Bob,Manager,Operations",
            "3,Charlie,Designer,Product",
        ];
        assert_eq!(sniff(&lines), DetectedFormat::Csv);
    }

    #[test]
    fn detects_tsv() {
        let lines = vec![
            "id\tname\trole\tdepartment",
            "1\tAlice\tEngineer\tPlatform",
            "2\tBob\tManager\tOperations",
        ];
        assert_eq!(sniff(&lines), DetectedFormat::Tsv);
    }

    #[test]
    fn detects_logfmt() {
        let lines = vec![
            r#"ts=2026-08-23T00:00:00Z level=info msg="hello world" user_id=42"#,
            r#"ts=2026-08-23T00:00:01Z level=warn msg="retry attempt" attempt=3"#,
        ];
        assert_eq!(sniff(&lines), DetectedFormat::Logfmt);
    }

    #[test]
    fn plain_text_fallback_on_irregular_commas() {
        let lines = vec![
            "This is a normal paragraph, with some commas.",
            "Another line, perhaps, but irregular in count, structure, and type.",
            "No commas here.",
        ];
        assert_eq!(sniff(&lines), DetectedFormat::PlainText);
    }
}
