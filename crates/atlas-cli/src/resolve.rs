//! From what the user typed to one app. Only an exact name or id picks an app
//! by itself; anything else becomes a list to choose from, so a typo never
//! installs or removes the wrong thing.

use std::path::{Path, PathBuf};

use atlas_core::appimage::ManagedApp;
use atlas_core::backends::package_file;
use atlas_core::config::Config;
use atlas_core::i18n::{gettext, tr};
use atlas_core::model::{App, Package, PackageFormat};
use atlas_core::search::{SearchIndex, normalize, tokenize};

use crate::args::Source;
use crate::term::{Cell, Style, Term, cell};
use crate::{Failure, NOT_FOUND};

/// Rows offered when the name is not exact.
const CHOICES: usize = 9;

/// Outcome of looking for one name.
#[derive(Debug, Clone, PartialEq)]
pub enum Found<T> {
    One(T),
    /// Several exact matches, or similar ones; never empty.
    Several(Vec<T>),
    Nothing,
}

impl<T> Found<T> {
    fn of(mut list: Vec<T>) -> Self {
        match list.len() {
            0 => Self::Nothing,
            1 => Self::One(list.remove(0)),
            _ => Self::Several(list),
        }
    }
}

/// How well a typed name fits; smaller is better.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Fit {
    Id,
    Name,
}

/// `text` in the form names are compared in: no case, accents or separators.
fn compact(text: &str) -> String {
    tokenize(&normalize(text)).concat()
}

fn fit(term: &str, id: &str, name: &str) -> Option<Fit> {
    if id.eq_ignore_ascii_case(term) {
        return Some(Fit::Id);
    }
    let wanted = compact(term);
    let short = id.rsplit('.').next().unwrap_or(id);
    (!wanted.is_empty() && (compact(name) == wanted || short.eq_ignore_ascii_case(term)))
        .then_some(Fit::Name)
}

/// The entries of `list` with the best exact fit, and that fit.
fn best<T>(list: impl Iterator<Item = (Option<Fit>, T)>) -> (Option<Fit>, Vec<T>) {
    let mut found: Vec<(Fit, T)> = list.filter_map(|(f, t)| Some((f?, t))).collect();
    let Some(top) = found.iter().map(|(f, _)| *f).min() else {
        return (None, Vec::new());
    };
    found.retain(|(f, _)| *f == top);
    (Some(top), found.into_iter().map(|(_, t)| t).collect())
}

/// Packages of `app` the store offers in `format` (any without one), most
/// preferred first.
pub fn offered<'a>(
    app: &'a App,
    config: &Config,
    format: Option<PackageFormat>,
) -> Vec<&'a Package> {
    let mut packages = config.formats.offered(app);
    packages.retain(|p| format.is_none_or(|f| p.format == f));
    packages
}

/// Finds an app of the store.
pub fn store_app<'a>(
    apps: &'a [App],
    config: &Config,
    term: &str,
    format: Option<PackageFormat>,
) -> Found<&'a App> {
    let (top, mut exact) = best(apps.iter().map(|app| {
        let fits = offered(app, config, format)
            .into_iter()
            .flat_map(|p| [&app.name, &p.name].map(|name| fit(term, &p.id, name)))
            .flatten()
            .min();
        (fits, app)
    }));
    // Stores share ids without the apps being merged, e.g. Ubuntu's `firefox`
    // package that only installs the snap. The preferred format decides then.
    if top == Some(Fit::Id) {
        let rank = |app: &App| {
            let packages = offered(app, config, format);
            packages.first().map(|p| config.formats.rank(p.format))
        };
        let first = exact.iter().map(|app| rank(app)).min();
        exact.retain(|app| Some(rank(app)) == first);
    }
    if !exact.is_empty() {
        return Found::of(exact);
    }
    let index = SearchIndex::build(apps, &config.formats, &config.search);
    let similar: Vec<_> = index
        .search(&term.replace(':', " "), 100)
        .into_iter()
        .map(|hit| &apps[hit.app])
        .filter(|app| !offered(app, config, format).is_empty())
        .take(CHOICES)
        .collect();
    if similar.is_empty() {
        Found::Nothing
    } else {
        Found::Several(similar)
    }
}

/// Whether the store has `term`, but the settings hide it.
pub fn hidden_as_unverified(apps: &[App], config: &Config, term: &str) -> bool {
    config.formats.only_verified
        && apps.iter().any(|app| {
            app.packages.iter().any(|p| {
                config.formats.is_enabled(p.format)
                    && !config.formats.shows(p)
                    && fit(term, &p.id, &app.name).is_some()
            })
        })
}

/// Something installed on this computer.
#[derive(Debug, Clone, PartialEq)]
pub enum Installed<'a> {
    Store(&'a App, &'a Package),
    AppImage(&'a ManagedApp),
}

