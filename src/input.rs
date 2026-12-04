//! Decodes crossterm key events into a logical `Action`, accumulating a
//! numeric prefix (digits typed before a command char) and the multi-key
//! sequences: `:` commands, `ZZ`, `ESC-` commands, `m`/`'` marks, `-`
//! options, the `/` `?` `&` `:w` `:e` text prompts, and column mode (`x`).
//! `cli::KEYS_HELP` is the user-facing list of keys.
//!
//! Arrow/PageUp/PageDown map directly onto the same `Action`s as
//! j/k/b/f (§2 `nav-arrow-pgup-pgdn-bindings`) — a declared divergence from
//! terminfo-driven binding (crossterm already decodes named keys), see
//! docs/RECONSTRUCTION_SPEC.md §4.
//!
//! Window/half-window/goto commands carry `Option<u64>` rather than a
//! resolved magnitude: their default (window height, sticky half-window,
//! first/last line) depends on terminal size and `command`'s sticky state,
//! neither of which this module knows about — resolution happens in
//! `command`. Single-line scroll (`j`/`k`) and search-repeat/next-file
//! counts default to a size-independent `1`, so they resolve their default
//! here.

use crate::search::Direction;
use crossterm::event::{KeyCode, KeyModifiers};

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    ScrollLines(i64),
    /// (explicit count, forward?)
    ScrollWindow(Option<u64>, bool),
    /// (explicit count, forward?)
    ScrollHalfWindow(Option<u64>, bool),
    GotoLine(Option<u64>),
    GotoLast(Option<u64>),
    SearchInput(String, Direction, u64),
    FilterInput(String),
    RepeatSearch(u64),
    RepeatSearchReverse(u64),
    NextFile(u64),
    PrevFile(u64),
    ToggleTabular,
    ToggleExpand,
    ToggleStickyHeader,
    ToggleFormat,
    /// `x`: column mode starts (it ends inside the decoder: `q`, `x`, Esc).
    EnterColumnMode,
    PrevColumn,
    NextColumn,
    PinColumn,
    HideColumn,
    SortColumn,
    /// Column mode `i`: value statistics of the focused column.
    ColumnStats,
    /// `F`: keep reading as the input grows.
    Follow,
    /// `m<c>`.
    SetMark(char),
    /// `'<c>`; `''` (the `'` character) goes back to the previous position.
    GotoMark(char),
    /// `h`.
    Help,
    /// `-<c>`: toggle option `c` (`N`, `S`, `i`, `I`).
    ToggleOption(char),
    /// (explicit count, rightward?): Right/Left, ESC-) / ESC-(.
    HScroll(Option<u64>, bool),
    /// `:w path` (`force` for `:w!`).
    SaveView {
        path: String,
        force: bool,
    },
    /// `ESC-{`: back to the first column.
    HScrollHome,
    /// `ESC-}`: far enough right to show the end of the longest line.
    HScrollEnd,
    /// `N%` / `Np`: N percent into the file (or the view).
    GotoPercent(Option<u64>),
    /// `=` / `^G` / `:f`: where the view is and what is applied to it.
    FileInfo,
    /// `R`: discard what was read and read the file again.
    Reload,
    /// `v`: open the file in the editor at the top line.
    Edit,
    /// `:e path`: open another file.
    Examine(String),
    /// `N:x`: go to file N (the first file without N).
    GotoFile(Option<u64>),
    Quit,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Decoded {
    /// A complete command ready to execute.
    Action(Action),
    /// Input state changed but no command is ready yet (mid-prefix, typing
    /// a search pattern, first half of `ZZ`, first half of `:x`, ESC seen).
    Redraw,
    /// Key had no effect (unmapped key with no pending state).
    Nothing,
}

#[derive(Debug, Clone, PartialEq)]
enum Mode {
    Normal,
    EscPending,
    ZPending,
    Colon,
    Pattern {
        dir: Direction,
        buf: String,
        count: u64,
    },
    FilterPattern {
        buf: String,
    },
    /// `:w` typed: reading the file name.
    SavePath {
        buf: String,
    },
    /// `:e` typed: reading the file name.
    ExaminePath {
        buf: String,
    },
    /// `m` typed: the next letter names the mark.
    MarkSet,
    /// `'` typed: the next letter names the mark.
    MarkGoto,
    /// `-` typed: the next letter names the option.
    Dash,
    /// Column mode (`x`). The focused column itself lives in `command`,
    /// which knows how many columns exist.
    Column,
}

