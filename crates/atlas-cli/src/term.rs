//! Plain, aligned terminal output. Colour, truncation and the progress line
//! are only for people: they turn off when the output goes elsewhere.

use std::io::{BufRead, IsTerminal, Write};

use crate::Failure;
use atlas_core::backends::Progress;
use atlas_core::i18n::{gettext, pgettext, tr};
use atlas_core::operation::Operation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Plain,
    Bold,
    Dim,
    Good,
    Accent,
    Bad,
}

/// One table cell.
#[derive(Debug, Clone)]
pub struct Cell {
    pub text: String,
    pub style: Style,
}

pub fn cell(text: impl AsRef<str>, style: Style) -> Cell {
    Cell {
        text: clean(text.as_ref()),
        style,
    }
}

/// `text` on one line without control characters: store metadata must not be
/// able to send escape sequences to the terminal.
pub fn clean(text: &str) -> String {
    text.split(char::is_whitespace)
        .filter(|w| !w.is_empty())
        .map(|w| w.chars().filter(|c| !c.is_control()).collect::<String>())
        .collect::<Vec<_>>()
        .join(" ")
}

/// `text` without control characters except line breaks, for sentences that
/// contain names or messages from elsewhere.
fn printable(text: &str) -> String {
    text.chars()
        .filter(|c| *c == '\n' || !c.is_control())
        .collect()
}

/// Where the output goes and how it may look.
#[derive(Debug, Clone, Copy)]
pub struct Term {
    /// Someone can answer questions.
    pub interactive: bool,
    color: bool,
    error_color: bool,
    /// Columns to stay within; `None` when the output is not a terminal.
    width: Option<usize>,
    /// Columns of the terminal progress is drawn on.
    progress: Option<usize>,
}

impl Term {
    pub fn detect() -> Self {
        let color = std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
            && std::env::var_os("TERM").is_none_or(|v| v != "dumb");
        let (out, err) = (std::io::stdout(), std::io::stderr());
        let columns = |size: Option<rustix::termios::Winsize>| {
            size.map(|s| usize::from(s.ws_col))
                .filter(|c| *c >= 20)
                .unwrap_or(80)
        };
        Self {
            interactive: std::io::stdin().is_terminal() && err.is_terminal(),
            color: color && out.is_terminal(),
            error_color: color && err.is_terminal(),
            width: out
                .is_terminal()
                .then(|| columns(rustix::termios::tcgetwinsize(&out).ok())),
            progress: err
                .is_terminal()
                .then(|| columns(rustix::termios::tcgetwinsize(&err).ok())),
        }
    }

    /// Output without a terminal.
    #[cfg(test)]
    pub fn plain() -> Self {
        Self {
            interactive: false,
            color: false,
            error_color: false,
            width: None,
            progress: None,
        }
    }

    /// Prints to standard output. A closed pipe (`atlas list | head`) ends
    /// the program quietly.
    pub fn print(&self, text: &str) {
        let mut out = std::io::stdout().lock();
        if out
            .write_all(text.as_bytes())
            .and_then(|()| out.flush())
            .is_err()
        {
            std::process::exit(0);
        }
    }

    pub fn line(&self, text: &str) {
        self.print(&format!("{text}\n"));
    }

    /// A finished step.
    pub fn done(&self, text: &str) {
        self.line(&format!("{} {}", self.paint("✓", Style::Good), clean(text)));
    }

    /// Something to know that is not the answer itself.
    pub fn note(&self, text: &str) {
        let text = paint(&printable(text), Style::Dim, self.error_color);
        let _ = writeln!(std::io::stderr(), "{text}");
    }

    /// A problem, on standard error.
    pub fn problem(&self, text: &str) {
        let mark = paint("✗", Style::Bad, self.error_color);
        let _ = writeln!(std::io::stderr(), "{mark} {}", printable(text));
    }

    pub fn paint(&self, text: &str, style: Style) -> String {
        paint(text, style, self.color)
    }

    /// Aligned columns. On a terminal the last column is cut to fit.
    pub fn table(&self, rows: &[Vec<Cell>]) -> String {
        let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
        let mut widths: Vec<usize> = (0..columns)
            .map(|i| {
                let cells = rows.iter().filter_map(|r| r.get(i));
                cells.map(|c| c.text.width()).max().unwrap_or(0)
            })
            .collect();
        if let Some(width) = self.width {
            // One very long name must not push everything else away.
            for w in widths.iter_mut().take(columns.saturating_sub(1)) {
                *w = (*w).min(width * 2 / 5);
            }
        }
        let mut out = String::new();
        for row in rows {
            let mut line = String::new();
            let mut used = 0;
            let last = row.iter().rposition(|c| !c.text.is_empty()).unwrap_or(0);
            for (i, cell) in row.iter().enumerate().take(last + 1) {
                let room = match self.width {
                    Some(width) if i + 1 == columns => width.saturating_sub(used),
                    Some(_) => widths[i],
                    None => usize::MAX,
                };
                let text = truncate(&cell.text, room);
                let pad = widths[i].saturating_sub(text.width());
                line.push_str(&self.paint(&text, cell.style));
                if i < last && widths[i] > 0 {
                    line.push_str(&" ".repeat(pad + 2));
                    used += widths[i] + 2;
                }
            }
            out.push_str(line.trim_end());
            out.push('\n');
        }
        out
    }