impl Installed<'_> {
    pub fn name(&self) -> &str {
        match self {
            Self::Store(app, _) => &app.name,
            Self::AppImage(app) => &app.name,
        }
    }

    pub fn id(&self) -> &str {
        match self {
            Self::Store(_, package) => &package.id,
            Self::AppImage(app) => app.id.as_deref().unwrap_or_default(),
        }
    }

    pub fn source(&self) -> Source {
        match self {
            Self::Store(_, package) => Source::Store(package.format),
            Self::AppImage(_) => Source::AppImage,
        }
    }
}

pub fn source_name(source: Source) -> &'static str {
    match source {
        Source::Store(format) => format.display_name(),
        Source::AppImage => "AppImage",
    }
}

/// Finds an installed app; `appimages` may hold files that are not added yet,
/// which do not count.
pub fn installed<'a>(
    apps: &'a [App],
    appimages: &'a [ManagedApp],
    term: &str,
    source: Option<Source>,
) -> Found<Installed<'a>> {
    let all: Vec<Installed<'a>> = apps
        .iter()
        .flat_map(|app| app.packages.iter().map(move |p| (app, p)))
        .filter(|(_, p)| p.state.is_installed())
        .map(|(app, p)| Installed::Store(app, p))
        .chain(
            appimages
                .iter()
                .filter(|a| a.id.is_some())
                .map(Installed::AppImage),
        )
        .filter(|i| source.is_none_or(|s| i.source() == s))
        .collect();
    // Every fit counts, not only the best: `firefox` is the id of the snap,
    // but may just as well mean the Flatpak installed next to it.
    let exact: Vec<_> = all
        .iter()
        .filter(|i| {
            let package_name = match i {
                Installed::Store(_, p) => p.name.as_str(),
                Installed::AppImage(_) => "",
            };
            [i.name(), package_name]
                .iter()
                .any(|name| fit(term, i.id(), name).is_some())
        })
        .cloned()
        .collect();
    if !exact.is_empty() {
        return Found::of(exact);
    }
    let wanted = compact(term);
    let similar: Vec<_> = all
        .into_iter()
        .filter(|i| {
            // Libraries and the like would only be noise in a guess.
            let listed = match i {
                Installed::Store(_, p) => !p.bare || p.manual,
                Installed::AppImage(_) => true,
            };
            listed
                && !wanted.is_empty()
                && (compact(i.name()).contains(&wanted) || compact(i.id()).contains(&wanted))
        })
        .take(CHOICES)
        .collect();
    if similar.is_empty() {
        Found::Nothing
    } else {
        Found::Several(similar)
    }
}

/// Lets the user choose between `list`; without a terminal the choices are
/// part of the error.
pub fn choose<T>(
    term: &Term,
    ask: bool,
    wanted: &str,
    mut list: Vec<T>,
    row: impl Fn(&T) -> Vec<Cell>,
) -> Result<T, Failure> {
    let heading = tr!("No single app is called “{0}”. These come close:", wanted);
    let numbered: Vec<Vec<Cell>> = list
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let mut cells = vec![cell(format!("{}", i + 1), Style::Dim)];
            cells.extend(row(item));
            cells
        })
        .collect();
    let table = term.indented_table(&numbered);
    if !(ask && term.interactive) {
        return Err(Failure::new(
            NOT_FOUND,
            format!(
                "{heading}\n{table}{}",
                gettext("Use the exact name or id, or choose a format like --flatpak.")
            ),
        ));
    }
    term.line(&heading);
    term.print(&table);
    match term.choose(list.len()) {
        Some(index) => Ok(list.swap_remove(index)),
        None => Err(Failure::declined()),
    }
}

/// A local file named on the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalFile {
    Package(PathBuf, PackageFormat),
    AppImage(PathBuf),
}

