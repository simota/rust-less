//! Forward/backward line search across `buffer` (regex, or any line
//! predicate). The sticky last-pattern state for `n`/`N` lives in `command`.

use crate::buffer::Buffer;
use regex::Regex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Forward,
    Backward,
}

impl Direction {
    pub fn reversed(self) -> Direction {
        match self {
            Direction::Forward => Direction::Backward,
            Direction::Backward => Direction::Forward,
        }
    }
}

/// Finds the `count`-th line matching `pattern`, scanning in `direction`
/// starting at `start_line` (1-indexed). `inclusive` controls whether
/// `start_line` itself is a candidate match (true for a fresh `/`/`?`
/// search per §2 `search-forward`'s "starts at the first displayed line";
/// false for `n`/`N` repeats, which must not re-match the line already
/// landed on). `candidates` is `candidate_regex` of the pattern, if any:
/// it only makes the scan faster.
pub fn find(
    buffer: &mut Buffer,
    pattern: &Regex,
    candidates: Option<&Regex>,
    direction: Direction,
    start_line: usize,
    inclusive: bool,
    count: u64,
) -> Result<Option<usize>, String> {
    find_by(
        buffer,
        |raw| line_matches(raw, pattern),
        candidates,
        direction,
        start_line,
        inclusive,
        count,
    )
}

/// `find` with any line predicate (the structured selector search uses
/// this), so both kinds of search share one scan and one set of
/// start/inclusive/count rules. `candidates`, when given, must find a
/// match on every line `is_match` accepts (see `Buffer::scan_forward`).
#[inline]
pub fn find_by(
    buffer: &mut Buffer,
    mut is_match: impl FnMut(&[u8]) -> bool,
    candidates: Option<&Regex>,
    direction: Direction,
    start_line: usize,
    inclusive: bool,
    count: u64,
) -> Result<Option<usize>, String> {
    let count = count.max(1);
    let mut found = 0u64;
    let mut last_match = None;
    let mut visit = |n: usize, raw: &[u8]| {
        if is_match(raw) {
            found += 1;
            last_match = Some(n);
        }
        found >= count
    };
    match direction {
        Direction::Forward => {
            let from = if inclusive {
                start_line
            } else {
                start_line + 1
            };
            if from == 0 {
                // There is no line 0 (but an unopenable file still errors).
                buffer.ensure_lines_read(0)?;
                return Ok(None);
            }
            buffer.scan_forward(from, candidates, &mut visit)?;
        }
        Direction::Backward => {
            // Only lines at or above `start_line` are visited, so only those
            // need reading: if fewer exist, reading stops at EOF and `total`
            // is the true line count; otherwise `start` is the same for any
            // `total >= start_line`. A `?` near the top of a large file (or
            // a pipe still open) no longer waits for the whole input.
            buffer.ensure_lines_read(start_line)?;
            let total = buffer.lines_cached();
            if total == 0 {
                return Ok(None);
            }
            let start = if inclusive {
                start_line.min(total)
            } else {
                start_line.saturating_sub(1)
            };
            if start >= 1 {
                buffer.scan_backward(start, candidates, &mut visit);
            }
        }
    }
    Ok(last_match)
}

/// A regex that lets a scan find the lines `pattern` (compiled with the
/// same `case_insensitive`) matches a whole run of lines at a time: run
/// over newline-separated lines, it finds a match on every line on which
/// `pattern` finds one, so lines where it finds none can be skipped (see
/// `Buffer::scan_forward`). It is `pattern` in multi-line mode, where `^`
/// and `$` match at line boundaries exactly as they match at the ends of a
/// single line, and `\b` sees a newline as it sees the end of a line.
///
/// Returns `None` when no such regex can be given: when the pattern asserts
/// the start or end of the whole text (`\A`, `\z`, or `^`/`$` with
/// multi-line mode turned off inside it) or uses CRLF-aware anchors, whose
/// meaning changes between one line and a run of lines.
pub fn candidate_regex(pattern: &str, case_insensitive: bool) -> Option<Regex> {
    use regex_syntax::hir::Look;
    // (A `(?x)` pattern ending in a comment swallows the closing
    // parenthesis, fails to parse here and is simply scanned line by line.)
    let wrapped = format!("(?m:{pattern})");
    let hir = regex_syntax::ParserBuilder::new()
        .case_insensitive(case_insensitive)
        .build()
        .parse(&wrapped)
        .ok()?;
    let looks = hir.properties().look_set();
    if [Look::Start, Look::End, Look::StartCRLF, Look::EndCRLF]
        .into_iter()
        .any(|l| looks.contains(l))
    {
        return None;
    }
    regex::RegexBuilder::new(&wrapped)
        .case_insensitive(case_insensitive)
        .build()
        .ok()
}

