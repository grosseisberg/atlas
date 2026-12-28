//! Commands that change the system: install, remove, update and clean.

use std::path::Path;
use std::sync::Arc;

use atlas_core::backends::{Backend, package_file};
use atlas_core::i18n::{count_text, gettext, tr};
use atlas_core::model::{App, InstallState, Package, PackageFormat, SystemUpdate, UnusedComponent};
use atlas_core::operation::Operation;
use atlas_core::updates::{self, Checked};
use atlas_core::{backends, store, text, version};

use crate::args::Source;
use crate::jobs::{Job, Work};
use crate::query::{format_label, has_update};
use crate::resolve::{self, Found, Installed, LocalFile};
use crate::term::{Cell, Style, cell, clean};
use crate::{Cli, Failure, Outcome, backend_for, not_installed};

/// Word for the system updates and components in `atlas update`.
const SYSTEM: &str = "system";

impl Cli {
    pub async fn install(&self) -> Outcome {
        let mut files = Vec::new();
        let mut names = Vec::new();
        for word in &self.args.words {
            match resolve::local_file(word)? {
                Some(file) => files.push(file),
                None => names.push(word.as_str()),
            }
        }
        let all = store::create_backends(&self.config);
        let mut rows: Vec<Vec<Cell>> = Vec::new();
        let mut jobs: Vec<Job> = Vec::new();
        for file in files {
            jobs.push(match file {
                LocalFile::Package(path, format) => self.package_job(&path, format).await?,
                LocalFile::AppImage(path) => self.appimage_job(&path).await?,
            });
        }
        if !names.is_empty() {
            let wanted: Vec<String> = names.iter().map(|n| (*n).to_owned()).collect();
            let loaded = self.load_with(&wanted).await?;
            for name in names {
                let format = self.args.format();
                let app = match resolve::store_app(&loaded.apps, &self.config, name, format) {
                    Found::One(app) => app,
                    Found::Several(list) => {
                        resolve::choose(&self.term, self.asks(), name, list, |a: &&App| {
                            self.app_row(a, format)
                        })?
                    }
                    Found::Nothing => return Err(self.not_in_store(&loaded, name)),
                };
                self.plan_install(app, format, &all, &mut rows, &mut jobs)?;
            }
        }
        if jobs.is_empty() {
            return Ok(());
        }
        // Files were confirmed one by one with their details.
        if !rows.is_empty() {
            self.term.print(&self.term.indented_table(&rows));
            let question = count_text("Install {n} app?", "Install {n} apps?", rows.len() as u64);
            self.confirm(&question, true)?;
        }
        self.run_jobs(jobs).await
    }

    /// Installs apps picked from a list; picking them was the confirmation.
    pub async fn install_picked(&self, apps: &[&App], format: Option<PackageFormat>) -> Outcome {
        let all = store::create_backends(&self.config);
        let (mut rows, mut jobs) = (Vec::new(), Vec::new());
        for app in apps {
            self.plan_install(app, format, &all, &mut rows, &mut jobs)?;
        }
        if jobs.is_empty() {
            return Ok(());
        }
        self.term.print(&self.term.indented_table(&rows));
        self.run_jobs(jobs).await
    }

    /// Adds the preferred package of `app` to `jobs`, unless the app is
    /// installed or planned already.
    fn plan_install(
        &self,
        app: &App,
        format: Option<PackageFormat>,
        all: &[Arc<dyn Backend>],
        rows: &mut Vec<Vec<Cell>>,
        jobs: &mut Vec<Job>,
    ) -> Outcome {
        let packages = resolve::offered(app, &self.config, format);
        // Another format next to an installed one only on request.
        if let Some(p) = packages.iter().find(|p| p.state.is_installed()) {
            self.term.done(&tr!(
                "{0} is already installed ({1})",
                app.name,
                p.format.display_name()
            ));
            return Ok(());
        }
        let Some(package) = packages.first() else {
            return Ok(());
        };
        if jobs.iter().any(|j| is_job_for(j, package)) {
            return Ok(());
        }
        rows.push(install_row(app, package));
        if let Some(newer) = version::newer_alternative(&app.packages, package.format)
            .filter(|p| self.config.formats.shows(p))
        {
            self.term.note(&text::newer_version_hint(package, newer));
        }
        jobs.push(Job {
            name: app.name.clone(),
            work: Work::Store {
                backend: backend_for(all, package.format)?,
                id: package.id.clone(),
                operation: Operation::Install,
            },
        });
        Ok(())
    }

