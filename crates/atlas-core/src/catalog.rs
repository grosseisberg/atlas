//! Catalog merging (see ADR-009).
//!
//! Groups the same application coming from different formats
//! (Flatpak, Snap, AppImage) into a single [`App`], applies installed state,
//! and loads everything from the enabled backends concurrently.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::SystemTime;

use tokio::task::JoinSet;

use crate::backends::Backend;
use crate::cache::{CatalogCache, Snapshot};
use crate::config::FormatsConfig;
use crate::error::AtlasError;
use crate::model::{App, InstallState, Package, PackageFormat};
use crate::search::Query;
use crate::timing;

/// Merge key for a name: lowercase ASCII letters and digits only
/// (`"Draw.io"` → `"drawio"`). Non-ASCII letters are kept, lowercased.
pub fn merge_key(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Keys a package can be matched by: its name, plus its id for Snap
/// (snap names are human-readable, e.g. `session-desktop`).
fn keys(package: &Package) -> Vec<String> {
    let mut keys = vec![merge_key(&package.name)];
    if package.format == PackageFormat::Snap {
        let id_key = merge_key(&package.id);
        if !keys.contains(&id_key) {
            keys.push(id_key);
        }
    }
    keys.retain(|k| !k.is_empty());
    keys
}

/// Comparable form of a homepage URL: host without `www.` plus path; for code
/// hosting sites only `owner/repo`, so repository sub-pages still match.
pub fn homepage_key(url: &str) -> Option<String> {
    let rest = url.trim();
    let rest = rest
        .split_once("://")
        .map_or(rest, |(_, after)| after)
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .to_lowercase();
    let (host, path) = rest.split_once('/').unwrap_or((rest.as_str(), ""));
    let host = host.strip_prefix("www.").unwrap_or(host);
    if host.is_empty() {
        return None;
    }
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    if matches!(host, "github.com" | "gitlab.com" | "codeberg.org") {
        let mut parts = path.split('/').filter(|p| !p.is_empty());
        let (owner, repo) = (parts.next()?, parts.next()?);
        return Some(format!("{host}/{owner}/{repo}"));
    }
    Some(if path.is_empty() {
        host.to_owned()
    } else {
        format!("{host}/{path}")
    })
}

/// Whether a package and an app share a homepage or developer.
fn has_evidence(package: &Package, app: &App) -> bool {
    let home = package.homepage.as_deref().and_then(homepage_key);
    let developer = package.developer.as_deref().map(str::to_lowercase);
    app.packages.iter().any(|other| {
        let same_home = home.is_some() && home == other.homepage.as_deref().and_then(homepage_key);
        let same_dev = developer.as_deref().is_some_and(|d| {
            !d.trim().is_empty()
                && other.developer.as_deref().map(str::to_lowercase).as_deref() == Some(d)
        });
        same_home || same_dev
    })
}

/// Groups packages into apps.
///
/// Formats are processed in `priority` order, so each app's first package is
/// its most preferred one. Packages match by [`merge_key`]; an app never holds
/// two packages of the same format. When the name is ambiguous (several
/// candidate apps, or several packages of one format sharing the name), a
/// shared homepage or developer is required; otherwise the package stays separate.
/// APT packages always need that evidence.
pub fn merge(packages: Vec<Package>, priority: &[PackageFormat]) -> Vec<App> {
    let mut by_format: HashMap<PackageFormat, Vec<Package>> = HashMap::new();
    for package in packages {
        by_format.entry(package.format).or_default().push(package);
    }
    let mut order: Vec<PackageFormat> = priority.to_vec();
    for format in PackageFormat::ALL {
        if !order.contains(&format) {
            order.push(format);
        }
    }

    let mut apps: Vec<App> = Vec::new();
    let mut index: HashMap<String, Vec<usize>> = HashMap::new();
    for format in order {
        let Some(mut group) = by_format.remove(&format) else {
            continue;
        };
        // Stable, input-order independent result.
        group.sort_by(|a, b| a.id.cmp(&b.id));
        let mut name_count: HashMap<String, usize> = HashMap::new();
        for package in &group {
            *name_count.entry(merge_key(&package.name)).or_default() += 1;
        }

        for package in group {
            let package_keys = keys(&package);
            let mut candidates: Vec<usize> = Vec::new();
            for key in &package_keys {
                for &i in index.get(key).into_iter().flatten() {
                    if !candidates.contains(&i) && apps[i].package(format).is_none() {
                        candidates.push(i);
                    }
                }
            }
            // Distribution package names are often generic (`signal`, `notes`),
            // so they always need a shared homepage or developer.
            let ambiguous = format.is_native()
                || name_count
                    .get(&merge_key(&package.name))
                    .is_some_and(|n| *n > 1);
            let target = if candidates.len() == 1 && !ambiguous {
                candidates.first().copied()
            } else {
                let mut supported = candidates
                    .iter()
                    .copied()
                    .filter(|&i| has_evidence(&package, &apps[i]));
                match (supported.next(), supported.next()) {
                    (Some(i), None) => Some(i),
                    _ => None,
                }
            };

            let i = match target {
                Some(i) => {
                    apps[i].packages.push(package);
                    i
                }
                None => {
                    apps.push(App::from_package(package));
                    apps.len() - 1
                }
            };
            for key in package_keys {
                let slot = index.entry(key).or_default();
                if !slot.contains(&i) {
                    slot.push(i);
                }
            }
        }
    }
    apps
}

/// Applies installed state to catalog packages, matched by format and id.
/// Installed packages missing from the catalog are appended.
pub fn apply_installed(packages: &mut Vec<Package>, installed: Vec<Package>) {
    let mut positions: HashMap<(PackageFormat, String), usize> = packages
        .iter()
        .enumerate()
        .map(|(i, p)| ((p.format, p.id.clone()), i))
        .collect();
    for package in installed {
        match positions.get(&(package.format, package.id.clone())) {
            Some(&i) => {
                let target = &mut packages[i];
                if target.bare && !package.bare {
                    // The installed files describe it better than the
                    // repository (an APT package without AppStream data).
                    let mut described = package;
                    described.developer = target.developer.take().or(described.developer);
                    described.verified = target.verified;
                    described.version = target.version.take().or(described.version);
                    described.download_size = target.download_size;
                    described.homepage = target.homepage.take().or(described.homepage);
                    described.system |= target.system;
                    if described.description.is_empty() {
                        described.description = std::mem::take(&mut target.description);
                    }
                    *target = described;
                } else {
                    target.state = package.state;
                    target.manual = package.manual;
                    // Parts of a desktop are only known from what is installed.
                    target.system |= package.system;
                    if target.icon.is_none() {
                        target.icon = package.icon;
                    }
                    if target.screenshots.is_empty() {
                        target.screenshots = package.screenshots;
                    }
                }
            }
            None => {
                positions.insert((package.format, package.id.clone()), packages.len());
                packages.push(package);
            }
        }
    }
}

/// Which backend call failed while loading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadStep {
    Catalog,
    Installed,
    Updates,
}

