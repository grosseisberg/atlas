//! `atlas appimage`: what only AppImages have, an update source and launch
//! options (ADR-047, ADR-049).

use atlas_core::appimage::desktop::{LaunchOptions, parse_env};
use atlas_core::appimage::{AppImageManager, ManagedApp};
use atlas_core::i18n::{gettext, tr};
use atlas_core::text;

use crate::args::{self, Command, Source};
use crate::resolve::{self, Found, Installed};
use crate::term::{Style, cell, clean};
use crate::{Cli, Failure, Outcome, not_installed};

impl Cli {
    pub async fn appimage(&self) -> Outcome {
        let manager = self.manager()?;
        let list = manager.list().await?;
        let Some((action, rest)) = self.args.words.split_first() else {
            return self.list_appimages(&list);
        };
        if !matches!(action.as_str(), "source" | "args" | "env") {
            return Err(wrong_usage(tr!("Unexpected argument: {0}", action)));
        }
        let Some((word, values)) = rest.split_first() else {
            return Err(wrong_usage(gettext("Something is missing").to_owned()));
        };
        if self.args.reset && !values.is_empty() {
            return Err(wrong_usage(tr!("Unexpected argument: {0}", values[0])));
        }
        let app = match resolve::installed(&[], &list, word, Some(Source::AppImage)) {
            Found::One(app) => app,
            Found::Several(list) => self.choose_installed(word, list)?,
            Found::Nothing => return Err(not_installed(word)),
        };
        let Installed::AppImage(app) = app else {
            return Err(not_installed(word));
        };
        let id = app.id.as_deref().unwrap_or_default();
        if values.is_empty() && !self.args.reset {
            self.show_option(app, action);
            return Ok(());
        }
        match action.as_str() {
            "source" => {
                if values.len() > 1 {
                    return Err(wrong_usage(tr!("Unexpected argument: {0}", values[1])));
                }
                let source = values.first().map_or("", String::as_str);
                manager.set_update_source(id, source).await?;
            }
            _ => {
                let launch = launch_options(app, action, values)?;
                manager.set_launch_options(id, launch).await?;
            }
        }
        self.show_saved(&manager, id, action).await
    }

    /// The new value, read back.
    async fn show_saved(&self, manager: &AppImageManager, id: &str, action: &str) -> Outcome {
        let list = manager.list().await?;
        if let Some(app) = list.iter().find(|a| a.id.as_deref() == Some(id)) {
            self.term.done(&tr!("{0} changed", app.name));
            self.show_option(app, action);
        }
        Ok(())
    }

    fn show_option(&self, app: &ManagedApp, action: &str) {
        let value = match action {
            "source" => source_text(app),
            "args" => Some(app.launch.args.clone()),
            _ => Some(env_text(app).join("\n")),
        };
        match value.filter(|v| !v.trim().is_empty()) {
            Some(value) => self.term.line(&value),
            None => self.term.note(gettext("Not set")),
        }
    }

    fn list_appimages(&self, list: &[ManagedApp]) -> Outcome {
        let rows: Vec<_> = list
            .iter()
            .map(|app| {
                let state = match &app.id {
                    Some(id) => id.clone(),
                    None => format!(
                        "{} · {}",
                        gettext("Not in the app menu"),
                        text::home_relative(&app.file)
                    ),
                };
                vec![
                    cell(&app.name, Style::Bold),
                    cell(app.version.as_deref().unwrap_or_default(), Style::Plain),
                    cell(text::format_size(app.size), Style::Dim),
                    cell(state, Style::Plain),
                ]
            })
            .collect();
        self.term.print(&self.term.table(&rows));
        Ok(())
    }

    pub fn appimage_info(&self, app: &ManagedApp) -> Outcome {
        let mut out = format!("{}\n", self.term.paint(&clean(&app.name), Style::Bold));
        if !app.summary.is_empty() {
            out.push_str(&self.term.wrap(&app.summary));
        }
        out.push('\n');
        let rows: Vec<_> = [
            (gettext("Version"), app.version.clone()),
            (gettext("Package"), app.id.clone()),
            (gettext("File"), Some(text::home_relative(&app.file))),
            (gettext("Size"), Some(text::format_size(app.size))),
            (gettext("Updates"), source_text(app)),
            (
                gettext("Command Line Arguments"),
                Some(app.launch.args.clone()),
            ),
            (
                gettext("Environment Variables"),
                Some(env_text(app).join(" ")),
            ),
        ]
        .into_iter()
        .filter_map(|(label, value)| Some((label, value.filter(|v| !v.is_empty())?)))
        .map(|(label, value)| vec![cell(label, Style::Dim), cell(value, Style::Plain)])
        .collect();
        out.push_str(&self.term.table(&rows));
        self.term.print(&out);
        Ok(())
    }
}

