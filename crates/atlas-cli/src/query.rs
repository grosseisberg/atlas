//! Commands that only look: search, info, list, discover and run.

use atlas_core::backends::Backend;
use atlas_core::discover::{Category, Discover};
use atlas_core::i18n::{gettext, pgettext, tr};
use atlas_core::model::{App, InstallState, Package, PackageFormat};
use atlas_core::permissions::{self, Permissions};
use atlas_core::search::SearchIndex;
use atlas_core::{catalog, text};

use crate::args::Source;
use crate::resolve::{self, Found, Installed};
use crate::term::{Cell, Style, cell, clean, state_mark, update_hint};
use crate::{Cli, Failure, NOT_FOUND, Outcome, not_installed};

const SEARCH_LIMIT: usize = 15;
const SHELF_LIMIT: usize = 20;
const SHOWCASE_LIMIT: usize = 6;

impl Cli {
    /// Lists matches and, in a terminal, installs the ones picked by number.
    /// The best match is 1, at the bottom, right above the question.
    pub async fn search(&self) -> Outcome {
        // A colon would be the format filter of the window's search field.
        let words = self.args.words.join(" ").replace(':', " ");
        let format = self.args.format();
        let (loaded, _) = self.load().await?;
        let index = SearchIndex::build(&loaded.apps, &self.config.formats, &self.config.search);
        let query = match format {
            Some(format) => format!("{}:{words}", format.as_str()),
            None => words.clone(),
        };
        let apps: Vec<&App> = index
            .search(&query, self.args.limit.unwrap_or(SEARCH_LIMIT))
            .into_iter()
            .map(|hit| &loaded.apps[hit.app])
            .collect();
        if apps.is_empty() {
            return Err(self.not_in_store(&loaded, &words));
        }
        if !self.term.can_pick() {
            self.print_apps(&apps, format);
            return Ok(());
        }
        let rows: Vec<_> = apps
            .iter()
            .enumerate()
            .rev()
            .map(|(i, app)| {
                let mut row = vec![cell((i + 1).to_string(), Style::Accent)];
                row.extend(self.app_row(app, format));
                row
            })
            .collect();
        self.term.print(&self.term.table(&rows));
        let picked = self.term.pick(apps.len())?;
        if picked.is_empty() {
            return Ok(());
        }
        let picked: Vec<&App> = picked.into_iter().map(|i| apps[i]).collect();
        self.install_picked(&picked, format).await
    }

    /// Marks, names, formats and summaries of store apps.
    fn print_apps(&self, apps: &[&App], format: Option<PackageFormat>) {
        let rows: Vec<_> = apps.iter().map(|a| self.app_row(a, format)).collect();
        self.term.print(&self.term.table(&rows));
    }

    pub fn app_row(&self, app: &App, format: Option<PackageFormat>) -> Vec<Cell> {
        let packages = resolve::offered(app, &self.config, format);
        let update = packages.iter().any(|p| has_update(p));
        let formats: Vec<_> = packages.iter().map(|p| format_label(p)).collect();
        vec![
            state_mark(packages.iter().any(|p| p.state.is_installed()), update),
            cell(&app.name, Style::Bold),
            cell(formats.join(", "), Style::Accent),
            cell(&app.summary, Style::Plain),
        ]
    }