/// A backend failure that did not stop the others.
#[derive(Debug)]
pub struct LoadError {
    pub format: PackageFormat,
    pub step: LoadStep,
    pub error: AtlasError,
    /// The cached catalog loaded at this time was used instead (catalog step only).
    pub cached: Option<SystemTime>,
}

/// Result of [`load`]: merged apps plus per-backend failures.
#[derive(Debug, Default)]
pub struct Loaded {
    pub apps: Vec<App>,
    pub errors: Vec<LoadError>,
    pub system_updates: Vec<(PackageFormat, Vec<crate::model::SystemUpdate>)>,
}

/// Loads catalog and installed packages from every enabled backend
/// concurrently, applies installed state and merges the result.
/// A failing backend is reported in [`Loaded::errors`] and skipped.
pub async fn load(backends: &[Arc<dyn Backend>], formats: &FormatsConfig) -> Loaded {
    load_with_cache(backends, formats, None).await
}

/// Like [`load`], and with a `cache` every format whose catalog loaded is
/// saved to it, while a catalog that fails is replaced by its cached copy
/// (see [`LoadError::cached`]). Installed lists are never taken from the
/// cache: they come from the local system and stale ones would mislead.
pub async fn load_with_cache(
    backends: &[Arc<dyn Backend>],
    formats: &FormatsConfig,
    cache: Option<&CatalogCache>,
) -> Loaded {
    let mut tasks = JoinSet::new();
    let mut task_formats = HashMap::new();
    for backend in backends {
        let format = backend.format();
        if !formats.is_enabled(format) {
            continue;
        }
        let backend = Arc::clone(backend);
        let cache = cache.cloned();
        let handle = tasks.spawn(async move {
            let (catalog, installed) = tokio::join!(
                timing::timed(format!("{format} catalog"), backend.catalog()),
                timing::timed(format!("{format} installed"), backend.inventory()),
            );
            let catalog = match (catalog, cache) {
                (Ok(list), Some(cache)) => {
                    let saved = installed.as_ref().ok().map(|scan| scan.packages.clone());
                    save(cache, format, list, saved).await
                }
                (catalog, _) => catalog,
            };
            (format, catalog, installed)
        });
        task_formats.insert(handle.id(), format);
    }

    let mut packages = Vec::new();
    let mut system_updates = Vec::new();
    let mut installed_all = Vec::new();
    let mut errors = Vec::new();
    while let Some(joined) = tasks.join_next_with_id().await {
        let (format, catalog, installed) = match joined {
            Ok((_, result)) => result,
            Err(err) => {
                if let Some(&format) = task_formats.get(&err.id()) {
                    let cached = cache.and_then(|c| c.load(format)).map(|snapshot| {
                        let time = snapshot.saved_time();
                        packages.extend(snapshot.catalog);
                        time
                    });
                    errors.push(LoadError {
                        format,
                        step: LoadStep::Catalog,
                        error: AtlasError::Backend {
                            format,
                            message: format!("backend task failed: {err}"),
                        },
                        cached,
                    });
                }
                continue;
            }
        };
        match catalog {
            Ok(list) => packages.extend(list),
            Err(error) => {
                let cached = cache.and_then(|c| c.load(format)).map(|snapshot| {
                    let time = snapshot.saved_time();
                    packages.extend(snapshot.catalog);
                    time
                });
                errors.push(LoadError {
                    format,
                    step: LoadStep::Catalog,
                    error,
                    cached,
                });
            }
        }
        match installed {
            Ok(scan) => {
                installed_all.extend(scan.packages);
                match scan.system {
                    Ok(list) if !list.is_empty() => system_updates.push((format, list)),
                    Ok(_) => {}
                    Err(error) => errors.push(LoadError {
                        format,
                        step: LoadStep::Updates,
                        error,
                        cached: None,
                    }),
                }
            }
            Err(error) => errors.push(LoadError {
                format,
                step: LoadStep::Installed,
                error,
                cached: None,
            }),
        }
    }
    errors.sort_by_key(|e| (formats.rank(e.format), e.step == LoadStep::Installed));

    apply_installed(&mut packages, installed_all);
    Loaded {
        apps: merge(packages, &formats.priority),
        errors,
        system_updates,
    }
}

