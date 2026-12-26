//! Automatic installation of updates and removal of old kernels (ADR-068).
//!
//! A system service of Atlas (`atlas-maintenance.service`) does the work as
//! root, so nobody is asked for a password while it runs. Whether it installs
//! updates is one choice for the whole computer: the file [`FLAG`], written by
//! a small helper that polkit asks an administrator for. What belongs to a
//! single user (AppImages, their own Flatpak apps) is updated in their session,
//! which also tells them about the result in [`REPORT`].

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::mpsc;

use crate::appimage::AppImageManager;
use crate::backends::{self, Backend, apt, flatpak, packagekit};
use crate::config::Config;
use crate::model::{InstallState, PackageFormat};
use crate::{AtlasError, Result, self_update, store};

/// Exists while updates are installed automatically.
const FLAG: &str = "/var/lib/atlas-store/automatic-updates";
/// Touched after every complete run.
const LAST_RUN: &str = "/var/lib/atlas-store/last-run";
/// What the last run that changed something did.
const REPORT: &str = "/var/lib/atlas-store/last-updates";
/// Turns the choice on or off; part of the packages only.
const HELPER: &str = "/usr/libexec/atlas-store/automatic-updates";
/// A little less than a day, so a daily run does not drift.
const PERIOD: Duration = Duration::from_secs(20 * 3600);

/// Whether this installation can install updates automatically. Builds from
/// source come without the service.
pub fn is_available() -> bool {
    Path::new(HELPER).exists()
}

/// Whether updates are installed automatically on this computer.
pub fn is_enabled() -> bool {
    Path::new(FLAG).exists()
}

/// Asks an administrator for permission and changes the choice. Blocking.
pub fn set_enabled(on: bool) -> Result<()> {
    if is_enabled() == on {
        return Ok(());
    }
    let word = if on { "on" } else { "off" };
    let output = Command::new("pkexec")
        .args([HELPER, word])
        .output()
        .map_err(|e| AtlasError::io("pkexec", e))?;
    if output.status.success() {
        return Ok(());
    }
    Err(AtlasError::CommandFailed {
        command: format!("pkexec {HELPER} {word}"),
        code: output.status.code(),
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
    })
}

/// Result of the system service, for the sessions to announce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    /// Seconds since the Unix epoch.
    pub finished: u64,
    pub updated: u64,
    pub restart: bool,
}

impl Report {
    pub fn read() -> Option<Self> {
        Self::parse(&std::fs::read_to_string(REPORT).ok()?)
    }

    fn parse(text: &str) -> Option<Self> {
        let mut fields = text.split_whitespace();
        Some(Self {
            finished: fields.next()?.parse().ok()?,
            updated: fields.next()?.parse().ok()?,
            restart: fields.next()? == "1",
        })
    }

    fn text(self) -> String {
        let restart = u8::from(self.restart);
        format!("{} {} {restart}\n", self.finished, self.updated)
    }

    /// Replaces the file in one step: the sessions watch it.
    fn write(self) -> Result<()> {
        let part = format!("{REPORT}.part");
        std::fs::write(&part, self.text())
            .and_then(|()| std::fs::rename(&part, REPORT))
            .map_err(|e| AtlasError::io(REPORT, e))
    }
}

/// What a run did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tally {
    pub updated: u64,
    pub failed: u64,
}

impl Tally {
    fn add(&mut self, what: &str, result: Result<()>) {
        match result {
            Ok(()) => self.updated += 1,
            Err(e) => {
                self.failed += 1;
                eprintln!("atlas: updating {what}: {e}");
            }
        }
    }

    fn fail(&mut self, what: &str, error: &AtlasError) {
        self.failed += 1;
        eprintln!("atlas: {what}: {error}");
    }
}

/// The system service. Does nothing until a day after the last complete run;
/// the timer comes more often to make up for missed or failed ones.
pub async fn run_system() -> Result<()> {
    if !due(modified(LAST_RUN), SystemTime::now()) {
        return Ok(());
    }
    packagekit::run_in_background();
    let mut complete = true;
    if is_enabled() {
        if metered().await {
            eprintln!("atlas: metered connection, updates wait");
            complete = false;
        } else {
            // One user's settings must not decide for the computer.
            let backends = store::create_backends(&Config::default());
            let tally = update_all(&backends, is_enabled).await;
            complete = tally.failed == 0;
            if tally.updated > 0 {
                Report {
                    finished: now(),
                    updated: tally.updated,
                    restart: backends::restart_required(),
                }
                .write()?;
            }
        }
    }
    if backends::native_format() == Some(PackageFormat::Apt) {
        apt::remove_old_kernels().await?;
    }
    if complete {
        std::fs::write(LAST_RUN, "").map_err(|e| AtlasError::io(LAST_RUN, e))?;
    }
    Ok(())
}

/// Installs every pending update, one after another, as long as `wanted`.
async fn update_all(backends: &[Arc<dyn Backend>], wanted: impl Fn() -> bool) -> Tally {
    let mut tally = Tally::default();
    for backend in backends {
        let format = backend.format();
        if backend.refresh_finds_updates()
            && let Err(e) = backend.refresh_metadata(false).await
        {
            tally.fail(&format!("refreshing {format}"), &e);
        }
        // System components first: they can bring updates of apps with them,
        // so the apps are listed again afterwards.
        match backend.inventory().await.and_then(|scan| scan.system) {
            Ok(components) => {
                for component in components {
                    if !wanted() {
                        return tally;
                    }
                    let result = update(backend, &component.update_id).await;
                    tally.add(&format!("{format} {}", component.id), result);
                }
            }
            Err(e) => tally.fail(&format!("{format} system updates"), &e),
        }
        let mut apps: Vec<String> = match backend.inventory().await {
            Ok(scan) => scan
                .packages
                .into_iter()
                .filter(|p| matches!(p.state, InstallState::UpdateAvailable { .. }))
                .map(|p| p.id)
                .collect(),
            Err(e) => {
                tally.fail(&format!("{format} updates"), &e);
                continue;
            }
        };
        // Atlas itself goes last.
        apps.sort_by_key(|id| Some(id.as_str()) == self_update::package_name(format));
        for id in apps {
            if !wanted() {
                return tally;
            }
            let result = update(backend, &id).await;
            tally.add(&format!("{format} {id}"), result);
        }
    }
    tally
}