#[inline]
pub fn line_matches(raw: &[u8], pattern: &Regex) -> bool {
    // Search over a lossy UTF-8 view; malformed bytes cannot participate in
    // a text match anyway, and no baseline scenario searches such content.
    // Valid lines (the norm) are checked with `str::from_utf8`, whose
    // word-at-a-time ASCII path is far cheaper than `from_utf8_lossy`'s
    // byte-at-a-time chunk walk; for a valid line both yield the same text.
    match std::str::from_utf8(raw) {
        Ok(text) => pattern.is_match(text),
        Err(_) => pattern.is_match(&String::from_utf8_lossy(raw)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::Source;
    use std::fs::File;
    use std::io::Write;
    use std::path::PathBuf;

    fn temp_file(contents: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "rust-less-search-test-{}-{}.txt",
            std::process::id(),
            rand_suffix()
        ));
        let mut f = File::create(&path).unwrap();
        f.write_all(contents.as_bytes()).unwrap();
        path
    }
    fn rand_suffix() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;
        nanos.wrapping_add(COUNTER.fetch_add(1, Ordering::Relaxed))
    }

    fn lines_fixture() -> String {
        let mut s = String::new();
        for n in 1..=200 {
            if n == 20 || n == 80 || n == 140 {
                s.push_str(&format!(
                    "{:03} line {} of 200 :: ALPHA_TOKEN filler\n",
                    n, n
                ));
            } else {
                s.push_str(&format!(
                    "{:03} line {} of 200 :: plain filler content\n",
                    n, n
                ));
            }
        }
        s
    }

    #[test]
    fn forward_search_lands_on_first_match_inclusive_of_start() {
        let path = temp_file(&lines_fixture());
        let mut buf = Buffer::new(Source::File(path.clone()));
        let re = Regex::new("ALPHA_TOKEN").unwrap();
        let found = find(&mut buf, &re, None, Direction::Forward, 1, true, 1).unwrap();
        assert_eq!(found, Some(20));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn repeat_search_sequence_matches_capture_evidence() {
        // search-forward-multi-match-repeat: /ALPHA_TOKEN -> 20; n -> 80; n -> 140; N -> 80.
        let path = temp_file(&lines_fixture());
        let mut buf = Buffer::new(Source::File(path.clone()));
        let re = Regex::new("ALPHA_TOKEN").unwrap();

        let m1 = find(&mut buf, &re, None, Direction::Forward, 1, true, 1)
            .unwrap()
            .unwrap();
        assert_eq!(m1, 20);
        let m2 = find(&mut buf, &re, None, Direction::Forward, m1, false, 1)
            .unwrap()
            .unwrap();
        assert_eq!(m2, 80);
        let m3 = find(&mut buf, &re, None, Direction::Forward, m2, false, 1)
            .unwrap()
            .unwrap();
        assert_eq!(m3, 140);
        // N reverses direction relative to the original forward search.
        let m4 = find(&mut buf, &re, None, Direction::Backward, m3, false, 1)
            .unwrap()
            .unwrap();
        assert_eq!(m4, 80);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn backward_search_from_eof() {
        let path = temp_file(&lines_fixture());
        let mut buf = Buffer::new(Source::File(path.clone()));
        let re = Regex::new("ALPHA_TOKEN").unwrap();
        let found = find(&mut buf, &re, None, Direction::Backward, 200, true, 1).unwrap();
        assert_eq!(found, Some(140));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn invalid_utf8_lines_are_matched_through_the_lossy_view() {
        let re = Regex::new("a\u{FFFD}b").unwrap();
        assert!(line_matches(b"xa\xffb", &re));
        assert!(!line_matches(b"xab", &re));
        let dot = Regex::new("^a.b$").unwrap();
        assert!(line_matches(b"a\xffb", &dot));
        assert!(line_matches("a\u{6f22}b".as_bytes(), &dot));
        assert!(!line_matches(b"a\xff\xfeb", &dot));
    }

    #[test]
    fn backward_search_reads_only_through_its_start_line() {
        let path = temp_file(&lines_fixture());
        let re = Regex::new("ALPHA_TOKEN").unwrap();
        // Scanned 64 bytes (about one line) at a time.
        let mut buf = Buffer::with_sizes(Source::File(path.clone()), 64, 128);
        assert_eq!(
            find(&mut buf, &re, None, Direction::Backward, 100, true, 1).unwrap(),
            Some(80)
        );
        assert!(
            (100..=102).contains(&buf.lines_cached()),
            "lines below the start unread"
        );
        assert_eq!(
            find(&mut buf, &re, None, Direction::Backward, 100, true, 2).unwrap(),
            Some(20)
        );
        assert_eq!(
            find(&mut buf, &re, None, Direction::Backward, 80, false, 1).unwrap(),
            Some(20)
        );
        // A start past EOF is clamped to the last line, as before.
        let mut buf = Buffer::new(Source::File(path.clone()));
        assert_eq!(
            find(&mut buf, &re, None, Direction::Backward, 10_000, true, 1).unwrap(),
            Some(140)
        );
        assert_eq!(
            find(&mut buf, &re, None, Direction::Backward, 10_000, false, 1).unwrap(),
            Some(140)
        );
        assert_eq!(
            find(&mut buf, &re, None, Direction::Backward, 0, false, 1).unwrap(),
            None
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn backward_search_on_a_partly_read_buffer_matches_a_fully_read_one() {
        // The fully read buffer is what backward search used to start from.
        let path = temp_file(&lines_fixture());
        let re = Regex::new("ALPHA_TOKEN").unwrap();
        let mut full = Buffer::new(Source::File(path.clone()));
        full.ensure_full_read().unwrap();
        for start in 0..=205 {
            for inclusive in [true, false] {
                for count in 0..=4 {
                    let mut lazy = Buffer::with_sizes(Source::File(path.clone()), 64, 128);
                    assert_eq!(
                        find(
                            &mut lazy,
                            &re,
                            None,
                            Direction::Backward,
                            start,
                            inclusive,
                            count
                        ),
                        find(
                            &mut full,
                            &re,
                            None,
                            Direction::Backward,
                            start,
                            inclusive,
                            count
                        ),
                        "start {start} inclusive {inclusive} count {count}"
                    );
                }
            }
        }
        let _ = std::fs::remove_file(path);
    }

    /// Lines (1-indexed) of `content` that `pattern` matches line by line:
    /// the oracle for scans that use a candidate regex.
    fn reference_matches(content: &[u8], pattern: &Regex) -> Vec<usize> {
        let mut lines: Vec<&[u8]> = content.split(|&b| b == b'\n').collect();
        if content.ends_with(b"\n") {
            lines.pop();
        }
        (1..=lines.len())
            .filter(|&n| line_matches(lines[n - 1], pattern))
            .collect()
    }

    const TRICKY_PATTERNS: &[&str] = &[
        "ERROR",
        "error",
        "^ERROR",
        "^$",
        "^",
        "$",
        "x*",
        "end$",
        r"\bid\b",
        r"a\sb",
        r"a\s*b",
        "[^z]+",
        "(?s)a.b",
        ".",
        r"\d{3}",
        r"(?i)Δ",
        "漢字",
        "\u{FFFD}",
        r"\r",
        r"\n",
        "(?-m)^ERROR",
        r"\AERROR",
        r"end\z",
        "(?R)end$",
        "(?x) ERROR # trailing comment",
        "ERROR|^info",
        "(ERR)(OR)",
    ];

    fn tricky_content() -> Vec<u8> {
        let mut c = Vec::new();
        let mut seed: u32 = 7;
        for i in 0..600u32 {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let line: &[u8] = match (seed >> 16) % 14 {
                0 => b"ERROR something failed",
                1 => b"info all good id 42",
                2 => b"",
                3 => b"a",
                4 => b"b and the end",
                5 => b"crlf line end\r",
                6 => b"bad \xff utf-8 a\xfeb ERROR",
                7 => "unicode \u{0394}elta 漢字 end".as_bytes(),
                8 => b"zzz",
                9 => b"aid identity idx 123",
                10 => b"   ",
                11 => b"something ERR OR",
                12 => b"a b",
                _ => b"plain text with no tokens",
            };
            c.extend_from_slice(line);
            if i % 50 == 7 {
                c.extend_from_slice(&[b'q'; 700]); // longer than small blocks
            }
            c.push(b'\n');
        }
        c.extend_from_slice(b"last ERROR end");
        c
    }

    #[test]
    fn candidate_scans_find_exactly_what_line_by_line_matching_finds() {
        let content = tricky_content();
        let path = temp_file(std::str::from_utf8(&content).unwrap_or(""));
        std::fs::write(&path, &content).unwrap();
        for &src in TRICKY_PATTERNS {
            for fold in [false, true] {
                let Ok(re) = regex::RegexBuilder::new(src).case_insensitive(fold).build() else {
                    continue;
                };
                let cand = candidate_regex(src, fold);
                let expected = reference_matches(&content, &re);
                let total = content.split(|&b| b == b'\n').count();
                for (scan, block) in [(1 << 18, 1 << 18), (64, 48), (7, 1)] {
                    let mut buf = Buffer::with_sizes(Source::File(path.clone()), scan, block);
                    for start in [0, 1, 2, 7, 300, total - 1, total, total + 3] {
                        for (inclusive, count) in [(true, 1), (false, 1), (true, 3)] {
                            for dir in [Direction::Forward, Direction::Backward] {
                                let want = match dir {
                                    Direction::Forward => {
                                        let from = if inclusive { start } else { start + 1 };
                                        let hits: Vec<_> = expected
                                            .iter()
                                            .filter(|&&n| from >= 1 && n >= from)
                                            .take(count as usize)
                                            .collect();
                                        hits.last().map(|&&n| n)
                                    }
                                    Direction::Backward => {
                                        let last = if inclusive {
                                            start.min(total)
                                        } else {
                                            start.saturating_sub(1)
                                        };
                                        let hits: Vec<_> = expected
                                            .iter()
                                            .rev()
                                            .filter(|&&n| n <= last)
                                            .take(count as usize)
                                            .collect();
                                        hits.last().map(|&&n| n)
                                    }
                                };
                                let got = find(
                                    &mut buf,
                                    &re,
                                    cand.as_ref(),
                                    dir,
                                    start,
                                    inclusive,
                                    count,
                                )
                                .unwrap();
                                assert_eq!(
                                    got, want,
                                    "{src:?} fold {fold} {dir:?} start {start} \
                                     inclusive {inclusive} count {count} block {block}"
                                );
                            }
                        }
                    }
                }
            }
        }
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn candidate_regex_declines_whole_text_anchors() {
        for src in [r"\Afoo", r"foo\z", "(?-m)^foo", "(?-m:foo$)", "(?R)foo$"] {
            assert!(candidate_regex(src, false).is_none(), "{src}");
        }
        for src in ["^foo", "foo$", r"\bfoo", "foo", "(?i)foo"] {
            assert!(candidate_regex(src, false).is_some(), "{src}");
        }
        assert!(candidate_regex("(unbalanced", false).is_none());
    }

    #[test]
    fn no_match_returns_none() {
        let path = temp_file(&lines_fixture());
        let mut buf = Buffer::new(Source::File(path.clone()));
        let re = Regex::new("NOPE_NOT_HERE").unwrap();
        let found = find(&mut buf, &re, None, Direction::Forward, 1, true, 1).unwrap();
        assert_eq!(found, None);
        let _ = std::fs::remove_file(path);
    }
}