    /// Shows what a package file is and asks about it.
    async fn package_job(&self, path: &Path, format: PackageFormat) -> Result<Job, Failure> {
        if !backends::usable_formats().contains(&format) {
            return Err(Failure::error(tr!(
                "{0} files cannot be installed on this system",
                format
            )));
        }
        let info = package_file::inspect(path).await?;
        let body = text::package_file_body(&info, path);
        self.term.print(&self.term.wrap(&body));
        self.confirm(
            &tr!("Install {0}?", clean(&text::package_title(&info))),
            true,
        )?;
        let all = store::create_backends(&self.config);
        Ok(Job {
            name: info.name,
            work: Work::Store {
                backend: backend_for(&all, format)?,
                id: path.to_string_lossy().into_owned(),
                operation: Operation::Install,
            },
        })
    }

    /// Shows what an AppImage is and asks about it.
    async fn appimage_job(&self, path: &Path) -> Result<Job, Failure> {
        let manager = self.manager()?;
        self.term.status(gettext("Reading…"));
        let preview = manager.inspect(path).await;
        self.term.clear_status();
        let preview = preview?;
        let dir = manager.install_dir();
        let in_place = path.parent() == Some(dir);
        let body = text::integrate_body(&preview, &text::home_relative(dir), in_place);
        self.term.print(&self.term.wrap(&body));
        self.confirm(&tr!("Install {0}?", clean(&preview.name)), true)?;
        Ok(Job {
            name: preview.name,
            work: Work::AddAppImage(path.to_owned()),
        })
    }

    pub async fn remove(&self) -> Outcome {
        let appimages = self.appimages().await?;
        let loaded = self.load_with(&self.args.words).await?;
        let all = store::create_backends(&self.config);
        let mut rows = Vec::new();
        let mut jobs: Vec<Job> = Vec::new();
        let mut seen = Vec::new();
        let mut flatpak = false;
        for word in &self.args.words {
            let app = match resolve::installed(&loaded.apps, &appimages, word, self.args.source) {
                Found::One(app) => app,
                Found::Several(list) => self.choose_installed(word, list)?,
                Found::Nothing => return Err(not_installed(word)),
            };
            if seen.contains(&app) {
                continue;
            }
            seen.push(app.clone());
            rows.push(vec![
                cell(app.name(), Style::Bold),
                cell(resolve::source_name(app.source()), Style::Accent),
                cell(app.id(), Style::Plain),
            ]);
            let work = match &app {
                Installed::AppImage(app) => Work::RemoveAppImage {
                    id: app.id.clone().unwrap_or_default(),
                    keep_file: self.args.keep_file,
                },
                Installed::Store(app, package) => {
                    if !Operation::for_package(package).contains(&Operation::Remove) {
                        return Err(Failure::error(tr!(
                            "{0} is part of the system and cannot be removed",
                            app.name
                        )));
                    }
                    flatpak |= package.format == PackageFormat::Flatpak;
                    Work::Store {
                        backend: backend_for(&all, package.format)?,
                        id: package.id.clone(),
                        operation: Operation::Remove,
                    }
                }
            };
            jobs.push(Job {
                name: app.name().to_owned(),
                work,
            });
        }
        self.term.print(&self.term.indented_table(&rows));
        self.show_impact(&jobs).await?;
        let question = count_text("Remove {n} app?", "Remove {n} apps?", rows.len() as u64);
        self.confirm(&question, false)?;
        self.run_jobs(jobs).await?;
        if flatpak {
            let backend = backend_for(&all, PackageFormat::Flatpak)?;
            if let Ok(unused) = backend.unused().await
                && !unused.is_empty()
            {
                self.term.note(&format!(
                    "{}: atlas clean",
                    text::unused_toast(unused.len())
                ));
            }
        }
        Ok(())
    }