    /// [`Term::table`] moved in by two columns.
    pub fn indented_table(&self, rows: &[Vec<Cell>]) -> String {
        let narrow = Self {
            width: self.width.map(|w| w.saturating_sub(2)),
            ..*self
        };
        let table = narrow.table(rows);
        table.lines().map(|l| format!("  {l}\n")).collect()
    }

    /// `text` wrapped to a comfortable width, keeping its line breaks.
    pub fn wrap(&self, text: &str) -> String {
        let width = self.width.unwrap_or(80).min(80);
        let mut out = String::new();
        for line in text.trim().lines().map(clean) {
            // One empty line between paragraphs is enough.
            if line.is_empty() && out.ends_with("\n\n") {
                continue;
            }
            let mut used = 0;
            for word in line.split(' ') {
                let w = word.width();
                if used > 0 && used + 1 + w > width {
                    out.push('\n');
                    used = 0;
                } else if used > 0 {
                    out.push(' ');
                    used += 1;
                }
                out.push_str(word);
                used += w;
            }
            out.push('\n');
        }
        out
    }

    /// Asks a yes/no question; Enter means `default`.
    pub fn confirm(&self, question: &str, default: bool) -> bool {
        // The letters shown and accepted in the user's language.
        let (yes, no) = (pgettext("answer", "y"), pgettext("answer", "n"));
        let choice = if default {
            format!("[{}/{no}]", yes.to_uppercase())
        } else {
            format!("[{yes}/{}]", no.to_uppercase())
        };
        let Some(answer) = self.ask(&format!("{question} {choice} ")) else {
            return false;
        };
        is_yes(&answer, yes, default)
    }

    /// Lets the user pick one of `count` numbered rows printed before.
    pub fn choose(&self, count: usize) -> Option<usize> {
        let question = tr!("Which one? [1–{0}, Enter cancels] ", count);
        let answer = self.ask(&question)?;
        let number: usize = answer.trim().parse().ok()?;
        (1..=count).contains(&number).then(|| number - 1)
    }

    /// Whether a list can end in the question of [`Term::pick`]: someone is
    /// there and sees the list.
    pub fn can_pick(&self) -> bool {
        self.interactive && self.width.is_some()
    }

    /// Asks which of `count` numbered rows to install; empty for none.
    pub fn pick(&self, count: usize) -> Result<Vec<usize>, Failure> {
        let question = gettext("Install which? (Enter to quit) ");
        let answer = self.ask(question).unwrap_or_default();
        numbers(&answer, count)
            .map_err(|word| Failure::usage(tr!("“{0}” is not a number from the list", word)))
    }

    /// The answer to `question`; `None` at the end of the input.
    fn ask(&self, question: &str) -> Option<String> {
        let mut err = std::io::stderr();
        let _ = err
            .write_all(printable(question).as_bytes())
            .and_then(|()| err.flush());
        let mut line = String::new();
        match std::io::stdin().lock().read_line(&mut line) {
            Ok(n) if n > 0 => Some(line),
            _ => {
                let _ = writeln!(err);
                None
            }
        }
    }

    /// Draws `text` on the progress line, replacing what is there.
    pub fn status(&self, text: &str) {
        if let Some(width) = self.progress {
            let mut err = std::io::stderr();
            let _ = write!(
                err,
                "\r\x1b[K{}",
                truncate(&clean(text), width.saturating_sub(1))
            )
            .and_then(|()| err.flush());
        }
    }

    /// Draws the progress of an operation on `name`.
    pub fn progress(&self, name: &str, operation: Operation, progress: Option<&Progress>) {
        if self.progress.is_some() {
            self.status(&progress_line(name, operation, progress));
        }
    }

    /// Clears the progress line.
    pub fn clear_status(&self) {
        if self.progress.is_some() {
            let mut err = std::io::stderr();
            let _ = write!(err, "\r\x1b[K").and_then(|()| err.flush());
        }
    }
}

/// Row indices for typed numbers like `1 3`, or the word that is none.
fn numbers(answer: &str, count: usize) -> Result<Vec<usize>, String> {
    answer
        .split_whitespace()
        .map(|word| match word.parse::<usize>() {
            Ok(n) if (1..=count).contains(&n) => Ok(n - 1),
            _ => Err(clean(word)),
        })
        .collect()
}