async fn update(backend: &Arc<dyn Backend>, id: &str) -> Result<()> {
    // Nobody watches the progress.
    let (progress, _) = mpsc::unbounded_channel();
    backend.update(id, progress).await
}

/// Updates what only the user's session can reach.
pub async fn run_session(manager: Option<Arc<AppImageManager>>) -> Tally {
    let mut tally = Tally::default();
    if metered().await {
        return tally;
    }
    if flatpak::FlatpakBackend::is_present() {
        match flatpak::update_user_apps().await {
            Ok(count) => tally.updated += count,
            Err(e) => tally.fail("updating the user's Flatpak apps", &e),
        }
    }
    let Some(manager) = manager else {
        return tally;
    };
    match manager.check_updates().await {
        Ok(updates) => {
            for update in updates {
                let (progress, _) = mpsc::unbounded_channel();
                let result = manager.update(&update.id, progress).await;
                tally.add(&update.id, result.map(drop));
            }
        }
        Err(e) => tally.fail("AppImage updates", &e),
    }
    tally
}

/// Whether NetworkManager calls the connection metered, or guesses so.
async fn metered() -> bool {
    const NAME: &str = "org.freedesktop.NetworkManager";
    let read = async {
        let bus = zbus::Connection::system().await?;
        let manager = zbus::Proxy::new(&bus, NAME, "/org/freedesktop/NetworkManager", NAME).await?;
        manager.get_property::<u32>("Metered").await
    };
    matches!(read.await, Ok(1 | 3))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn modified(path: &str) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

/// A clock that was set back must not stop the updates.
fn due(last: Option<SystemTime>, now: SystemTime) -> bool {
    last.is_none_or(|last| now.duration_since(last).is_ok_and(|age| age >= PERIOD) || last > now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::{Inventory, ProgressTx};
    use crate::model::{Package, SystemUpdate};
    use std::sync::Mutex;

    #[test]
    fn reports_survive_the_file() {
        let report = Report {
            finished: 1_798_000_000,
            updated: 3,
            restart: true,
        };
        assert_eq!(Report::parse(&report.text()), Some(report));
        assert_eq!(Report::parse(""), None);
        assert_eq!(Report::parse("1 x 0"), None);
    }

    #[test]
    fn runs_once_a_day() {
        let now = SystemTime::now();
        let hours = |h: u64| Duration::from_secs(h * 3600);
        assert!(due(None, now));
        assert!(!due(Some(now), now));
        assert!(!due(Some(now - hours(6)), now));
        assert!(due(Some(now - hours(24)), now));
        assert!(due(Some(now + hours(1)), now));
    }

    /// Records updates; the system update also brings the one of `shared`.
    #[derive(Default)]
    struct Fake(Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl Backend for Fake {
        fn format(&self) -> PackageFormat {
            PackageFormat::Apt
        }
        async fn is_available(&self) -> bool {
            true
        }
        async fn catalog(&self) -> Result<Vec<Package>> {
            Ok(Vec::new())
        }
        async fn inventory(&self) -> Result<Inventory> {
            let done = self.0.lock().unwrap().clone();
            let pending = |id: &str| {
                let mut package = Package::new(PackageFormat::Apt, id, id);
                let shared = id == "shared" && done.iter().any(|d| d == "system");
                package.state = if shared || done.iter().any(|d| d == id) {
                    InstallState::Installed { version: None }
                } else {
                    InstallState::UpdateAvailable {
                        installed: None,
                        available: None,
                    }
                };
                package
            };
            let system = SystemUpdate {
                update_id: "system".into(),
                id: "System Updates".into(),
                packages: Vec::new(),
                branch: String::new(),
                version: None,
            };
            Ok(Inventory {
                packages: ["atlas", "broken", "gimp", "shared"].map(pending).into(),
                system: Ok(vec![system]),
            })
        }
        async fn install(&self, _: &str, _: ProgressTx) -> Result<()> {
            Ok(())
        }
        async fn remove(&self, _: &str) -> Result<()> {
            Ok(())
        }
        async fn update(&self, id: &str, _: ProgressTx) -> Result<()> {
            if id == "broken" {
                return Err(AtlasError::Metadata("broken".into()));
            }
            self.0.lock().unwrap().push(id.to_owned());
            Ok(())
        }
    }

    #[tokio::test]
    async fn system_first_atlas_last_and_failures_do_not_stop() {
        let fake = Arc::new(Fake::default());
        let backends: Vec<Arc<dyn Backend>> = vec![fake.clone()];
        let tally = update_all(&backends, || true).await;
        assert_eq!(*fake.0.lock().unwrap(), ["system", "gimp", "atlas"]);
        assert_eq!((tally.updated, tally.failed), (3, 1));
    }

    #[tokio::test]
    async fn turning_it_off_stops_the_run() {
        let fake = Arc::new(Fake::default());
        let backends: Vec<Arc<dyn Backend>> = vec![fake.clone()];
        let watched = fake.clone();
        let wanted = move || watched.0.lock().unwrap().is_empty();
        assert_eq!(update_all(&backends, wanted).await.updated, 1);
    }
}