pub struct Decoder {
    prefix: String,
    mode: Mode,
}

impl Default for Decoder {
    fn default() -> Self {
        Decoder {
            prefix: String::new(),
            mode: Mode::Normal,
        }
    }
}

impl Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Live text to show on the prompt row while a multi-key command is
    /// still being typed, or `None` if there is nothing to preview.
    pub fn preview(&self) -> Option<String> {
        match &self.mode {
            Mode::Pattern { dir, buf, .. } => {
                let lead = match dir {
                    Direction::Forward => '/',
                    Direction::Backward => '?',
                };
                Some(format!("{}{}", lead, buf))
            }
            Mode::FilterPattern { buf } => Some(format!("&{}", buf)),
            Mode::SavePath { buf } => Some(format!(":w{}", buf)),
            Mode::ExaminePath { buf } => Some(format!("Examine: {}", buf)),
            Mode::MarkSet => Some("mark: ".to_string()),
            Mode::MarkGoto => Some("goto mark: ".to_string()),
            Mode::Dash => Some("-".to_string()),
            Mode::Colon => Some(format!("{}:", self.prefix)),
            Mode::Normal if !self.prefix.is_empty() => Some(self.prefix.clone()),
            _ => None,
        }
    }

    /// True while column mode (`x`) is active; `command` draws its status.
    pub fn in_column_mode(&self) -> bool {
        self.mode == Mode::Column
    }

    /// Resolves the prefix to a concrete count, default `1` when absent or
    /// explicitly `0` (used by commands whose default doesn't depend on
    /// terminal size: line-scroll, search-repeat, next/prev-file).
    fn take_count(&mut self) -> u64 {
        let n = self.prefix.parse::<u64>().unwrap_or(0);
        self.prefix.clear();
        if n == 0 { 1 } else { n }
    }

    /// Like `take_count`, but preserves the "no explicit prefix" signal as
    /// `None` for commands whose default is resolved by the caller
    /// (window height, sticky half-window, first/last line). `0` is folded
    /// into `None` too — §2 `nav-numeric-prefix`: `0g` clamps to line 1
    /// exactly like a bare `g`, it is not an explicit "line 0" target.
    fn take_optional_count(&mut self) -> Option<u64> {
        if self.prefix.is_empty() {
            return None;
        }
        let n = self.prefix.parse::<u64>().unwrap_or(0);
        self.prefix.clear();
        if n == 0 { None } else { Some(n) }
    }

    /// `j`/`k` and their aliases: `ScrollLines` by the count (default 1),
    /// forward or backward. A count beyond `i64` is the largest one.
    fn scroll_lines(&mut self, forward: bool) -> Action {
        let n = i64::try_from(self.take_count()).unwrap_or(i64::MAX);
        Action::ScrollLines(if forward { n } else { -n })
    }

    pub fn feed(&mut self, code: KeyCode, modifiers: KeyModifiers) -> Decoded {
        let ctrl = modifiers.contains(KeyModifiers::CONTROL);

        match &mut self.mode {
            Mode::Pattern { buf, .. }
            | Mode::FilterPattern { buf }
            | Mode::SavePath { buf }
            | Mode::ExaminePath { buf } => {
                return match edit_line(buf, code) {
                    LineEdit::Editing => Decoded::Redraw,
                    LineEdit::Cancel => {
                        self.mode = Mode::Normal;
                        Decoded::Redraw
                    }
                    LineEdit::Submit => match std::mem::replace(&mut self.mode, Mode::Normal) {
                        Mode::Pattern { dir, buf, count } => {
                            Decoded::Action(Action::SearchInput(buf, dir, count))
                        }
                        Mode::FilterPattern { buf } => Decoded::Action(Action::FilterInput(buf)),
                        Mode::SavePath { buf } => {
                            let (force, path) = match buf.strip_prefix('!') {
                                Some(rest) => (true, rest),
                                None => (false, buf.as_str()),
                            };
                            Decoded::Action(Action::SaveView {
                                path: path.trim().to_string(),
                                force,
                            })
                        }
                        Mode::ExaminePath { buf } => {
                            Decoded::Action(Action::Examine(buf.trim().to_string()))
                        }
                        _ => unreachable!("matched a text-entry mode above"),
                    },
                };
            }
            Mode::Column => match code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('x') => {
                    self.mode = Mode::Normal;
                    return Decoded::Redraw;
                }
                KeyCode::Char('h') | KeyCode::Left => return Decoded::Action(Action::PrevColumn),
                KeyCode::Char('l') | KeyCode::Right => return Decoded::Action(Action::NextColumn),
                KeyCode::Char('p') => return Decoded::Action(Action::PinColumn),
                KeyCode::Char('.') => return Decoded::Action(Action::HideColumn),
                KeyCode::Char('s') => return Decoded::Action(Action::SortColumn),
                KeyCode::Char('i') => return Decoded::Action(Action::ColumnStats),
                _ => return Decoded::Redraw,
            },
            Mode::MarkSet | Mode::MarkGoto | Mode::Dash => {
                let mode = std::mem::replace(&mut self.mode, Mode::Normal);
                self.prefix.clear();
                let KeyCode::Char(c) = code else {
                    return Decoded::Redraw;
                };
                return match mode {
                    Mode::MarkSet if c.is_ascii_lowercase() => Decoded::Action(Action::SetMark(c)),
                    Mode::MarkGoto if c.is_ascii_lowercase() || c == '\'' => {
                        Decoded::Action(Action::GotoMark(c))
                    }
                    Mode::Dash => Decoded::Action(Action::ToggleOption(c)),
                    _ => Decoded::Redraw,
                };
            }
            Mode::Colon => {
                self.mode = Mode::Normal;
                if code == KeyCode::Char('x') {
                    return Decoded::Action(Action::GotoFile(self.take_optional_count()));
                }
                let count = self.take_count();
                return match code {
                    KeyCode::Char('f') => Decoded::Action(Action::FileInfo),
                    KeyCode::Char('e') => {
                        self.mode = Mode::ExaminePath { buf: String::new() };
                        Decoded::Redraw
                    }
                    KeyCode::Char('n') => Decoded::Action(Action::NextFile(count)),
                    KeyCode::Char('p') => Decoded::Action(Action::PrevFile(count)),
                    KeyCode::Char('q') | KeyCode::Char('Q') => Decoded::Action(Action::Quit),
                    KeyCode::Char('w') => {
                        self.mode = Mode::SavePath { buf: String::new() };
                        Decoded::Redraw
                    }
                    _ => Decoded::Redraw,
                };
            }
            Mode::EscPending => {
                self.mode = Mode::Normal;
                return match code {
                    KeyCode::Char('v') => {
                        Decoded::Action(Action::ScrollWindow(self.take_optional_count(), false))
                    }
                    KeyCode::Char('<') => {
                        Decoded::Action(Action::GotoLine(self.take_optional_count()))
                    }
                    KeyCode::Char('>') => {
                        Decoded::Action(Action::GotoLast(self.take_optional_count()))
                    }
                    KeyCode::Char(')') => {
                        Decoded::Action(Action::HScroll(self.take_optional_count(), true))
                    }
                    KeyCode::Char('(') => {
                        Decoded::Action(Action::HScroll(self.take_optional_count(), false))
                    }
                    KeyCode::Char('{') => Decoded::Action(Action::HScrollHome),
                    KeyCode::Char('}') => Decoded::Action(Action::HScrollEnd),
                    _ => Decoded::Redraw,
                };
            }
            Mode::ZPending => {
                self.mode = Mode::Normal;
                return match code {
                    KeyCode::Char('Z') => Decoded::Action(Action::Quit),
                    _ => Decoded::Nothing,
                };
            }
            Mode::Normal => {}
        }

        if let KeyCode::Char(c) = code
            && c.is_ascii_digit()
            && !ctrl
        {
            self.prefix.push(c);
            return Decoded::Redraw;
        }

        if ctrl && let KeyCode::Char(c) = code {
            let action = match c {
                'n' | 'e' | 'j' => Some(self.scroll_lines(true)),
                'y' | 'p' | 'k' => Some(self.scroll_lines(false)),
                'v' | 'f' => Some(Action::ScrollWindow(self.take_optional_count(), true)),
                'b' => Some(Action::ScrollWindow(self.take_optional_count(), false)),
                'd' => Some(Action::ScrollHalfWindow(self.take_optional_count(), true)),
                'u' => Some(Action::ScrollHalfWindow(self.take_optional_count(), false)),
                'g' => Some(Action::FileInfo),
                'l' | 'r' => {
                    self.prefix.clear();
                    return Decoded::Redraw; // repaint
                }
                _ => None,
            };
            return match action {
                Some(a) => Decoded::Action(a),
                None => {
                    self.prefix.clear();
                    Decoded::Nothing
                }
            };
        }

        let result = match code {
            KeyCode::Char('j') | KeyCode::Char('e') | KeyCode::Down | KeyCode::Enter => {
                Some(self.scroll_lines(true))
            }
            KeyCode::Char('k') | KeyCode::Char('y') | KeyCode::Up => Some(self.scroll_lines(false)),
            KeyCode::Char(' ') | KeyCode::PageDown | KeyCode::Char('f') => {
                Some(Action::ScrollWindow(self.take_optional_count(), true))
            }
            KeyCode::Char('b') | KeyCode::PageUp => {
                Some(Action::ScrollWindow(self.take_optional_count(), false))
            }
            KeyCode::Char('d') => Some(Action::ScrollHalfWindow(self.take_optional_count(), true)),
            KeyCode::Char('u') => Some(Action::ScrollHalfWindow(self.take_optional_count(), false)),
            KeyCode::Char('g') | KeyCode::Char('<') => {
                Some(Action::GotoLine(self.take_optional_count()))
            }
            KeyCode::Char('G') | KeyCode::Char('>') => {
                Some(Action::GotoLast(self.take_optional_count()))
            }
            KeyCode::Char('n') => Some(Action::RepeatSearch(self.take_count())),
            KeyCode::Char('N') => Some(Action::RepeatSearchReverse(self.take_count())),
            KeyCode::Char('c') => Some(Action::ToggleTabular),
            KeyCode::Char('s') => Some(Action::ToggleFormat),
            KeyCode::Char('z') => Some(Action::ToggleExpand),
            KeyCode::Char('H') => Some(Action::ToggleStickyHeader),
            KeyCode::Char('x') => {
                self.mode = Mode::Column;
                Some(Action::EnterColumnMode)
            }
            KeyCode::Char('F') => {
                self.prefix.clear();
                Some(Action::Follow)
            }
            KeyCode::Char('h') => {
                self.prefix.clear();
                Some(Action::Help)
            }
            KeyCode::Char('p') | KeyCode::Char('%') => {
                Some(Action::GotoPercent(self.take_optional_count()))
            }
            KeyCode::Char('=') => Some(Action::FileInfo),
            KeyCode::Char('R') => Some(Action::Reload),
            KeyCode::Char('v') => Some(Action::Edit),
            KeyCode::Char('r') => {
                self.prefix.clear();
                return Decoded::Redraw; // repaint
            }
            KeyCode::Right => Some(Action::HScroll(self.take_optional_count(), true)),
            KeyCode::Left => Some(Action::HScroll(self.take_optional_count(), false)),
            KeyCode::Char('q') | KeyCode::Char('Q') => Some(Action::Quit),
            _ => None,
        };
        if let Some(a) = result {
            return Decoded::Action(a);
        }

        match code {
            KeyCode::Char('&') => {
                self.mode = Mode::FilterPattern { buf: String::new() };
                Decoded::Redraw
            }
            KeyCode::Char('/') => {
                let count = self.take_count();
                self.mode = Mode::Pattern {
                    dir: Direction::Forward,
                    buf: String::new(),
                    count,
                };
                Decoded::Redraw
            }
            KeyCode::Char('?') => {
                let count = self.take_count();
                self.mode = Mode::Pattern {
                    dir: Direction::Backward,
                    buf: String::new(),
                    count,
                };
                Decoded::Redraw
            }
            KeyCode::Char(':') => {
                self.mode = Mode::Colon;
                Decoded::Redraw
            }
            KeyCode::Char('m') => {
                self.mode = Mode::MarkSet;
                Decoded::Redraw
            }
            KeyCode::Char('\'') => {
                self.mode = Mode::MarkGoto;
                Decoded::Redraw
            }
            KeyCode::Char('-') => {
                self.mode = Mode::Dash;
                Decoded::Redraw
            }
            KeyCode::Char('Z') => {
                self.mode = Mode::ZPending;
                Decoded::Redraw
            }
            KeyCode::Esc => {
                self.mode = Mode::EscPending;
                Decoded::Redraw
            }
            _ => {
                if !self.prefix.is_empty() {
                    self.prefix.clear();
                    Decoded::Redraw
                } else {
                    Decoded::Nothing
                }
            }
        }
    }
}

