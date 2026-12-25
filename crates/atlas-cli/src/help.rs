//! Help texts, built from the command table.

use atlas_core::i18n::{gettext, tr};

use crate::args::{COMMANDS, Opt, Spec};
use crate::term::{Style, Term, cell};

pub fn overview(term: &Term) -> String {
    let rows: Vec<_> = COMMANDS
        .iter()
        .map(|s| vec![cell(s.name, Style::Bold), cell((s.about)(), Style::Plain)])
        .collect();
    let heading = term.paint("Atlas", Style::Bold);
    format!(
        "{heading} {}\n\n{}\n\n{}\n{}\n{}\n",
        atlas_core::VERSION,
        tr!("Usage: {0}", "atlas <command> [options]"),
        term.indented_table(&rows),
        gettext("Without a command, Atlas opens its window."),
        tr!(
            "“{0}” explains a command, “{1}” everything.",
            "atlas help <command>",
            "man atlas"
        ),
    )
}

pub fn command(term: &Term, spec: &Spec) -> String {
    let line = format!("atlas {} {}", spec.name, spec.usage);
    let mut text = format!(
        "{}\n\n{}\n",
        (spec.about)(),
        tr!("Usage: {0}", line.trim_end())
    );
    let rows: Vec<_> = spec
        .options
        .iter()
        .map(|o: &Opt| vec![cell(o.name(), Style::Bold), cell(o.about(), Style::Plain)])
        .collect();
    if !rows.is_empty() {
        text.push('\n');
        text.push_str(&term.indented_table(&rows));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overview_lists_every_command() {
        let text = overview(&Term::plain());
        for spec in &COMMANDS {
            assert!(
                text.contains(&format!("\n  {}", spec.name)),
                "{}",
                spec.name
            );
        }
    }

    #[test]
    fn command_help_lists_its_options() {
        let text = command(&Term::plain(), &COMMANDS[2]);
        assert!(text.contains("atlas install <app|file>..."));
        assert!(text.contains("-y"));
        assert!(!text.contains("--check"));
    }
}