/// The file `word` names: a path, or a name with a known extension.
/// `None` when it is the name of an app.
pub fn local_file(word: &str) -> Result<Option<LocalFile>, Failure> {
    let path = Path::new(word);
    let format = package_file::format_of(path);
    let appimage = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("appimage"));
    let known = format.is_some() || appimage;
    let is_file = word.contains('/') || (known && path.exists());
    if !is_file {
        return Ok(None);
    }
    let path = std::fs::canonicalize(path)
        .ok()
        .filter(|p| p.is_file())
        .ok_or_else(|| Failure::new(NOT_FOUND, tr!("There is no file {0}", word)))?;
    match (format, appimage) {
        (Some(format), _) => Ok(Some(LocalFile::Package(path, format))),
        (_, true) => Ok(Some(LocalFile::AppImage(path))),
        _ => Err(Failure::error(tr!(
            "{0} is not a package file or an AppImage",
            word
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use PackageFormat::{Apt, Flatpak, Snap};
    use atlas_core::model::InstallState;

    fn package(format: PackageFormat, id: &str, name: &str) -> Package {
        let mut p = Package::new(format, id, name);
        p.verified = true;
        p
    }

    fn app(name: &str, packages: Vec<Package>) -> App {
        let mut iter = packages.into_iter();
        let mut app = App::from_package(iter.next().unwrap());
        app.name = name.into();
        app.packages.extend(iter);
        app
    }

    fn installed_package(format: PackageFormat, id: &str, name: &str) -> Package {
        let mut p = package(format, id, name);
        p.state = InstallState::Installed { version: None };
        p
    }

    fn store() -> Vec<App> {
        vec![
            app(
                "Firefox",
                vec![
                    package(Flatpak, "org.mozilla.firefox", "Firefox"),
                    package(Snap, "firefox", "firefox"),
                ],
            ),
            app(
                "Fire Player",
                vec![package(Flatpak, "org.fire.Player", "Fire Player")],
            ),
            app("Player", vec![package(Snap, "player", "Player")]),
        ]
    }

    fn found(term: &str, format: Option<PackageFormat>) -> Vec<String> {
        match store_app(&store(), &Config::default(), term, format) {
            Found::One(app) => vec![app.name.clone()],
            Found::Several(list) => {
                let mut names = vec!["?".to_owned()];
                names.extend(list.iter().map(|a| a.name.clone()));
                names
            }
            Found::Nothing => Vec::new(),
        }
    }

    #[test]
    fn exact_names_and_ids_pick_one_app() {
        assert_eq!(found("firefox", None), ["Firefox"]);
        assert_eq!(found("ORG.mozilla.Firefox", None), ["Firefox"]);
        assert_eq!(found("fire-player", None), ["Fire Player"]);
        // An id wins over the short id of another app.
        assert_eq!(found("player", None), ["Player"]);
        assert_eq!(found("player", Some(Flatpak)), ["Fire Player"]);
    }

    #[test]
    fn the_preferred_format_decides_between_equal_ids() {
        let apps = vec![
            app("Firefox", vec![package(Apt, "firefox", "Transitional")]),
            app("Firefox", vec![package(Snap, "firefox", "Firefox")]),
        ];
        let mut config = Config::default();
        let format = |config: &Config, term: &str| match store_app(&apps, config, term, None) {
            Found::One(app) => Some(app.packages[0].format),
            _ => None,
        };
        assert_eq!(format(&config, "firefox"), Some(Snap));
        config.formats.prefer(Apt);
        assert_eq!(format(&config, "firefox"), Some(Apt));
    }

    #[test]
    fn similar_names_are_never_picked() {
        // Even a single similar app has to be chosen by the user.
        assert_eq!(found("firefx", None), ["?", "Firefox"]);
        assert!(found("qqqqqq", None).is_empty());
        assert!(found("firefox", Some(Apt)).is_empty());
    }

    #[test]
    fn unverified_apps_are_explained() {
        let mut apps = store();
        apps[2].packages[0].verified = false;
        let mut config = Config::default();
        assert!(!hidden_as_unverified(&apps, &config, "player"));
        config.formats.only_verified = true;
        assert!(hidden_as_unverified(&apps, &config, "player"));
        assert!(!hidden_as_unverified(&apps, &config, "firefox"));
    }

    #[test]
    fn both_installed_formats_are_offered() {
        let apps = vec![app(
            "Firefox",
            vec![
                installed_package(Flatpak, "org.mozilla.firefox", "Firefox"),
                installed_package(Snap, "firefox", "Firefox"),
            ],
        )];
        let pick = |term: &str, source| match installed(&apps, &[], term, source) {
            Found::One(i) => vec![i.id().to_owned()],
            Found::Several(list) => list.iter().map(|i| i.id().to_owned()).collect(),
            Found::Nothing => Vec::new(),
        };
        assert_eq!(pick("Firefox", Some(Source::Store(Snap))), ["firefox"]);
        assert_eq!(pick("org.mozilla.firefox", None), ["org.mozilla.firefox"]);
        assert_eq!(pick("firefox", None).len(), 2);
        assert_eq!(pick("fire", None).len(), 2);
        assert!(pick("firefox", Some(Source::AppImage)).is_empty());
    }

    #[test]
    fn files_and_names_are_told_apart() {
        let dir = std::env::temp_dir().join(format!("atlas-cli-files-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let deb = dir.join("a.deb");
        let text = dir.join("a.txt");
        std::fs::write(&deb, "").unwrap();
        std::fs::write(&text, "").unwrap();
        let of = |p: &Path| local_file(p.to_str().unwrap());
        assert!(matches!(of(&deb), Ok(Some(LocalFile::Package(_, Apt)))));
        assert!(of(&text).is_err());
        assert_eq!(of(&dir.join("b.deb")).unwrap_err().code, NOT_FOUND);
        assert!(matches!(local_file("firefox"), Ok(None)));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