enum LineEdit {
    Editing,
    Submit,
    Cancel,
}

/// Shared line editing for the text prompts (`/`, `?`, `&`, `:w`, `:e`): Enter submits,
/// Esc cancels, Backspace deletes, characters append, other keys are
/// ignored.
fn edit_line(buf: &mut String, code: KeyCode) -> LineEdit {
    match code {
        KeyCode::Enter => return LineEdit::Submit,
        KeyCode::Esc => return LineEdit::Cancel,
        KeyCode::Backspace => {
            buf.pop();
        }
        KeyCode::Char(c) => buf.push(c),
        _ => {}
    }
    LineEdit::Editing
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(c: char) -> (KeyCode, KeyModifiers) {
        (KeyCode::Char(c), KeyModifiers::NONE)
    }
    fn ctrl(c: char) -> (KeyCode, KeyModifiers) {
        (KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    #[test]
    fn bare_j_defaults_to_one() {
        let mut d = Decoder::new();
        let (c, m) = key('j');
        assert_eq!(d.feed(c, m), Decoded::Action(Action::ScrollLines(1)));
    }

    #[test]
    fn multi_digit_prefix_applies_to_next_command() {
        let mut d = Decoder::new();
        for c in "50".chars() {
            let (c, m) = key(c);
            assert_eq!(d.feed(c, m), Decoded::Redraw);
        }
        let (c, m) = key('j');
        assert_eq!(d.feed(c, m), Decoded::Action(Action::ScrollLines(50)));
    }

    #[test]
    fn prefix_is_consumed_and_does_not_leak_to_next_command() {
        let mut d = Decoder::new();
        for c in "5".chars() {
            let (c, m) = key(c);
            d.feed(c, m);
        }
        let (c, m) = key('d');
        assert_eq!(
            d.feed(c, m),
            Decoded::Action(Action::ScrollHalfWindow(Some(5), true))
        );
        let (c, m) = key('u');
        assert_eq!(
            d.feed(c, m),
            Decoded::Action(Action::ScrollHalfWindow(None, false))
        );
    }

    #[test]
    fn zero_prefix_on_goto_is_treated_as_default_not_explicit_zero() {
        let mut d = Decoder::new();
        let (c, m) = key('0');
        d.feed(c, m);
        let (c, m) = key('g');
        assert_eq!(d.feed(c, m), Decoded::Action(Action::GotoLine(None)));
    }

    #[test]
    fn huge_numeric_prefix_parses_without_overflow_panic() {
        let mut d = Decoder::new();
        for c in "999999999999".chars() {
            let (c, m) = key(c);
            d.feed(c, m);
        }
        let (c, m) = key('g');
        assert_eq!(
            d.feed(c, m),
            Decoded::Action(Action::GotoLine(Some(999999999999)))
        );
    }

    #[test]
    fn a_line_count_beyond_i64_keeps_its_direction() {
        let mut d = Decoder::new();
        feed_all(&mut d, "9999999999999999999");
        let (c, m) = key('j');
        assert_eq!(d.feed(c, m), Decoded::Action(Action::ScrollLines(i64::MAX)));
        feed_all(&mut d, "9999999999999999999");
        let (c, m) = key('k');
        assert_eq!(
            d.feed(c, m),
            Decoded::Action(Action::ScrollLines(-i64::MAX))
        );
    }

    #[test]
    fn colon_n_with_prefix_produces_count() {
        let mut d = Decoder::new();
        let (c, m) = key('2');
        d.feed(c, m);
        let (c, m) = key(':');
        assert_eq!(d.feed(c, m), Decoded::Redraw);
        let (c, m) = key('n');
        assert_eq!(d.feed(c, m), Decoded::Action(Action::NextFile(2)));
    }

    #[test]
    fn zz_quits_only_on_second_z() {
        let mut d = Decoder::new();
        let (c, m) = key('Z');
        assert_eq!(d.feed(c, m), Decoded::Redraw);
        let (c, m) = key('Z');
        assert_eq!(d.feed(c, m), Decoded::Action(Action::Quit));
    }

    #[test]
    fn single_z_then_other_key_does_not_quit() {
        let mut d = Decoder::new();
        let (c, m) = key('Z');
        d.feed(c, m);
        let (c, m) = key('j');
        assert_eq!(d.feed(c, m), Decoded::Nothing);
    }

    #[test]
    fn search_pattern_accumulates_until_enter() {
        let mut d = Decoder::new();
        let (c, m) = key('/');
        assert_eq!(d.feed(c, m), Decoded::Redraw);
        for ch in "SOLO_NEEDLE".chars() {
            let (c, m) = key(ch);
            assert_eq!(d.feed(c, m), Decoded::Redraw);
        }
        assert_eq!(d.preview(), Some("/SOLO_NEEDLE".to_string()));
        let (c, m) = (KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            d.feed(c, m),
            Decoded::Action(Action::SearchInput(
                "SOLO_NEEDLE".to_string(),
                Direction::Forward,
                1
            ))
        );
    }

    #[test]
    fn arrow_and_pgup_pgdn_alias_j_k_b_f() {
        let mut d = Decoder::new();
        assert_eq!(
            d.feed(KeyCode::Down, KeyModifiers::NONE),
            Decoded::Action(Action::ScrollLines(1))
        );
        assert_eq!(
            d.feed(KeyCode::Up, KeyModifiers::NONE),
            Decoded::Action(Action::ScrollLines(-1))
        );
        assert_eq!(
            d.feed(KeyCode::PageDown, KeyModifiers::NONE),
            Decoded::Action(Action::ScrollWindow(None, true))
        );
        assert_eq!(
            d.feed(KeyCode::PageUp, KeyModifiers::NONE),
            Decoded::Action(Action::ScrollWindow(None, false))
        );
    }

    #[test]
    fn ctrl_n_aliases_forward_line() {
        let mut d = Decoder::new();
        let (c, m) = ctrl('n');
        assert_eq!(d.feed(c, m), Decoded::Action(Action::ScrollLines(1)));
    }

    #[test]
    fn window_scroll_with_explicit_count_does_not_touch_sticky_half_window() {
        let mut d = Decoder::new();
        for c in "10".chars() {
            let (c, m) = key(c);
            d.feed(c, m);
        }
        let (c, m) = key('f');
        assert_eq!(
            d.feed(c, m),
            Decoded::Action(Action::ScrollWindow(Some(10), true))
        );
    }

    #[test]
    fn column_mode_emits_column_actions_until_q() {
        let mut d = Decoder::new();
        let (c, m) = key('x');
        assert_eq!(d.feed(c, m), Decoded::Action(Action::EnterColumnMode));
        assert!(d.in_column_mode());
        assert_eq!(d.preview(), None, "command draws the column status");
        assert_eq!(
            d.feed(KeyCode::Right, KeyModifiers::NONE),
            Decoded::Action(Action::NextColumn)
        );
        let (c, m) = key('h');
        assert_eq!(d.feed(c, m), Decoded::Action(Action::PrevColumn));
        let (c, m) = key('q');
        assert_eq!(d.feed(c, m), Decoded::Redraw);
        assert!(!d.in_column_mode());
        let (c, m) = key('q');
        assert_eq!(d.feed(c, m), Decoded::Action(Action::Quit));
    }

    #[test]
    fn filter_prompt_edits_like_the_search_prompt() {
        let mut d = Decoder::new();
        for ch in "&ab".chars() {
            let (c, m) = key(ch);
            d.feed(c, m);
        }
        d.feed(KeyCode::Backspace, KeyModifiers::NONE);
        assert_eq!(d.preview(), Some("&a".to_string()));
        assert_eq!(
            d.feed(KeyCode::Enter, KeyModifiers::NONE),
            Decoded::Action(Action::FilterInput("a".to_string()))
        );
        let (c, m) = key('/');
        d.feed(c, m);
        assert_eq!(d.feed(KeyCode::Esc, KeyModifiers::NONE), Decoded::Redraw);
        assert_eq!(d.preview(), None, "Esc cancels the prompt");
    }

    fn feed_all(d: &mut Decoder, keys: &str) -> Decoded {
        let mut last = Decoded::Nothing;
        for c in keys.chars() {
            let code = if c == '\n' {
                KeyCode::Enter
            } else {
                KeyCode::Char(c)
            };
            last = d.feed(code, KeyModifiers::NONE);
        }
        last
    }

    #[test]
    fn new_commands_decode() {
        let mut d = Decoder::new();
        assert_eq!(feed_all(&mut d, "F"), Decoded::Action(Action::Follow));
        assert_eq!(feed_all(&mut d, "h"), Decoded::Action(Action::Help));
        assert_eq!(
            feed_all(&mut d, "ma"),
            Decoded::Action(Action::SetMark('a'))
        );
        assert_eq!(
            feed_all(&mut d, "'b"),
            Decoded::Action(Action::GotoMark('b'))
        );
        assert_eq!(
            feed_all(&mut d, "''"),
            Decoded::Action(Action::GotoMark('\''))
        );
        assert_eq!(feed_all(&mut d, "mZ"), Decoded::Redraw, "marks are a-z");
        assert_eq!(
            feed_all(&mut d, "-S"),
            Decoded::Action(Action::ToggleOption('S'))
        );
        assert_eq!(
            feed_all(&mut d, ":w out.log\n"),
            Decoded::Action(Action::SaveView {
                path: "out.log".to_string(),
                force: false
            })
        );
        assert_eq!(
            feed_all(&mut d, ":w! out.log\n"),
            Decoded::Action(Action::SaveView {
                path: "out.log".to_string(),
                force: true
            })
        );
        assert_eq!(
            d.feed(KeyCode::Right, KeyModifiers::NONE),
            Decoded::Action(Action::HScroll(None, true))
        );
        feed_all(&mut d, "8");
        assert_eq!(
            d.feed(KeyCode::Left, KeyModifiers::NONE),
            Decoded::Action(Action::HScroll(Some(8), false))
        );
        d.feed(KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(
            feed_all(&mut d, ")"),
            Decoded::Action(Action::HScroll(None, true))
        );
        feed_all(&mut d, "x");
        assert_eq!(feed_all(&mut d, "i"), Decoded::Action(Action::ColumnStats));
        assert_eq!(feed_all(&mut d, "s"), Decoded::Action(Action::SortColumn));
    }

    fn feed_keys(d: &mut Decoder, keys: &str) -> Decoded {
        let mut last = Decoded::Nothing;
        for ch in keys.chars() {
            last = d.feed(KeyCode::Char(ch), KeyModifiers::NONE);
        }
        last
    }

    #[test]
    fn percent_info_reload_edit_and_repaint_keys() {
        let mut d = Decoder::new();
        assert_eq!(
            feed_keys(&mut d, "50%"),
            Decoded::Action(Action::GotoPercent(Some(50)))
        );
        assert_eq!(
            feed_keys(&mut d, "p"),
            Decoded::Action(Action::GotoPercent(None))
        );
        assert_eq!(feed_keys(&mut d, "="), Decoded::Action(Action::FileInfo));
        assert_eq!(
            d.feed(KeyCode::Char('g'), KeyModifiers::CONTROL),
            Decoded::Action(Action::FileInfo)
        );
        assert_eq!(feed_keys(&mut d, "R"), Decoded::Action(Action::Reload));
        assert_eq!(feed_keys(&mut d, "v"), Decoded::Action(Action::Edit));
        assert_eq!(feed_keys(&mut d, "r"), Decoded::Redraw);
        assert_eq!(
            d.feed(KeyCode::Char('l'), KeyModifiers::CONTROL),
            Decoded::Redraw
        );
        d.feed(KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(feed_keys(&mut d, "{"), Decoded::Action(Action::HScrollHome));
        d.feed(KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(feed_keys(&mut d, "}"), Decoded::Action(Action::HScrollEnd));
    }

    #[test]
    fn colon_examine_first_file_and_info() {
        let mut d = Decoder::new();
        assert_eq!(
            feed_keys(&mut d, ":x"),
            Decoded::Action(Action::GotoFile(None))
        );
        assert_eq!(
            feed_keys(&mut d, "3:x"),
            Decoded::Action(Action::GotoFile(Some(3)))
        );
        assert_eq!(feed_keys(&mut d, ":f"), Decoded::Action(Action::FileInfo));
        feed_keys(&mut d, ":eother.log");
        assert_eq!(d.preview(), Some("Examine: other.log".to_string()));
        assert_eq!(
            d.feed(KeyCode::Enter, KeyModifiers::NONE),
            Decoded::Action(Action::Examine("other.log".to_string()))
        );
    }
}
