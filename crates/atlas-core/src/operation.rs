//! Install / update / remove operations and their effect on install state.

use std::collections::HashMap;

use tokio::sync::mpsc;

use crate::backends::{Backend, Progress};
use crate::error::{AtlasError, Result};
use crate::model::{App, InstallState, Package, PackageFormat};

/// An operation on one package.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Install,
    Update,
    Remove,
}

impl Operation {
    /// Operations offered for a package in `state`, primary first.
    pub fn available(state: &InstallState) -> &'static [Operation] {
        match state {
            InstallState::NotInstalled => &[Self::Install],
            InstallState::Installed { .. } => &[Self::Remove],
            InstallState::UpdateAvailable { .. } => &[Self::Update, Self::Remove],
        }
    }

    /// Operations offered for `package`: like [`Operation::available`], but
    /// without Remove for base system packages.
    pub fn for_package(package: &Package) -> Vec<Operation> {
        Self::available(&package.state)
            .iter()
            .copied()
            .filter(|op| !(package.system && *op == Self::Remove))
            .collect()
    }

    /// State of `package` after this operation succeeded.
    pub fn resulting_state(self, package: &Package) -> InstallState {
        match self {
            Self::Install => InstallState::Installed {
                version: package.version.clone(),
            },
            Self::Update => {
                let version = match &package.state {
                    InstallState::UpdateAvailable {
                        installed,
                        available,
                    } => available.clone().or_else(|| installed.clone()),
                    InstallState::Installed { version } => version.clone(),
                    InstallState::NotInstalled => package.version.clone(),
                };
                InstallState::Installed { version }
            }
            Self::Remove => InstallState::NotInstalled,
        }
    }

    /// Runs the operation on `backend`, calling `on_progress` for every
    /// progress report until the operation finishes.
    pub async fn run(
        self,
        backend: &dyn Backend,
        id: &str,
        mut on_progress: impl FnMut(Progress),
    ) -> Result<()> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let operation = async move {
            // `tx` is moved in and dropped on completion, ending the loop below.
            match self {
                Self::Install => backend.install(id, tx).await,
                Self::Update => backend.update(id, tx).await,
                Self::Remove => {
                    drop(tx);
                    backend.remove(id).await
                }
            }
        };
        let forward = async {
            while let Some(progress) = rx.recv().await {
                on_progress(progress);
            }
        };
        let (result, ()) = tokio::join!(operation, forward);
        result
    }

    /// Like [`Operation::run`], stopping the operation when `cancel`
    /// receives a request (see [`Backend::cancel`]). A cancelled operation
    /// ends with [`AtlasError::Cancelled`], unless it finished anyway. A
    /// request the backend refuses (e.g. APT while dpkg runs) goes to
    /// `on_refused` and the operation goes on.
    pub async fn run_cancellable(
        self,
        backend: &dyn Backend,
        id: &str,
        on_progress: impl FnMut(Progress),
        mut cancel: mpsc::UnboundedReceiver<()>,
        mut on_refused: impl FnMut(AtlasError),
    ) -> Result<()> {
        let operation = self.run(backend, id, on_progress);
        tokio::pin!(operation);
        let mut requested = false;
        let mut listening = true;
        loop {
            tokio::select! {
                result = &mut operation => {
                    return match result {
                        Err(_) if requested => Err(AtlasError::Cancelled),
                        other => other,
                    };
                }
                request = cancel.recv(), if listening => {
                    if request.is_none() {
                        // Nobody can cancel any more.
                        listening = false;
                        continue;
                    }
                    match backend.cancel(id).await {
                        // Dropping `operation` stops it.
                        Ok(false) => return Err(AtlasError::Cancelled),
                        Ok(true) => requested = true,
                        Err(e) => on_refused(e),
                    }
                }
            }
        }
    }
}

/// Sets the state of the package `format`/`id`, returning the index of the
/// app that contains it.
pub fn set_state(
    apps: &mut [App],
    format: PackageFormat,
    id: &str,
    state: InstallState,
) -> Option<usize> {
    apps.iter_mut().enumerate().find_map(|(index, app)| {
        let package = app
            .packages
            .iter_mut()
            .find(|p| p.format == format && p.id == id)?;
        package.state = state.clone();
        Some(index)
    })
}