/// Saves a freshly loaded `catalog` and hands it back, so no copy of it is
/// needed. Without an `installed` list the one saved before is kept.
async fn save(
    cache: CatalogCache,
    format: PackageFormat,
    catalog: Vec<Package>,
    installed: Option<Vec<Package>>,
) -> crate::Result<Vec<Package>> {
    tokio::task::spawn_blocking(move || {
        let installed = installed
            .or_else(|| cache.load(format).map(|s| s.installed))
            .unwrap_or_default();
        let snapshot = Snapshot::new(format, catalog, installed);
        if let Err(e) = cache.store(&snapshot) {
            eprintln!("atlas: saving the {format} catalog: {e}");
        }
        snapshot.catalog
    })
    .await
    .map_err(|e| AtlasError::Backend {
        format,
        message: format!("saving the catalog failed: {e}"),
    })
}

/// Refreshes the package metadata of every backend at once (see
/// [`Backend::refresh_metadata`]), returning the failures.
pub async fn refresh_metadata(backends: &[Arc<dyn Backend>]) -> Vec<(PackageFormat, AtlasError)> {
    let mut tasks = JoinSet::new();
    for backend in backends {
        let backend = Arc::clone(backend);
        tasks.spawn(async move {
            let format = backend.format();
            let label = format!("{format} metadata refresh");
            (
                format,
                timing::timed(label, backend.refresh_metadata(true)).await,
            )
        });
    }
    let mut failures = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok((_, Ok(()))) => {}
            Ok((format, Err(error))) => failures.push((format, error)),
            Err(e) => eprintln!("atlas: metadata refresh task failed: {e}"),
        }
    }
    failures.sort_by_key(|(format, _)| *format);
    failures
}