    pub async fn show(&self) -> Outcome {
        let word = &self.args.words[0];
        let appimages = self.appimages().await?;
        let (loaded, _) = self.load().await?;
        let format = self.args.format();
        let store = match self.args.source {
            Some(Source::AppImage) => Found::Nothing,
            _ => resolve::store_app(&loaded.apps, &self.config, word, format),
        };
        // An AppImage with exactly this name, unless the store has one too.
        if !matches!(store, Found::One(_))
            && let Found::One(Installed::AppImage(app)) =
                resolve::installed(&[], &appimages, word, Some(Source::AppImage))
        {
            return self.appimage_info(app);
        }
        let app = match store {
            Found::One(app) => app,
            Found::Several(list) => {
                resolve::choose(&self.term, self.asks(), word, list, |a: &&App| {
                    self.app_row(a, format)
                })?
            }
            Found::Nothing => return Err(self.not_in_store(&loaded, word)),
        };
        let packages = resolve::offered(app, &self.config, format);
        // The installed copy says more than the one that would be offered.
        let Some(shown) = packages
            .iter()
            .find(|p| p.state.is_installed())
            .or(packages.first())
        else {
            return Err(self.not_in_store(&loaded, word));
        };
        self.term.status(gettext("Checking permissions…"));
        let permissions = self.permissions(shown).await;
        self.term.clear_status();
        self.print_info(app, &packages, shown, permissions.as_ref());
        Ok(())
    }

    async fn permissions(&self, package: &Package) -> Option<Permissions> {
        let backends = atlas_core::store::create_backends(&self.config);
        let backend: &dyn Backend = backends
            .iter()
            .find(|b| b.format() == package.format)?
            .as_ref();
        backend
            .permissions(&package.id, package.state.is_installed())
            .await
            .ok()
    }

    fn print_info(
        &self,
        app: &App,
        packages: &[&Package],
        shown: &Package,
        permissions: Option<&Permissions>,
    ) {
        let term = &self.term;
        let mut out = format!("{}\n", term.paint(&clean(&app.name), Style::Bold));
        if !app.summary.is_empty() {
            out.push_str(&term.wrap(&app.summary));
        }
        out.push('\n');
        let rows: Vec<_> = packages
            .iter()
            .map(|p| {
                let version = match &p.state {
                    InstallState::NotInstalled => p.version.clone().unwrap_or_default(),
                    _ => String::new(),
                };
                let state = match &p.state {
                    InstallState::NotInstalled => String::new(),
                    state => text::state_text(state),
                };
                vec![
                    state_mark(p.state.is_installed(), has_update(p)),
                    cell(format_label(p), Style::Accent),
                    cell(&p.id, Style::Plain),
                    cell(format!("{version}{state}"), Style::Plain),
                ]
            })
            .collect();
        out.push_str(&term.table(&rows));
        if !shown.description.trim().is_empty() {
            out.push('\n');
            out.push_str(&term.wrap(&shown.description));
        }
        let mut facts = Vec::new();
        let mut fact = |label: &str, value: Option<String>| {
            if let Some(value) = value.filter(|v| !v.trim().is_empty()) {
                facts.push(vec![cell(label, Style::Dim), cell(value, Style::Plain)]);
            }
        };
        let publisher = shown.developer.as_ref().map(|d| {
            if shown.verified {
                format!("{d} · {}", verified())
            } else {
                d.clone()
            }
        });
        fact(gettext("Publisher"), publisher);
        fact(gettext("License"), shown.license.clone());
        fact(
            gettext("Download Size"),
            shown.download_size.map(text::format_size),
        );
        fact(gettext("Homepage"), shown.homepage.clone());
        if let Some(permissions) = permissions {
            let (title, detail) = text::sandbox_text(permissions);
            fact(gettext("Permissions"), Some(format!("{title} · {detail}")));
            for (category, labels) in permissions.groups() {
                if category == permissions::Category::Basic {
                    continue;
                }
                let title = text::permission_title(category);
                let labels = text::group_subtitle(category, &labels);
                let value = if labels.is_empty() {
                    title.to_owned()
                } else {
                    format!("{title}: {labels}")
                };
                facts.push(vec![cell("", Style::Dim), cell(value, Style::Plain)]);
            }
        }
        if !facts.is_empty() {
            out.push('\n');
            out.push_str(&term.table(&facts));
        }
        term.print(&out);
    }