/// Applies a freshly read installed list of `format` to `apps`: every
/// package of that format takes its state from the list, or becomes not
/// installed when the list lacks it. Corrects the state [`Operation::resulting_state`]
/// guessed, e.g. dependencies an APT operation installed or removed too.
/// Installed packages missing from `apps` are left for the next full load, and
/// [`Package::hidden`] ones keep their state: the list never has them.
/// Returns the indices of the apps that changed.
pub fn sync_installed(
    apps: &mut [App],
    format: PackageFormat,
    installed: Vec<Package>,
) -> Vec<usize> {
    let fresh: HashMap<String, Package> = installed
        .into_iter()
        .filter(|p| p.format == format)
        .map(|p| (p.id.clone(), p))
        .collect();
    let mut changed = Vec::new();
    for (index, app) in apps.iter_mut().enumerate() {
        let mut touched = false;
        for package in app
            .packages
            .iter_mut()
            .filter(|p| p.format == format && !p.hidden)
        {
            let (state, manual) = fresh
                .get(&package.id)
                .map_or((InstallState::NotInstalled, false), |p| {
                    (p.state.clone(), p.manual)
                });
            if package.state != state || package.manual != manual {
                package.state = state;
                package.manual = manual;
                touched = true;
            }
        }
        if touched {
            changed.push(index);
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::{ProgressStage, ProgressTx};
    use async_trait::async_trait;

    fn package(state: InstallState) -> Package {
        let mut p = Package::new(PackageFormat::Snap, "editor", "Editor");
        p.version = Some("2.0".into());
        p.state = state;
        p
    }

    #[test]
    fn available_follows_state() {
        use Operation::*;
        assert_eq!(Operation::available(&InstallState::NotInstalled), [Install]);
        assert_eq!(
            Operation::available(&InstallState::Installed { version: None }),
            [Remove]
        );
        let update = InstallState::UpdateAvailable {
            installed: None,
            available: None,
        };
        assert_eq!(Operation::available(&update), [Update, Remove]);
    }

    #[test]
    fn system_packages_cannot_be_removed() {
        use Operation::*;
        let mut p = package(InstallState::UpdateAvailable {
            installed: None,
            available: None,
        });
        assert_eq!(Operation::for_package(&p), [Update, Remove]);
        p.system = true;
        assert_eq!(Operation::for_package(&p), [Update]);
    }

    #[test]
    fn resulting_states() {
        let v = |s: &str| Some(s.to_owned());
        let fresh = package(InstallState::NotInstalled);
        assert_eq!(
            Operation::Install.resulting_state(&fresh),
            InstallState::Installed { version: v("2.0") }
        );
        let outdated = package(InstallState::UpdateAvailable {
            installed: v("1.0"),
            available: v("1.1"),
        });
        assert_eq!(
            Operation::Update.resulting_state(&outdated),
            InstallState::Installed { version: v("1.1") }
        );
        let unknown = package(InstallState::UpdateAvailable {
            installed: v("1.0"),
            available: None,
        });
        assert_eq!(
            Operation::Update.resulting_state(&unknown),
            InstallState::Installed { version: v("1.0") }
        );
        assert_eq!(
            Operation::Remove.resulting_state(&outdated),
            InstallState::NotInstalled
        );
    }

    #[test]
    fn sync_installed_corrects_only_its_format() {
        let installed = InstallState::Installed {
            version: Some("1.0".into()),
        };
        let mut guessed = Package::new(PackageFormat::Apt, "editor", "Editor");
        guessed.state = installed.clone();
        let mut gone = Package::new(PackageFormat::Apt, "old-lib-tool", "Tool");
        gone.state = installed.clone();
        gone.manual = true;
        let mut snap = Package::new(PackageFormat::Snap, "editor", "Editor");
        snap.state = installed.clone();
        let mut editor = App::from_package(guessed);
        editor.packages.push(snap);
        let mut apps = vec![
            editor,
            App::from_package(gone),
            App::from_package(Package::new(PackageFormat::Apt, "dep", "Dep")),
        ];

        // The editor kept its state; the tool went with it; a dependency came in.
        let mut editor_now = Package::new(PackageFormat::Apt, "editor", "Editor");
        editor_now.state = installed.clone();
        let mut dep_now = Package::new(PackageFormat::Apt, "dep", "Dep");
        dep_now.state = installed.clone();
        let fresh = vec![
            editor_now,
            dep_now,
            Package::new(PackageFormat::Apt, "unknown", "Unknown"),
        ];
        assert_eq!(sync_installed(&mut apps, PackageFormat::Apt, fresh), [1, 2]);
        assert_eq!(apps[0].packages[0].state, installed);
        assert_eq!(apps[0].packages[1].state, installed, "Snap untouched");
        assert_eq!(apps[1].packages[0].state, InstallState::NotInstalled);
        assert!(!apps[1].packages[0].manual);
        assert_eq!(apps[2].packages[0].state, installed);
        assert_eq!(apps.len(), 3);
    }

    #[test]
    fn hidden_packages_keep_their_state() {
        let mut library = Package::new(PackageFormat::Rpm, "fuse-libs", "fuse-libs");
        library.hidden = true;
        library.state = InstallState::Installed { version: None };
        let mut apps = [App::from_package(library)];
        assert!(sync_installed(&mut apps, PackageFormat::Rpm, Vec::new()).is_empty());
        assert!(apps[0].is_installed());
    }

    #[test]
    fn set_state_finds_package_across_apps() {
        let mut second = App::from_package(Package::new(PackageFormat::Flatpak, "b", "B"));
        second
            .packages
            .push(Package::new(PackageFormat::Snap, "b", "B"));
        let mut apps = vec![
            App::from_package(Package::new(PackageFormat::Snap, "a", "A")),
            second,
        ];
        let installed = InstallState::Installed { version: None };
        assert_eq!(
            set_state(&mut apps, PackageFormat::Snap, "b", installed.clone()),
            Some(1)
        );
        assert_eq!(apps[1].packages[1].state, installed);
        assert_eq!(apps[1].packages[0].state, InstallState::NotInstalled);
        assert_eq!(
            set_state(&mut apps, PackageFormat::Snap, "missing", installed),
            None
        );
    }

    struct Fake;

    #[async_trait]
    impl Backend for Fake {
        fn format(&self) -> PackageFormat {
            PackageFormat::Snap
        }
        async fn is_available(&self) -> bool {
            true
        }
        async fn catalog(&self) -> Result<Vec<Package>> {
            Ok(Vec::new())
        }
        async fn inventory(&self) -> Result<crate::backends::Inventory> {
            Ok(crate::backends::Inventory {
                packages: Vec::new(),
                system: Ok(Vec::new()),
            })
        }
        async fn install(&self, _: &str, progress: ProgressTx) -> Result<()> {
            for fraction in [0.5, 1.0] {
                let _ = progress.send(Progress {
                    stage: ProgressStage::Downloading,
                    fraction: Some(fraction),
                    bytes: None,
                    message: None,
                });
            }
            Ok(())
        }
        async fn remove(&self, id: &str) -> Result<()> {
            Err(crate::AtlasError::NotFound {
                format: PackageFormat::Snap,
                id: id.to_owned(),
            })
        }
        async fn update(&self, _: &str, _: ProgressTx) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn run_forwards_progress_and_result() {
        let mut seen = Vec::new();
        Operation::Install
            .run(&Fake, "editor", |p| seen.push(p.fraction))
            .await
            .unwrap();
        assert_eq!(seen, [Some(0.5), Some(1.0)]);

        let mut calls = 0;
        let result = Operation::Remove.run(&Fake, "editor", |_| calls += 1).await;
        assert!(result.is_err());
        assert_eq!(calls, 0);
    }

    /// How [`Slow`] answers a cancel request.
    #[derive(Clone, Copy)]
    enum CancelMode {
        Drop,
        Request,
        Refuse,
    }

    /// Installs until told to stop (or forever when nobody does).
    struct Slow {
        mode: CancelMode,
        stop: tokio::sync::Notify,
    }

    #[async_trait]
    impl Backend for Slow {
        fn format(&self) -> PackageFormat {
            PackageFormat::Apt
        }
        async fn is_available(&self) -> bool {
            true
        }
        async fn catalog(&self) -> Result<Vec<Package>> {
            Ok(Vec::new())
        }
        async fn inventory(&self) -> Result<crate::backends::Inventory> {
            Ok(crate::backends::Inventory {
                packages: Vec::new(),
                system: Ok(Vec::new()),
            })
        }
        async fn install(&self, _: &str, _: ProgressTx) -> Result<()> {
            self.stop.notified().await;
            Err(crate::AtlasError::Backend {
                format: PackageFormat::Apt,
                message: "the operation was cancelled".into(),
            })
        }
        async fn remove(&self, _: &str) -> Result<()> {
            Ok(())
        }
        async fn update(&self, _: &str, _: ProgressTx) -> Result<()> {
            Ok(())
        }
        async fn cancel(&self, _: &str) -> Result<bool> {
            match self.mode {
                CancelMode::Drop => Ok(false),
                CancelMode::Request => {
                    self.stop.notify_one();
                    Ok(true)
                }
                CancelMode::Refuse => Err(crate::AtlasError::Backend {
                    format: PackageFormat::Apt,
                    message: "cannot cancel now".into(),
                }),
            }
        }
    }

    async fn cancel_once(mode: CancelMode) -> (Result<()>, usize) {
        let backend = Slow {
            mode,
            stop: tokio::sync::Notify::new(),
        };
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(()).unwrap();
        let mut refused = 0;
        let run = Operation::Install.run_cancellable(&backend, "x", |_| {}, rx, |_| refused += 1);
        // A refused request leaves it running; give up after a moment.
        let result = tokio::time::timeout(std::time::Duration::from_millis(50), run)
            .await
            .unwrap_or(Ok(()));
        drop(tx);
        (result, refused)
    }

    #[tokio::test]
    async fn cancelling_drops_or_waits_for_the_backend() {
        let (result, _) = cancel_once(CancelMode::Drop).await;
        assert!(matches!(result, Err(AtlasError::Cancelled)));
        // The backend's own "cancelled" failure becomes `Cancelled`.
        let (result, _) = cancel_once(CancelMode::Request).await;
        assert!(matches!(result, Err(AtlasError::Cancelled)));
        let (result, refused) = cancel_once(CancelMode::Refuse).await;
        assert!(result.is_ok(), "still running when the timeout hit");
        assert_eq!(refused, 1);
    }

    #[tokio::test]
    async fn uncancelled_run_keeps_its_result() {
        let (tx, rx) = mpsc::unbounded_channel();
        drop(tx);
        let result = Operation::Remove
            .run_cancellable(&Fake, "editor", |_| {}, rx, |_| {})
            .await;
        assert!(matches!(result, Err(AtlasError::NotFound { .. })));
    }

    /// Installs and removes a real package. Changes the system, so it only
    /// runs on request:
    /// `ATLAS_LIVE_FORMAT=flatpak ATLAS_LIVE_ID=<id> cargo test -p atlas-core
    /// --release -- --ignored --nocapture live_install_remove`
    #[tokio::test]
    #[ignore]
    async fn live_install_remove() {
        use crate::backends::flatpak::FlatpakBackend;
        use crate::backends::snap::SnapBackend;
        use crate::config::Config;

        let (Ok(format), Ok(id)) = (
            std::env::var("ATLAS_LIVE_FORMAT"),
            std::env::var("ATLAS_LIVE_ID"),
        ) else {
            eprintln!("set ATLAS_LIVE_FORMAT and ATLAS_LIVE_ID");
            return;
        };
        let config = Config::load().unwrap();
        let backend: Box<dyn Backend> = match format.as_str() {
            "flatpak" => Box::new(FlatpakBackend::new(config.flatpak)),
            "snap" => Box::new(SnapBackend::new(config.snap)),
            other => panic!("unknown format {other}"),
        };
        let is_installed = |list: Vec<Package>| list.iter().any(|p| p.id == id);

        let start = std::time::Instant::now();
        let mut reports = 0;
        Operation::Install
            .run(backend.as_ref(), &id, |p| {
                reports += 1;
                eprintln!("  {:?} {:?} {:?}", p.stage, p.fraction, p.message);
            })
            .await
            .unwrap();
        eprintln!("installed in {:?} ({reports} reports)", start.elapsed());
        assert!(is_installed(backend.installed().await.unwrap()));

        let start = std::time::Instant::now();
        Operation::Remove
            .run(backend.as_ref(), &id, |_| {})
            .await
            .unwrap();
        eprintln!("removed in {:?}", start.elapsed());
        assert!(!is_installed(backend.installed().await.unwrap()));
    }
}