fn wrong_usage(message: String) -> Failure {
    args::usage(args::spec(Command::AppImage), message)
}

/// Where updates come from: the user's source, else the file's own.
fn source_text(app: &ManagedApp) -> Option<String> {
    app.update_source
        .clone()
        .or_else(|| app.builtin_update.clone())
}

fn env_text(app: &ManagedApp) -> Vec<String> {
    app.launch
        .env
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect()
}

/// The launch options of `app` after `atlas appimage args|env <app> <values>`;
/// without values the option goes back to nothing.
fn launch_options(
    app: &ManagedApp,
    action: &str,
    values: &[String],
) -> Result<LaunchOptions, Failure> {
    let mut launch = app.launch.clone();
    if action == "args" {
        launch.args = match values {
            // One value may hold several arguments, quoted for the shell.
            [one] => one.clone(),
            many => many.iter().map(|v| quoted(v)).collect::<Vec<_>>().join(" "),
        };
        return Ok(launch);
    }
    if values.is_empty() {
        launch.env.clear();
    }
    for value in values {
        let (name, value) = parse_env(value)
            .ok_or_else(|| Failure::usage(tr!("{0} is not a NAME=value variable", value)))?;
        match launch.env.iter_mut().find(|(n, _)| *n == name) {
            Some(entry) => entry.1 = value,
            None => launch.env.push((name, value)),
        }
    }
    Ok(launch)
}

/// `value` as one argument of a launch option.
fn quoted(value: &str) -> String {
    let plain = |c: char| !c.is_whitespace() && !matches!(c, '\'' | '"' | '\\');
    if !value.is_empty() && value.chars().all(plain) {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atlas_core::appimage::desktop::split_args;

    fn app() -> ManagedApp {
        ManagedApp {
            id: Some("app".into()),
            name: "App".into(),
            summary: String::new(),
            version: None,
            file: "/a".into(),
            icon: None,
            desktop_file: None,
            size: 1,
            updatable: false,
            builtin_update: Some("zsync|https://a/b.zsync".into()),
            update_source: None,
            external: false,
            arch: None,
            launch: LaunchOptions {
                args: "--old".into(),
                env: vec![("A".into(), "1".into()), ("B".into(), "2".into())],
            },
        }
    }

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|w| (*w).to_owned()).collect()
    }

    #[test]
    fn arguments_replace_the_old_ones_and_keep_their_borders() {
        let set = |list: &[&str]| launch_options(&app(), "args", &words(list)).unwrap().args;
        assert_eq!(set(&["--a --b"]), "--a --b");
        let many = set(&["--name", "two words", "it's", ""]);
        assert_eq!(
            split_args(&many).unwrap(),
            ["--name", "two words", "it's", ""]
        );
        assert_eq!(set(&[]), "");
    }

    #[test]
    fn variables_are_added_or_changed() {
        let launch = launch_options(&app(), "env", &words(&["B=3", "C=x=y"])).unwrap();
        let env: Vec<_> = launch.env.iter().map(|(n, v)| format!("{n}={v}")).collect();
        assert_eq!(env, ["A=1", "B=3", "C=x=y"]);
        assert_eq!(launch.args, "--old");
        let cleared = launch_options(&app(), "env", &[]).unwrap();
        assert!(cleared.env.is_empty());
        assert!(launch_options(&app(), "env", &words(&["1X=2"])).is_err());
    }

    #[test]
    fn the_users_source_wins() {
        let mut app = app();
        assert_eq!(source_text(&app).unwrap(), "zsync|https://a/b.zsync");
        app.update_source = Some("gh-releases-appimage|a|b".into());
        assert_eq!(source_text(&app).unwrap(), "gh-releases-appimage|a|b");
    }
}