/// Builds the catalog from the cached snapshots of the enabled formats,
/// without asking any backend; `None` when no format has a snapshot.
/// Blocking: reads and parses files.
pub fn load_cached(cache: &CatalogCache, formats: &FormatsConfig) -> Option<Loaded> {
    let mut packages = Vec::new();
    let mut installed = Vec::new();
    let mut found = false;
    for format in formats.enabled() {
        if let Some(snapshot) = cache.load(format) {
            found = true;
            packages.extend(snapshot.catalog);
            installed.extend(snapshot.installed);
        }
    }
    if !found {
        return None;
    }
    apply_installed(&mut packages, installed);
    Some(Loaded {
        apps: merge(packages, &formats.priority),
        errors: Vec::new(),
        system_updates: Vec::new(),
    })
}

/// Installed packages with an update available, as app index and package,
/// sorted by app name (case-insensitive) and format.
pub fn updates(apps: &[App]) -> Vec<(usize, &Package)> {
    let mut list: Vec<_> = apps
        .iter()
        .enumerate()
        .flat_map(|(index, app)| app.packages.iter().map(move |p| (index, p)))
        .filter(|(_, p)| matches!(p.state, InstallState::UpdateAvailable { .. }))
        .collect();
    list.sort_by_cached_key(|(index, p)| (apps[*index].name.to_lowercase(), p.format));
    list
}

/// Installed packages of enabled formats, as app index and package, sorted
/// by app name (case-insensitive) and format. Bare APT packages (command line
/// tools without AppStream data) only count when the user installed them, not
/// when they came as a dependency or with the base system: the list shows
/// the user's apps, not the package database.
pub fn installed<'a>(apps: &'a [App], formats: &FormatsConfig) -> Vec<(usize, &'a Package)> {
    let mut list: Vec<_> = apps
        .iter()
        .enumerate()
        .flat_map(|(index, app)| app.packages.iter().map(move |p| (index, p)))
        .filter(|(_, p)| {
            p.state.is_installed() && (!p.bare || p.manual) && formats.is_enabled(p.format)
        })
        .collect();
    list.sort_by_cached_key(|(index, p)| (apps[*index].name.to_lowercase(), p.format));
    list
}