    /// Lists the other packages that go when distribution packages do. When
    /// that cannot be found out, `-y` does not remove blindly.
    async fn show_impact(&self, jobs: &[Job]) -> Outcome {
        for job in jobs {
            let Work::Store { backend, id, .. } = &job.work else {
                continue;
            };
            if !backend.format().is_native() {
                continue;
            }
            self.term
                .status(gettext("Checking which other packages are affected…"));
            let impact = backend.removal_impact(id).await;
            self.term.clear_status();
            match impact {
                Ok(names) if names.is_empty() => {}
                Ok(names) => {
                    let body = text::removal_impact_text(&job.name, &names);
                    self.term.print(&self.term.wrap(&body));
                }
                Err(error) => {
                    let message = tr!(
                        "Could not check which other packages {0} takes along: {1}",
                        job.name,
                        error
                    );
                    if self.args.yes {
                        return Err(Failure::error(message));
                    }
                    self.term.problem(&message);
                }
            }
        }
        Ok(())
    }

    pub async fn update(&self) -> Outcome {
        let pending = self.check_updates().await?;
        // What could not be checked was reported; the rest still goes on.
        let checked = if pending.failed {
            Err(Failure::new(crate::FAILED, String::new()))
        } else {
            Ok(())
        };
        let chosen = self.choose_updates(pending)?;
        if chosen.is_empty() {
            return checked;
        }
        if self.args.check {
            let rows: Vec<_> = chosen.iter().map(Pending::row).collect();
            self.term.print(&self.term.table(&rows));
            self.term.note(&tr!("“{0}” installs them", "atlas update"));
            return checked;
        }
        let all = store::create_backends(&self.config);
        let mut jobs = Vec::new();
        for update in chosen {
            let work = match update.source {
                Source::AppImage => Work::UpdateAppImage(update.id),
                Source::Store(format) => Work::Store {
                    backend: backend_for(&all, format)?,
                    id: update.id,
                    operation: Operation::Update,
                },
            };
            jobs.push(Job {
                name: update.name,
                work,
            });
        }
        let outcome = self.run_jobs(jobs).await;
        if backends::restart_required() {
            self.term.note(gettext(
                "Restart your computer to finish installing updates",
            ));
        }
        outcome.and(checked)
    }

    /// Asks every source for updates, in the order they get installed.
    async fn check_updates(&self) -> Result<Checks, Failure> {
        let manager = match self.args.source {
            None | Some(Source::AppImage) => Some(self.manager()?),
            Some(Source::Store(_)) => None,
        };
        let appimages = match &manager {
            Some(manager) => manager.list().await?,
            None => Vec::new(),
        };
        self.term.status(gettext("Checking for updates…"));
        let mut checks = Checks::default();
        updates::check(
            self.backends(),
            &self.config.formats,
            manager,
            self.term.interactive,
            |checked| self.collect(&mut checks, &appimages, checked),
        )
        .await;
        self.term.clear_status();
        checks.known.extend(
            appimages
                .iter()
                .filter_map(|a| Some((a.id.clone()?, a.name.clone()))),
        );
        checks
            .pending
            .sort_by_key(|u| (u.order(), u.name.to_lowercase()));
        Ok(checks)
    }

