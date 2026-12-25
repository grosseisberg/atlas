//! What every frontend needs to open the store: its backends, and the merged
//! app list from the cache or from the backends (ADR-054).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crate::backends::apt::AptBackend;
use crate::backends::flatpak::FlatpakBackend;
use crate::backends::rpm::RpmBackend;
use crate::backends::snap::SnapBackend;
use crate::backends::{Backend, native_format, usable_formats};
use crate::cache::{CatalogCache, Snapshot};
use crate::catalog::{self, LoadError, LoadStep, Loaded};
use crate::config::{Config, FormatsConfig};
use crate::discover::flathub::{self, FlathubStats};
use crate::discover::popcon::{self, Popcon};
use crate::model::{InstallState, Package, PackageFormat};
use crate::timing;

/// Creates the backend of every format this system can use.
pub fn create_backends(config: &Config) -> Vec<Arc<dyn Backend>> {
    let mut backends: Vec<Arc<dyn Backend>> = Vec::new();
    // Ubuntu comes without Flatpak, Fedora without snapd, and only some
    // systems have packages Atlas can manage; none of it is an error.
    if FlatpakBackend::is_present() {
        backends.push(Arc::new(FlatpakBackend::new(config.flatpak.clone())));
    }
    if SnapBackend::is_present() {
        backends.push(Arc::new(SnapBackend::new(config.snap.clone())));
    }
    match native_format() {
        Some(PackageFormat::Apt) => backends.push(Arc::new(AptBackend::new())),
        Some(PackageFormat::Rpm) => backends.push(Arc::new(RpmBackend::new())),
        _ => {}
    }
    backends
}

/// Whether Flatpak apps come from Flathub, whose statistics then rank them.
fn uses_flathub(config: &Config) -> bool {
    config.formats.is_enabled(PackageFormat::Flatpak)
        && config.flatpak.remotes.iter().any(|r| r == "flathub")
}

/// Loads every backend, with the popularity data that ranks the apps.
pub async fn load(
    backends: &[Arc<dyn Backend>],
    config: &Config,
    cache: Option<&CatalogCache>,
) -> (Loaded, Option<FlathubStats>) {
    let cache_dir = cache.map(|c| c.dir().to_owned());
    let stats_dir = cache_dir.clone().filter(|_| uses_flathub(config));
    let has_apt = backends.iter().any(|b| b.format() == PackageFormat::Apt);
    let popcon_dir = cache_dir.filter(|_| has_apt && config.formats.is_enabled(PackageFormat::Apt));
    let (mut loaded, stats, popcon) = tokio::join!(
        timing::timed(
            "catalogs",
            catalog::load_with_cache(backends, &config.formats, cache)
        ),
        timing::timed("flathub stats", async {
            match stats_dir {
                Some(dir) => flathub::load_or_fetch(Some(dir)).await,
                None => None,
            }
        }),
        timing::timed("popcon", async {
            match popcon_dir {
                Some(dir) => popcon::load_or_fetch(dir).await,
                None => None,
            }
        })
    );
    if let Some(stats) = &stats {
        stats.apply(&mut loaded.apps);
    }
    if let Some(popcon) = &popcon {
        popcon.apply(&mut loaded.apps);
    }
    (loaded, stats)
}

/// `formats` without those missing on this system, whose apps may still be
/// in the cache from before their tool was removed.
fn usable_only(formats: &FormatsConfig, usable: &[PackageFormat]) -> FormatsConfig {
    let mut formats = formats.clone();
    for format in PackageFormat::ALL {
        if !usable.contains(&format) {
            formats.set_enabled(format, false);
        }
    }
    formats
}

/// Like [`load`], from the cache alone; `None` when nothing is cached.
/// Blocking: reads and parses files.
pub fn load_cached(
    cache: &CatalogCache,
    config: &Config,
) -> Option<(Loaded, Option<FlathubStats>)> {
    let formats = usable_only(&config.formats, &usable_formats());
    let mut loaded = catalog::load_cached(cache, &formats)?;
    let stats = apply_cached_popularity(cache, config, &mut loaded);
    Some((loaded, stats))
}

fn apply_cached_popularity(
    cache: &CatalogCache,
    config: &Config,
    loaded: &mut Loaded,
) -> Option<FlathubStats> {
    let stats = uses_flathub(config)
        .then(|| FlathubStats::load(cache.dir()))
        .flatten();
    if let Some(stats) = &stats {
        stats.apply(&mut loaded.apps);
    }
    if config.formats.is_enabled(PackageFormat::Apt)
        && let Some((popcon, _)) = Popcon::load(cache.dir())
    {
        popcon.apply(&mut loaded.apps);
    }
    stats
}