/// `query` as the name of a package of the distribution (`format`) that `apps`
/// does not list, so `Backend::find` may know it.
pub fn unlisted_name<'a>(apps: &[App], query: Query<'a>, format: PackageFormat) -> Option<&'a str> {
    let name = query.text;
    let plausible = name.len() > 1 && !name.contains(char::is_whitespace);
    let wanted = plausible && query.format.is_none_or(|f| f == format);
    let listed = || {
        apps.iter()
            .flat_map(|a| &a.packages)
            .any(|p| p.format == format && p.id == name && !p.hidden)
    };
    (wanted && !listed()).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::ProgressTx;
    use crate::error::Result;
    use crate::model::Icon;
    use async_trait::async_trait;

    use PackageFormat::{Flatpak, Snap};

    const DEFAULT: [PackageFormat; 4] = PackageFormat::ALL;

    #[test]
    fn unlisted_names() {
        let mut library = pkg(PackageFormat::Rpm, "fuse-libs", "fuse-libs");
        library.hidden = true;
        let apps = [
            App::from_package(pkg(PackageFormat::Rpm, "gimp", "GIMP")),
            App::from_package(pkg(Flatpak, "vlc", "VLC")),
            App::from_package(library),
        ];
        let name = |q| unlisted_name(&apps, Query::parse(q), PackageFormat::Rpm);
        assert_eq!(name("gimp"), None);
        assert_eq!(name("vlc"), Some("vlc"));
        assert_eq!(name("rpm:fuse3-libs"), Some("fuse3-libs"));
        assert_eq!(name("fuse-libs"), Some("fuse-libs"), "looked at again");
        assert_eq!(name("snap:fuse3-libs"), None);
        assert_eq!(name("photo editor"), None);
    }

    fn pkg(format: PackageFormat, id: &str, name: &str) -> Package {
        Package::new(format, id, name)
    }

    fn with_home(mut p: Package, home: &str) -> Package {
        p.homepage = Some(home.into());
        p
    }

    fn ids(app: &App) -> Vec<String> {
        app.packages
            .iter()
            .map(|p| format!("{}:{}", p.format.as_str(), p.id))
            .collect()
    }

    #[test]
    fn merge_keys() {
        assert_eq!(merge_key("Draw.io"), "drawio");
        assert_eq!(merge_key("Session Desktop"), "sessiondesktop");
        assert_eq!(merge_key("Çizim-2"), "çizim2");
        assert_eq!(merge_key("++"), "");
    }

    #[test]
    fn homepage_keys() {
        assert_eq!(
            homepage_key("https://www.Example.org/app/").as_deref(),
            Some("example.org/app")
        );
        assert_eq!(homepage_key("http://kde.org").as_deref(), Some("kde.org"));
        assert_eq!(
            homepage_key("https://github.com/o/r/releases?x=1").as_deref(),
            Some("github.com/o/r")
        );
        assert_eq!(
            homepage_key("https://gitlab.com/o/r.git").as_deref(),
            Some("gitlab.com/o/r")
        );
        assert_eq!(homepage_key("https://github.com/o"), None);
        assert_eq!(homepage_key(""), None);
    }

    #[test]
    fn merges_same_name_across_formats() {
        let apps = merge(
            vec![
                pkg(Snap, "drawio", "draw.io"),
                pkg(Flatpak, "com.jgraph.drawio.desktop", "Draw.io"),
                pkg(Flatpak, "org.other.App", "Other"),
            ],
            &DEFAULT,
        );
        assert_eq!(apps.len(), 2);
        let drawio = apps.iter().find(|a| a.name == "Draw.io").unwrap();
        assert_eq!(
            ids(drawio),
            ["flatpak:com.jgraph.drawio.desktop", "snap:drawio"]
        );
        assert_eq!(drawio.key, "flatpak:com.jgraph.drawio.desktop");
    }

    #[test]
    fn priority_decides_first_package_and_display_name() {
        let apps = merge(
            vec![
                pkg(Flatpak, "org.mozilla.firefox", "Firefox"),
                pkg(Snap, "firefox", "firefox"),
            ],
            &[Snap, Flatpak],
        );
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].key, "snap:firefox");
        assert_eq!(apps[0].name, "firefox");
    }

    #[test]
    fn snap_id_is_an_alias() {
        let apps = merge(
            vec![
                pkg(Flatpak, "network.loki.Session", "Session Desktop"),
                pkg(Snap, "session-desktop", "Session"),
            ],
            &DEFAULT,
        );
        assert_eq!(apps.len(), 1);
    }

    #[test]
    fn ambiguous_name_needs_evidence() {
        let apps = merge(
            vec![
                with_home(
                    pkg(Flatpak, "org.gnome.Calculator", "Calculator"),
                    "https://apps.gnome.org/Calculator",
                ),
                with_home(
                    pkg(Flatpak, "org.kde.kalk", "Calculator"),
                    "https://apps.kde.org/kalk",
                ),
                with_home(
                    pkg(Snap, "gnome-calculator", "Calculator"),
                    "https://apps.gnome.org/Calculator/",
                ),
            ],
            &DEFAULT,
        );
        // GNOME flatpak + snap merge; the KDE flatpak stays alone.
        assert_eq!(apps.len(), 2);
        let gnome = apps
            .iter()
            .find(|a| a.key == "flatpak:org.gnome.Calculator")
            .unwrap();
        assert_eq!(
            ids(gnome),
            ["flatpak:org.gnome.Calculator", "snap:gnome-calculator"]
        );
    }

    #[test]
    fn ambiguous_incoming_format_needs_evidence() {
        let mut dev = pkg(Snap, "notes-b", "Notes");
        dev.developer = Some("Jane".into());
        let mut flatpak = pkg(Flatpak, "org.jane.Notes", "Notes");
        flatpak.developer = Some("jane".into());
        let apps = merge(vec![flatpak, pkg(Snap, "notes-a", "Notes"), dev], &DEFAULT);
        assert_eq!(apps.len(), 2);
        assert_eq!(ids(&apps[0]), ["flatpak:org.jane.Notes", "snap:notes-b"]);
    }

    #[test]
    fn never_merges_two_packages_of_one_format() {
        let apps = merge(
            vec![pkg(Snap, "foo", "Foo"), pkg(Snap, "foo-app", "Foo")],
            &DEFAULT,
        );
        assert_eq!(apps.len(), 2);
    }

    #[test]
    fn applies_installed_state_and_appends_missing() {
        let mut catalog = vec![pkg(Flatpak, "a", "A"), pkg(Snap, "b", "B")];
        let mut installed_a = pkg(Flatpak, "a", "A");
        installed_a.state = InstallState::UpdateAvailable {
            installed: Some("1".into()),
            available: Some("2".into()),
        };
        let mut extra = pkg(Snap, "c", "C");
        extra.state = InstallState::Installed { version: None };
        apply_installed(&mut catalog, vec![installed_a, extra]);
        assert_eq!(catalog.len(), 3);
        assert!(matches!(
            catalog[0].state,
            InstallState::UpdateAvailable { .. }
        ));
        assert_eq!(catalog[1].state, InstallState::NotInstalled);
        assert_eq!(catalog[2].id, "c");
        assert!(catalog[2].state.is_installed());
    }

    #[test]
    fn installed_metadata_replaces_bare_catalog_entry() {
        let mut repo = pkg(PackageFormat::Apt, "tool", "tool");
        repo.bare = true;
        repo.developer = Some("Ubuntu".into());
        repo.verified = true;
        repo.version = Some("2.0".into());
        let mut local = pkg(PackageFormat::Apt, "tool", "Tool");
        local.icon = Some(Icon::Themed("tool".into()));
        local.system = true;
        local.state = InstallState::Installed {
            version: Some("1.0".into()),
        };
        let mut catalog = vec![repo];
        apply_installed(&mut catalog, vec![local]);
        let tool = &catalog[0];
        assert_eq!(tool.name, "Tool");
        assert!(!tool.bare);
        assert_eq!(tool.icon, Some(Icon::Themed("tool".into())));
        assert!(tool.state.is_installed());
        assert_eq!(tool.developer.as_deref(), Some("Ubuntu"));
        assert!(tool.verified);
        assert_eq!(tool.version.as_deref(), Some("2.0"));
        assert!(tool.system, "known from the installed packages");
    }

    struct FakeBackend {
        format: PackageFormat,
        catalog: std::result::Result<Vec<Package>, String>,
        installed: Vec<Package>,
    }

    #[async_trait]
    impl Backend for FakeBackend {
        fn format(&self) -> PackageFormat {
            self.format
        }
        async fn is_available(&self) -> bool {
            true
        }
        async fn catalog(&self) -> Result<Vec<Package>> {
            self.catalog.clone().map_err(AtlasError::Network)
        }
        async fn inventory(&self) -> Result<crate::backends::Inventory> {
            Ok(crate::backends::Inventory {
                packages: self.installed.clone(),
                system: Ok(Vec::new()),
            })
        }
        async fn install(&self, _: &str, _: ProgressTx) -> Result<()> {
            Ok(())
        }
        async fn remove(&self, _: &str) -> Result<()> {
            Ok(())
        }
        async fn update(&self, _: &str, _: ProgressTx) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn scheduled_and_manual_checks_find_the_same_enabled_updates() {
        let backend = |format| {
            let mut app = pkg(format, "example", "Example");
            app.state = InstallState::UpdateAvailable {
                installed: Some("1".into()),
                available: Some("2".into()),
            };
            Arc::new(FakeBackend {
                format,
                catalog: Err("no catalog".into()),
                installed: vec![app],
            }) as Arc<dyn Backend>
        };
        let backends = vec![backend(Flatpak), backend(Snap)];
        let mut formats = FormatsConfig::default();
        formats.set_enabled(Snap, false);
        let manual = crate::updates::check(backends.clone(), &formats, None, true, |result| {
            assert!(matches!(
                result,
                crate::updates::Checked::Store {
                    format: Flatpak,
                    ..
                }
            ));
        })
        .await;
        let scheduled = crate::updates::check(backends, &formats, None, false, |_| {}).await;
        assert_eq!(manual.len(), 1);
        assert_eq!(scheduled, manual);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn load_merges_and_reports_failures() {
        let mut installed = pkg(Snap, "vlc", "VLC");
        installed.state = InstallState::Installed { version: None };
        let backends: Vec<Arc<dyn Backend>> = vec![
            Arc::new(FakeBackend {
                format: Flatpak,
                catalog: Ok(vec![pkg(Flatpak, "org.videolan.VLC", "VLC")]),
                installed: vec![],
            }),
            Arc::new(FakeBackend {
                format: Snap,
                catalog: Err("offline".into()),
                installed: vec![installed],
            }),
        ];
        let loaded = load(&backends, &FormatsConfig::default()).await;

        assert_eq!(loaded.apps.len(), 1);
        let vlc = &loaded.apps[0];
        assert_eq!(ids(vlc), ["flatpak:org.videolan.VLC", "snap:vlc"]);
        assert!(vlc.is_installed());
        assert_eq!(loaded.errors.len(), 1);
        assert_eq!(loaded.errors[0].format, Snap);
        assert_eq!(loaded.errors[0].step, LoadStep::Catalog);
    }

    fn fake(
        format: PackageFormat,
        catalog: std::result::Result<Vec<Package>, String>,
    ) -> Arc<dyn Backend> {
        Arc::new(FakeBackend {
            format,
            catalog,
            installed: vec![],
        })
    }

    #[tokio::test(flavor = "current_thread")]
    async fn load_saves_catalogs_and_falls_back_to_cache() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = CatalogCache::with_dir(dir.path());
        let formats = FormatsConfig::default();

        // Online: both catalogs load and are saved.
        let online = vec![
            fake(Flatpak, Ok(vec![pkg(Flatpak, "org.gimp.GIMP", "GIMP")])),
            fake(Snap, Ok(vec![pkg(Snap, "vlc", "VLC")])),
        ];
        let loaded = load_with_cache(&online, &formats, Some(&cache)).await;
        assert!(loaded.errors.is_empty());
        assert_eq!(cache.load(Snap).map(|s| s.catalog.len()), Some(1));
        assert_eq!(cache.load(Flatpak).map(|s| s.catalog.len()), Some(1));

        // Offline: the Snap catalog comes from the cache and is not overwritten.
        let offline = vec![
            fake(Flatpak, Ok(vec![pkg(Flatpak, "org.gimp.GIMP", "GIMP")])),
            fake(Snap, Err("offline".into())),
        ];
        let loaded = load_with_cache(&offline, &formats, Some(&cache)).await;
        let names: Vec<_> = loaded.apps.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["GIMP", "VLC"]);
        assert_eq!(loaded.errors.len(), 1);
        assert_eq!(loaded.errors[0].format, Snap);
        assert!(loaded.errors[0].cached.is_some());
        assert_eq!(cache.load(Snap).map(|s| s.catalog.len()), Some(1));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn failure_without_cache_has_no_fallback() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = CatalogCache::with_dir(dir.path());
        let backends = vec![fake(Snap, Err("offline".into()))];
        let loaded = load_with_cache(&backends, &FormatsConfig::default(), Some(&cache)).await;
        assert!(loaded.apps.is_empty());
        assert_eq!(loaded.errors[0].cached, None);
        assert_eq!(cache.load(Snap), None);
    }

    #[test]
    fn load_cached_merges_enabled_snapshots() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = CatalogCache::with_dir(dir.path());
        assert!(load_cached(&cache, &FormatsConfig::default()).is_none());

        let mut installed = pkg(Snap, "vlc", "VLC");
        installed.state = InstallState::Installed { version: None };
        let snap = Snapshot::new(Snap, vec![pkg(Snap, "vlc", "VLC")], vec![installed]);
        let flatpak = Snapshot::new(
            Flatpak,
            vec![pkg(Flatpak, "org.videolan.VLC", "VLC")],
            vec![],
        );
        cache.store(&snap).expect("store");
        cache.store(&flatpak).expect("store");

        let loaded = load_cached(&cache, &FormatsConfig::default()).expect("cached catalog");
        assert_eq!(loaded.apps.len(), 1);
        assert_eq!(
            ids(&loaded.apps[0]),
            ["flatpak:org.videolan.VLC", "snap:vlc"]
        );
        assert!(loaded.apps[0].is_installed());

        let snap_only = FormatsConfig {
            disabled: vec![Flatpak],
            ..FormatsConfig::default()
        };
        let loaded = load_cached(&cache, &snap_only).expect("cached catalog");
        assert_eq!(ids(&loaded.apps[0]), ["snap:vlc"]);
    }

    /// Times a start from the user's real catalog cache:
    /// `cargo test -p atlas-core --release -- --ignored --nocapture live_cached`.
    #[test]
    #[ignore = "needs a catalog cache from an earlier Atlas run"]
    fn live_cached() {
        let cache = CatalogCache::new().expect("cache dir");
        let start = std::time::Instant::now();
        let loaded = load_cached(&cache, &FormatsConfig::default()).expect("cached catalog");
        println!(
            "{} apps from the cache in {:?}",
            loaded.apps.len(),
            start.elapsed()
        );
    }

    /// Loads all real backends and prints merge statistics. Run with
    /// `cargo test -p atlas-core --release -- --ignored --nocapture live_catalog`.
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "needs flatpak, snapd and network access"]
    async fn live_catalog() {
        use crate::backends::{flatpak::FlatpakBackend, snap::SnapBackend};
        use crate::config::Config;

        let config = Config::default();
        let backends: Vec<Arc<dyn Backend>> = vec![
            Arc::new(FlatpakBackend::new(config.flatpak.clone())),
            Arc::new(SnapBackend::new(config.snap.clone())),
        ];
        let start = std::time::Instant::now();
        let loaded = load(&backends, &config.formats).await;
        println!("loaded in {:?}", start.elapsed());
        for e in &loaded.errors {
            println!("error: {} {:?}: {}", e.format, e.step, e.error);
        }
        let multi = loaded.apps.iter().filter(|a| a.packages.len() > 1).count();
        let all3 = loaded.apps.iter().filter(|a| a.packages.len() == 3).count();
        let installed = loaded.apps.iter().filter(|a| a.is_installed()).count();
        let packages: usize = loaded.apps.iter().map(|a| a.packages.len()).sum();
        println!(
            "{packages} packages → {} apps; {multi} in several formats, {all3} in all three; {installed} installed",
            loaded.apps.len()
        );
        for app in loaded
            .apps
            .iter()
            .filter(|a| a.packages.len() == 3)
            .take(15)
        {
            println!("  {}: {:?}", app.name, ids(app));
        }
        assert!(loaded.errors.is_empty());
    }

    #[test]
    fn lists_updates_sorted_by_name() {
        let outdated = |format, id: &str, name: &str| {
            let mut p = pkg(format, id, name);
            p.state = InstallState::UpdateAvailable {
                installed: None,
                available: None,
            };
            p
        };
        let mut current = pkg(Flatpak, "c", "Current");
        current.state = InstallState::Installed { version: None };
        let mut zed = App::from_package(outdated(Snap, "zed", "zed"));
        zed.packages.push(outdated(Flatpak, "dev.zed.Zed", "Zed"));
        let apps = vec![
            zed,
            App::from_package(current),
            App::from_package(pkg(Snap, "n", "Not Installed")),
            App::from_package(outdated(Flatpak, "a", "Atlas")),
        ];
        let list: Vec<_> = updates(&apps)
            .into_iter()
            .map(|(i, p)| (i, p.id.as_str()))
            .collect();
        assert_eq!(list, [(3, "a"), (0, "dev.zed.Zed"), (0, "zed")]);
    }

    #[test]
    fn lists_installed_apps_sorted_by_name() {
        let installed = |format, id: &str, name: &str| {
            let mut p = pkg(format, id, name);
            p.state = InstallState::Installed { version: None };
            p
        };
        let mut outdated = pkg(Flatpak, "b", "Beta");
        outdated.state = InstallState::UpdateAvailable {
            installed: None,
            available: None,
        };
        let mut dependency = installed(PackageFormat::Apt, "jq", "jq");
        dependency.bare = true;
        let mut tool = installed(PackageFormat::Apt, "fastfetch", "fastfetch");
        tool.bare = true;
        tool.manual = true;
        let mut zed = App::from_package(installed(Snap, "zed", "zed"));
        zed.packages.push(installed(Flatpak, "dev.zed.Zed", "Zed"));
        let apps = vec![
            zed,
            App::from_package(dependency),
            App::from_package(tool),
            App::from_package(pkg(Snap, "n", "Not Installed")),
            App::from_package(outdated),
            App::from_package(installed(Flatpak, "a", "atlas")),
        ];
        let formats = FormatsConfig::default();
        let list: Vec<_> = installed_ids(&apps, &formats);
        assert_eq!(
            list,
            [
                (5, "a"),
                (4, "b"),
                (2, "fastfetch"),
                (0, "dev.zed.Zed"),
                (0, "zed")
            ]
        );

        let no_snap = FormatsConfig {
            disabled: vec![Snap],
            ..FormatsConfig::default()
        };
        assert_eq!(
            installed_ids(&apps, &no_snap),
            [(5, "a"), (4, "b"), (2, "fastfetch"), (0, "dev.zed.Zed")]
        );
    }

    fn installed_ids<'a>(apps: &'a [App], formats: &FormatsConfig) -> Vec<(usize, &'a str)> {
        installed(apps, formats)
            .into_iter()
            .map(|(i, p)| (i, p.id.as_str()))
            .collect()
    }
}