    fn collect(
        &self,
        checks: &mut Checks,
        appimages: &[atlas_core::appimage::ManagedApp],
        checked: Checked,
    ) {
        let mut failed = |text: String, error: atlas_core::AtlasError| {
            self.term.clear_status();
            self.term.problem(&format!("{text}: {error}"));
            checks.failed = true;
        };
        match checked {
            Checked::Store {
                format,
                refreshed,
                installed,
                system,
            } => {
                if let Err(e) = refreshed {
                    failed(text::metadata_refresh_toast(&[format]), e);
                }
                match installed {
                    Ok(packages) => {
                        for package in packages {
                            checks
                                .known
                                .push((package.id.clone(), package.name.clone()));
                            checks.pending.extend(Pending::app(package));
                        }
                    }
                    Err(e) => failed(tr!("Could not check {0} updates", format), e),
                }
                match system {
                    Ok(list) => checks
                        .pending
                        .extend(list.into_iter().map(|u| Pending::system(format, u))),
                    Err(e) => failed(tr!("Could not check {0} updates", format), e),
                }
            }
            Checked::AppImages(Ok(list)) => {
                for update in list {
                    let app = appimages.iter().find(|a| a.id.as_ref() == Some(&update.id));
                    checks.pending.push(Pending {
                        source: Source::AppImage,
                        name: app.map_or_else(|| update.id.clone(), |a| a.name.clone()),
                        installed: app.and_then(|a| a.version.clone()),
                        available: update.version,
                        system: false,
                        packages: Vec::new(),
                        id: update.id,
                    });
                }
            }
            Checked::AppImages(Err(e)) => {
                failed(tr!("Could not check {0} updates", "AppImage"), e);
            }
        }
    }

    /// The updates the command line names, all without one.
    fn choose_updates(&self, checks: Checks) -> Result<Vec<Pending>, Failure> {
        let words = &self.args.words;
        for word in words {
            if word == SYSTEM || checks.pending.iter().any(|u| u.is(word)) {
                continue;
            }
            let Some((_, name)) = checks.known.iter().find(|(id, n)| names(word, id, n)) else {
                return Err(not_installed(word));
            };
            self.term.done(&tr!("{0} is up to date", name));
        }
        let chosen: Vec<_> = checks
            .pending
            .into_iter()
            .filter(|u| {
                words.is_empty() || words.iter().any(|w| u.is(w) || (w == SYSTEM && u.system))
            })
            .collect();
        if chosen.is_empty() && checks.failed {
            // Already explained; "up to date" would be a guess.
            return Err(Failure::new(crate::FAILED, String::new()));
        }
        if chosen.is_empty() && (words.is_empty() || words.iter().all(|w| w == SYSTEM)) {
            self.term.done(gettext("Everything is up to date"));
        }
        Ok(chosen)
    }

    pub async fn clean(&self) -> Outcome {
        let all = store::create_backends(&self.config);
        let backend = backend_for(&all, PackageFormat::Flatpak)?;
        let unused = backend.unused().await?;
        let Some(summary) = text::unused_summary(&unused) else {
            self.term.done(gettext("Nothing to clean up"));
            return Ok(());
        };
        let rows: Vec<_> = unused.iter().map(unused_row).collect();
        self.term.print(&self.term.indented_table(&rows));
        self.confirm(&tr!("Remove {0}?", summary), false)?;
        self.term.status(&format!("{}…", gettext("Removing")));
        let result = backend.remove_unused().await;
        self.term.clear_status();
        result?;
        self.term.done(&tr!("{0} removed", summary));
        Ok(())
    }
}

fn is_job_for(job: &Job, package: &Package) -> bool {
    matches!(&job.work, Work::Store { backend, id, .. }
        if backend.format() == package.format && *id == package.id)
}

fn install_row(app: &App, package: &Package) -> Vec<Cell> {
    let size = package.download_size.map(text::format_size);
    vec![
        cell(&app.name, Style::Bold),
        cell(format_label(package), Style::Accent),
        cell(&package.id, Style::Plain),
        cell(package.version.as_deref().unwrap_or_default(), Style::Plain),
        cell(size.unwrap_or_default(), Style::Dim),
    ]
}

fn unused_row(component: &UnusedComponent) -> Vec<Cell> {
    vec![
        cell(&component.id, Style::Bold),
        cell(&component.branch, Style::Plain),
        cell(
            component.size.map(text::format_size).unwrap_or_default(),
            Style::Dim,
        ),
    ]
}

/// Whether `word` names the app `id` / `name`.
fn names(word: &str, id: &str, name: &str) -> bool {
    let short = id.rsplit('.').next().unwrap_or(id);
    [id, name, short]
        .iter()
        .any(|n| n.eq_ignore_ascii_case(word))
}