/// Whether `answer` agrees: `yes` in the user's language or in English.
fn is_yes(answer: &str, yes: &str, default: bool) -> bool {
    let answer = answer.trim().to_lowercase();
    if answer.is_empty() {
        return default;
    }
    answer.starts_with(yes) || answer == "y" || answer == "yes"
}

fn progress_line(name: &str, operation: Operation, progress: Option<&Progress>) -> String {
    const LENGTH: usize = 20;
    let text = atlas_core::text::progress_text(operation, progress);
    match progress.and_then(|p| p.fraction) {
        Some(fraction) => {
            let full = (fraction.clamp(0.0, 1.0) * LENGTH as f32).round() as usize;
            let bar = "━".repeat(full) + &"─".repeat(LENGTH - full);
            format!("{}  {bar}  {text}", clean(name))
        }
        None => format!("{}  {text}", clean(name)),
    }
}

fn paint(text: &str, style: Style, color: bool) -> String {
    let code = match style {
        Style::Plain => "",
        Style::Bold => "1",
        Style::Dim => "2",
        Style::Good => "32",
        Style::Accent => "36",
        Style::Bad => "31",
    };
    if !color || code.is_empty() || text.is_empty() {
        text.to_owned()
    } else {
        format!("\x1b[{code}m{text}\x1b[0m")
    }
}

/// `text` cut to `width` columns, with an ellipsis when something is missing.
fn truncate(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        let w = c.width().unwrap_or(0);
        if used + w + 1 > width {
            break;
        }
        used += w;
        out.push(c);
    }
    let mut out = out.trim_end().to_owned();
    if width > 0 {
        out.push('…');
    }
    out
}

/// Label of an app's state in tables.
pub fn state_mark(installed: bool, update: bool) -> Cell {
    match (installed, update) {
        (_, true) => cell("↑", Style::Accent),
        (true, _) => cell("✓", Style::Good),
        _ => cell("", Style::Plain),
    }
}

/// Explains the marks of [`state_mark`].
pub fn update_hint() -> &'static str {
    gettext("↑ has an update: atlas update")
}

#[cfg(test)]
mod tests {
    use super::*;
    use atlas_core::backends::ProgressStage;

    fn rows() -> Vec<Vec<Cell>> {
        vec![
            vec![
                cell("GIMP", Style::Bold),
                cell("Flatpak", Style::Dim),
                cell("Edit images", Style::Plain),
            ],
            vec![
                cell("微信", Style::Bold),
                cell("Snap", Style::Dim),
                cell("", Style::Plain),
            ],
        ]
    }

    #[test]
    fn tables_align_wide_characters() {
        assert_eq!(
            Term::plain().table(&rows()),
            "GIMP  Flatpak  Edit images\n微信  Snap\n"
        );
    }

    #[test]
    fn tables_fit_the_terminal() {
        let term = Term {
            width: Some(22),
            ..Term::plain()
        };
        assert_eq!(term.table(&rows()), "GIMP  Flatpak  Edit i…\n微信  Snap\n");
    }

    #[test]
    fn escape_sequences_are_removed() {
        assert_eq!(clean("a\x1b[31mb\n  c\x07"), "a[31mb c");
        assert_eq!(printable("Add \x1b[2K\rx?\n1 \u{9b}m "), "Add [2Kx?\n1 m ");
    }

    #[test]
    fn wrapping_keeps_paragraphs() {
        let term = Term {
            width: Some(20),
            ..Term::plain()
        };
        assert_eq!(
            term.wrap("one two three four five\n\n \n\nsix"),
            "one two three four\nfive\n\nsix\n"
        );
    }

    #[test]
    fn several_numbers_can_be_picked() {
        assert_eq!(numbers("1 3\n", 3), Ok(vec![0, 2]));
        assert_eq!(numbers("\n", 3), Ok(vec![]));
        assert_eq!(numbers("4", 3), Err("4".into()));
        assert_eq!(numbers("1 x", 3), Err("x".into()));
        assert_eq!(numbers("0", 3), Err("0".into()));
    }

    #[test]
    fn answers() {
        assert!(is_yes("\n", "y", true));
        assert!(!is_yes("\n", "y", false));
        assert!(is_yes("E\n", "e", false));
        assert!(is_yes("yes\n", "e", false));
        assert!(!is_yes("n\n", "y", true));
        assert!(!is_yes("what\n", "y", true));
    }

    #[test]
    fn progress_shows_a_bar_when_the_share_is_known() {
        let mut progress = Progress {
            stage: ProgressStage::Downloading,
            fraction: Some(0.5),
            bytes: None,
            message: None,
        };
        assert_eq!(
            progress_line("GIMP", Operation::Install, Some(&progress)),
            "GIMP  ━━━━━━━━━━──────────  Downloading… 50%"
        );
        progress.fraction = None;
        assert_eq!(
            progress_line("GIMP", Operation::Install, Some(&progress)),
            "GIMP  Downloading…"
        );
    }
}