    pub async fn list(&self) -> Outcome {
        let appimages = self.appimages().await?;
        let (loaded, _) = self.load().await?;
        let format = self.args.format();
        let packages: Vec<_> = catalog::installed(&loaded.apps, &self.config.formats)
            .into_iter()
            .filter(|(_, p)| {
                self.args.source != Some(Source::AppImage) && format.is_none_or(|f| p.format == f)
            })
            .collect();
        let added = appimages.iter().filter(|a| a.id.is_some());
        let mut rows: Vec<(String, Vec<Cell>)> = packages
            .iter()
            .map(|(index, p)| {
                let name = &loaded.apps[*index].name;
                let version = match &p.state {
                    InstallState::UpdateAvailable {
                        installed,
                        available,
                    } => text::update_versions(installed.as_deref(), available.as_deref()),
                    InstallState::Installed { version } => version.clone().unwrap_or_default(),
                    InstallState::NotInstalled => String::new(),
                };
                let row = vec![
                    state_mark(false, has_update(p)),
                    cell(name, Style::Bold),
                    cell(p.format.display_name(), Style::Accent),
                    cell(version, Style::Plain),
                ];
                (name.to_lowercase(), row)
            })
            .collect();
        rows.extend(added.map(|a| {
            let row = vec![
                state_mark(false, false),
                cell(&a.name, Style::Bold),
                cell("AppImage", Style::Accent),
                cell(a.version.as_deref().unwrap_or_default(), Style::Plain),
            ];
            (a.name.to_lowercase(), row)
        }));
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        let rows: Vec<_> = rows.into_iter().map(|(_, row)| row).collect();
        self.term.print(&self.term.table(&rows));
        if packages.iter().any(|(_, p)| has_update(p)) {
            self.term.note(update_hint());
        }
        Ok(())
    }

    pub async fn discover(&self) -> Outcome {
        let category = match self.args.words.first() {
            Some(word) => Some(find_category(word)?),
            None => None,
        };
        let (loaded, stats) = self.load().await?;
        let discover = Discover::build(&loaded.apps, &self.config.formats, stats.as_ref());
        let pick = |list: &[usize], limit: usize| -> Vec<&App> {
            list.iter()
                .take(self.args.limit.unwrap_or(limit))
                .map(|&i| &loaded.apps[i])
                .collect()
        };
        if let Some(category) = category {
            let apps = pick(discover.shelf(category), SHELF_LIMIT);
            self.print_apps(&apps, None);
            return Ok(());
        }
        let sections = [
            ("picks", gettext("Editors’ Picks"), &discover.picks),
            ("popular", gettext("Popular"), &discover.popular),
            ("trending", gettext("Trending"), &discover.trending),
        ];
        for (_, title, list) in sections {
            let apps = pick(list, SHOWCASE_LIMIT);
            if !apps.is_empty() {
                self.term.line(&self.term.paint(title, Style::Bold));
                self.print_apps(&apps, None);
                self.term.line("");
            }
        }
        let rows: Vec<_> = Category::ALL
            .iter()
            .map(|c| {
                vec![
                    cell(format!("atlas discover {}", c.as_str()), Style::Accent),
                    cell(c.display_name(), Style::Plain),
                ]
            })
            .collect();
        self.term
            .line(&self.term.paint(gettext("Categories"), Style::Bold));
        self.term.print(&self.term.table(&rows));
        Ok(())
    }

    pub async fn open(&self) -> Outcome {
        let word = &self.args.words[0];
        let appimages = self.appimages().await?;
        let (loaded, _) = self.load().await?;
        let app = match resolve::installed(&loaded.apps, &appimages, word, self.args.source) {
            Found::One(app) => app,
            Found::Several(list) => match self.same_app(&list) {
                Some(app) => app,
                None => self.choose_installed(word, list)?,
            },
            Found::Nothing => return Err(not_installed(word)),
        };
        let entry = match &app {
            Installed::AppImage(app) => app.desktop_file.clone(),
            Installed::Store(_, package) => {
                let backends = atlas_core::store::create_backends(&self.config);
                let backend = crate::backend_for(&backends, package.format)?;
                backend.launcher(&package.id).await
            }
        };
        let Some(entry) = entry else {
            return Err(Failure::error(tr!(
                "{0} has no window to open; it is used in the terminal",
                app.name()
            )));
        };
        let failed = Failure::error(tr!("{0} could not be started", app.name()));
        self.term.note(&tr!("Opening {0}…", app.name()));
        // The app outlives this command: its messages must not end up in
        // the terminal, where the next prompt already is.
        let errors = silence();
        if (self.host.launch)(&entry) {
            Ok(())
        } else {
            if let Some(errors) = errors {
                let _ = rustix::stdio::dup2_stderr(errors);
            }
            Err(failed)
        }
    }