/// Result of one update check.
#[derive(Default)]
struct Checks {
    pending: Vec<Pending>,
    /// Id and name of everything installed, to tell "up to date" from
    /// "not installed".
    known: Vec<(String, String)>,
    failed: bool,
}

/// One available update.
#[derive(Debug, Clone, PartialEq)]
struct Pending {
    source: Source,
    /// Id to pass to the update.
    id: String,
    name: String,
    installed: Option<String>,
    available: Option<String>,
    /// A system component or the grouped system update.
    system: bool,
    /// Members of a grouped system update.
    packages: Vec<String>,
}

impl Pending {
    fn app(package: Package) -> Option<Self> {
        if !has_update(&package) {
            return None;
        }
        let InstallState::UpdateAvailable {
            installed,
            available,
        } = package.state
        else {
            return None;
        };
        Some(Self {
            source: Source::Store(package.format),
            id: package.id,
            name: package.name,
            installed,
            available,
            system: false,
            packages: Vec::new(),
        })
    }

    fn system(format: PackageFormat, update: SystemUpdate) -> Self {
        let name = if format.is_native() {
            gettext("System Updates").to_owned()
        } else {
            format!("{} {}", update.id, update.branch).trim().to_owned()
        };
        Self {
            source: Source::Store(format),
            id: update.update_id,
            name,
            installed: None,
            available: update.version,
            system: true,
            packages: update.packages.into_iter().map(|p| p.name).collect(),
        }
    }

    /// The system first, then apps, then what they run on, like "Update
    /// All" in the window.
    fn order(&self) -> u8 {
        match self.source {
            Source::Store(format) if self.system && format.is_native() => 0,
            Source::Store(_) if !self.system => 1,
            Source::Store(_) => 2,
            Source::AppImage => 3,
        }
    }

    fn is(&self, word: &str) -> bool {
        names(word, &self.id, &self.name)
    }

    fn row(&self) -> Vec<Cell> {
        let detail = if self.packages.is_empty() {
            text::update_versions(self.installed.as_deref(), self.available.as_deref())
        } else {
            let count = self.packages.len() as u64;
            format!(
                "{}: {}",
                count_text("{n} package", "{n} packages", count),
                self.packages.join(", ")
            )
        };
        vec![
            cell(&self.name, Style::Bold),
            cell(resolve::source_name(self.source), Style::Accent),
            cell(detail, Style::Plain),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(state: InstallState) -> Package {
        let mut p = Package::new(PackageFormat::Flatpak, "org.gimp.GIMP", "GNU Image");
        p.state = state;
        p
    }

    fn system(format: PackageFormat, id: &str) -> Pending {
        Pending::system(
            format,
            SystemUpdate {
                update_id: format!("full/{id}"),
                packages: Vec::new(),
                id: id.into(),
                branch: "50".into(),
                version: None,
            },
        )
    }

    #[test]
    fn only_packages_with_an_update_are_pending() {
        assert_eq!(
            Pending::app(package(InstallState::Installed { version: None })),
            None
        );
        let update = Pending::app(package(InstallState::UpdateAvailable {
            installed: Some("1".into()),
            available: Some("2".into()),
        }))
        .unwrap();
        for word in ["gimp", "org.gimp.gimp", "gnu image"] {
            assert!(update.is(word), "{word}");
        }
        assert!(!update.is("gim"));
    }

    #[test]
    fn the_system_goes_first_and_runtimes_after_apps() {
        let app = Pending::app(package(InstallState::UpdateAvailable {
            installed: None,
            available: None,
        }))
        .unwrap();
        let apt = system(PackageFormat::Apt, "x");
        let runtime = system(PackageFormat::Flatpak, "org.gnome.Platform");
        assert!(apt.order() < app.order());
        assert!(app.order() < runtime.order());
        assert_eq!(runtime.name, "org.gnome.Platform 50");
        assert_eq!(runtime.id, "full/org.gnome.Platform");
    }
}