/// Like [`load`] without the wait: catalogs come from the cache when every
/// one is younger than `max_age`, while the installed packages are read from
/// this computer. Known updates of the last check stay marked. Falls back to
/// [`load`] when a catalog is missing or too old.
pub async fn load_quick(
    backends: &[Arc<dyn Backend>],
    config: &Config,
    cache: &CatalogCache,
    max_age: Duration,
) -> (Loaded, Option<FlathubStats>) {
    let mut wanted = Vec::new();
    for backend in backends {
        if config.formats.is_enabled(backend.format()) && backend.is_available().await {
            wanted.push(Arc::clone(backend));
        }
    }
    let mut tasks = Vec::new();
    for backend in wanted {
        let cache = cache.clone();
        tasks.push(tokio::spawn(async move {
            let format = backend.format();
            let (snapshot, installed) = tokio::join!(
                tokio::task::spawn_blocking(move || cache.load(format)),
                backend.installed_local()
            );
            (format, snapshot.ok().flatten(), installed)
        }));
    }
    let mut packages = Vec::new();
    let mut installed_all = Vec::new();
    let mut errors = Vec::new();
    let now = SystemTime::now();
    let mut fresh = true;
    for task in tasks {
        let Ok((format, snapshot, installed)) = task.await else {
            fresh = false;
            continue;
        };
        let Some(snapshot) = snapshot.filter(|s| is_fresh(s, now, max_age)) else {
            fresh = false;
            continue;
        };
        packages.extend(snapshot.catalog);
        match installed {
            Ok(list) => installed_all.extend(keep_updates(list, &snapshot.installed)),
            Err(error) => {
                installed_all.extend(snapshot.installed);
                errors.push(LoadError {
                    format,
                    step: LoadStep::Installed,
                    error,
                    cached: None,
                });
            }
        }
    }
    if !fresh {
        return load(backends, config, Some(cache)).await;
    }
    catalog::apply_installed(&mut packages, installed_all);
    let mut loaded = Loaded {
        apps: catalog::merge(packages, &config.formats.priority),
        errors,
        system_updates: Vec::new(),
    };
    let stats = apply_cached_popularity(cache, config, &mut loaded);
    (loaded, stats)
}

/// Whether `snapshot` is younger than `max_age`; one from the future (the
/// clock was changed) is not.
fn is_fresh(snapshot: &Snapshot, now: SystemTime, max_age: Duration) -> bool {
    now.duration_since(snapshot.saved_time())
        .is_ok_and(|age| age < max_age)
}

/// `local` with the updates `known` from the last check, for packages whose
/// installed version did not change since.
fn keep_updates(mut local: Vec<Package>, known: &[Package]) -> Vec<Package> {
    let updates: HashMap<&str, &InstallState> = known
        .iter()
        .filter(|p| matches!(p.state, InstallState::UpdateAvailable { .. }))
        .map(|p| (p.id.as_str(), &p.state))
        .collect();
    for package in &mut local {
        let InstallState::Installed { version } = &package.state else {
            continue;
        };
        if let Some(state @ InstallState::UpdateAvailable { installed, .. }) =
            updates.get(package.id.as_str())
            && installed == version
        {
            package.state = (*state).clone();
        }
    }
    local
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(id: &str, state: InstallState) -> Package {
        let mut package = Package::new(PackageFormat::Snap, id, id);
        package.state = state;
        package
    }

    fn installed(version: &str) -> InstallState {
        InstallState::Installed {
            version: Some(version.into()),
        }
    }

    #[test]
    fn known_updates_last_until_the_version_changes() {
        let update = InstallState::UpdateAvailable {
            installed: Some("1".into()),
            available: Some("2".into()),
        };
        let known = [
            package("same", update.clone()),
            package("updated", update.clone()),
            package("removed", update.clone()),
        ];
        let local = vec![
            package("same", installed("1")),
            package("updated", installed("2")),
            package("new", installed("1")),
        ];
        let states: Vec<_> = keep_updates(local, &known)
            .into_iter()
            .map(|p| p.state)
            .collect();
        assert_eq!(states, [update, installed("2"), installed("1")]);
    }

    #[test]
    fn formats_without_their_tool_are_left_out() {
        use PackageFormat::{Apt, Flatpak, Snap};
        let mut formats = FormatsConfig::default();
        formats.set_enabled(Apt, false);
        let left: Vec<_> = usable_only(&formats, &[Snap, Apt]).enabled().collect();
        assert_eq!(left, [Snap]);
        assert!(formats.is_enabled(Flatpak));
        assert_eq!(usable_only(&formats, &[]).enabled().count(), 0);
    }

    #[test]
    fn snapshots_expire() {
        let snapshot = Snapshot::new(PackageFormat::Snap, Vec::new(), Vec::new());
        let day = Duration::from_secs(86_400);
        let saved = snapshot.saved_time();
        assert!(is_fresh(&snapshot, saved + day / 2, day));
        assert!(!is_fresh(&snapshot, saved + day, day));
        assert!(!is_fresh(&snapshot, saved - day, day));
    }
}