    /// The preferred package when `list` is one app in several formats.
    fn same_app<'a>(&self, list: &[Installed<'a>]) -> Option<Installed<'a>> {
        let mut key = None;
        for item in list {
            let Installed::Store(app, _) = item else {
                return None;
            };
            if *key.get_or_insert(&app.key) != &app.key {
                return None;
            }
        }
        list.iter()
            .min_by_key(|i| match i {
                Installed::Store(_, p) => self.config.formats.rank(p.format),
                Installed::AppImage(_) => usize::MAX,
            })
            .cloned()
    }

    pub fn choose_installed<'a>(
        &self,
        word: &str,
        list: Vec<Installed<'a>>,
    ) -> Result<Installed<'a>, Failure> {
        resolve::choose(&self.term, self.asks(), word, list, |i| {
            vec![
                cell(i.name(), Style::Bold),
                cell(resolve::source_name(i.source()), Style::Accent),
                cell(i.id(), Style::Plain),
            ]
        })
    }
}

/// Sends the standard streams to nowhere; returns the previous error output.
fn silence() -> Option<rustix::fd::OwnedFd> {
    use std::os::fd::AsFd;
    let errors = std::io::stderr().as_fd().try_clone_to_owned().ok()?;
    let null = std::fs::File::options()
        .read(true)
        .write(true)
        .open("/dev/null")
        .ok()?;
    let _ = rustix::stdio::dup2_stdin(&null);
    let _ = rustix::stdio::dup2_stdout(&null);
    let _ = rustix::stdio::dup2_stderr(&null);
    Some(errors)
}

fn find_category(word: &str) -> Result<Category, Failure> {
    let wanted = word.to_lowercase();
    Category::ALL
        .into_iter()
        .find(|c| c.as_str() == wanted || c.display_name().to_lowercase() == wanted)
        .ok_or_else(|| {
            let known: Vec<_> = Category::ALL.iter().map(|c| c.as_str()).collect();
            Failure::new(
                NOT_FOUND,
                format!(
                    "{}\n{}",
                    tr!("Unknown category: {0}", word),
                    known.join(", ")
                ),
            )
        })
}

/// The word next to packages of verified publishers.
fn verified() -> &'static str {
    pgettext("publisher", "verified")
}

/// The format of `package`, and whether its publisher is verified. That is up
/// to each format's store, so formats of one app can differ.
pub fn format_label(package: &Package) -> String {
    let format = package.format.display_name();
    if package.verified {
        format!("{format} {}", verified())
    } else {
        format.to_owned()
    }
}

pub fn has_update(package: &Package) -> bool {
    matches!(package.state, InstallState::UpdateAvailable { .. })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verified_publishers_are_marked_by_format() {
        let mut package = Package::new(PackageFormat::Snap, "gimp", "GIMP");
        assert_eq!(format_label(&package), "Snap");
        package.verified = true;
        assert_eq!(format_label(&package), "Snap verified");
    }

    #[test]
    fn categories_go_by_id_or_name() {
        assert_eq!(find_category("Game").unwrap(), Category::Game);
        assert_eq!(find_category("games").unwrap(), Category::Game);
        let error = find_category("cars").unwrap_err();
        assert_eq!(error.code, NOT_FOUND);
        assert!(error.message.contains("development"));
    }
}
