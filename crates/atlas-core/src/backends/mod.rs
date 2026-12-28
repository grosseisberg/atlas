//! Package format backends.
//!
//! Each backend fetches catalog data and performs install / remove / update
//! operations for one package format, behind the common [`Backend`] trait.

pub mod apt;
mod critical;
pub mod flatpak;
pub mod local;
pub mod package_file;
pub mod package_icon;
pub mod packagekit;
pub mod rpm;
pub mod snap;
mod system_updates;

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use tokio::sync::mpsc;

use crate::error::Result;
use crate::model::{Package, PackageFormat, SystemUpdate, UnusedComponent};
use crate::operation::Operation;
use crate::permissions::Permissions;

/// Format of the distribution's own packages, if Atlas can manage them: APT
/// on Debian and Ubuntu, RPM on Fedora. Checked once.
pub fn native_format() -> Option<PackageFormat> {
    static FORMAT: OnceLock<Option<PackageFormat>> = OnceLock::new();
    *FORMAT.get_or_init(|| {
        // A Debian system may have the rpm tool installed, so APT goes first.
        if apt::AptBackend::new().is_present() {
            Some(PackageFormat::Apt)
        } else if rpm::RpmBackend::new().is_present() {
            Some(PackageFormat::Rpm)
        } else {
            None
        }
    })
}

/// Whether the tool behind `format` is installed. Blocking, but only checks
/// a few paths.
pub fn is_present(format: PackageFormat) -> bool {
    match format {
        PackageFormat::Flatpak => flatpak::FlatpakBackend::is_present(),
        PackageFormat::Snap => snap::SnapBackend::is_present(),
        PackageFormat::Apt | PackageFormat::Rpm => native_format() == Some(format),
    }
}

/// Formats this distribution can have, installed or not, in
/// [`PackageFormat::ALL`] order.
pub fn supported_formats() -> Vec<PackageFormat> {
    PackageFormat::ALL
        .into_iter()
        .filter(|f| !f.is_native() || native_format() == Some(*f))
        .collect()
}

/// Formats whose tool is installed, in [`PackageFormat::ALL`] order.
pub fn usable_formats() -> Vec<PackageFormat> {
    PackageFormat::ALL
        .into_iter()
        .filter(|f| is_present(*f))
        .collect()
}

/// Names of other packages that removing the distribution package `id` would
/// remove too (a simulation; needs no authorization).
pub async fn removal_impact(format: PackageFormat, id: &str) -> Result<Vec<String>> {
    match format {
        PackageFormat::Apt => apt::removal_impact(id).await,
        PackageFormat::Rpm => rpm::RpmBackend::new().removal_impact(id).await,
        PackageFormat::Flatpak | PackageFormat::Snap => Ok(Vec::new()),
    }
}

/// Icon of command line tools without metadata of their own. Bundled: icon
/// themes draw `utilities-terminal` differently, or only as a symbolic icon
/// (Adwaita).
pub const TERMINAL_ICON: &str = "io.github.grosseisberg.Atlas.terminal";

/// An update applied by this process needs a restart.
static RESTART: AtomicBool = AtomicBool::new(false);

/// Remembers that the computer has to restart. Atlas also calls this when it
/// reopened itself after an update and the process before it knew.
pub fn request_restart() {
    RESTART.store(true, Ordering::Relaxed);
}

/// Whether installed updates wait for a restart: Ubuntu's marker file, or an
/// update Atlas applied that only takes effect after one.
pub fn restart_required() -> bool {
    RESTART.load(Ordering::Relaxed) || Path::new("/run/reboot-required").exists()
}

/// Phase of a long-running operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressStage {
    Preparing,
    Downloading,
    Installing,
    Finishing,
}

/// A progress report sent while installing or updating.
#[derive(Debug, Clone, PartialEq)]
pub struct Progress {
    pub stage: ProgressStage,
    /// Completion in `0.0..=1.0`; `None` when unknown.
    pub fraction: Option<f32>,
    /// Transferred and total bytes of the current download, when known.
    pub bytes: Option<(u64, u64)>,
    pub message: Option<String>,
}

/// Channel used by backends to report progress. Sending never blocks;
/// a closed receiver is not an error for the backend.
pub type ProgressTx = mpsc::UnboundedSender<Progress>;

/// One scan keeps local packages available even when update discovery fails.
#[derive(Debug)]
pub struct Inventory {
    pub packages: Vec<Package>,
    pub system: Result<Vec<SystemUpdate>>,
}

/// Common interface implemented by every package format backend.
#[async_trait]
pub trait Backend: Send + Sync {
    /// Format handled by this backend.
    fn format(&self) -> PackageFormat;

    /// Whether the required tooling (e.g. `flatpak`, `snapd`) is present.
    async fn is_available(&self) -> bool;

    /// Full catalog of installable packages.
    async fn catalog(&self) -> Result<Vec<Package>>;

    /// Packages currently installed through this backend.
    async fn installed(&self) -> Result<Vec<Package>> {
        Ok(self.inventory().await?.packages)
    }

    /// Installed packages as recorded on this computer. Unlike
    /// [`Backend::installed`] it does not look for updates, which can take
    /// seconds, so every package is at most `Installed`.
    async fn installed_local(&self) -> Result<Vec<Package>> {
        self.installed().await
    }

    /// Installed packages and pending components from the same check.
    async fn inventory(&self) -> Result<Inventory>;

    /// Installs the package with the given id.
    async fn install(&self, id: &str, progress: ProgressTx) -> Result<()>;

    /// Removes the package with the given id.
    async fn remove(&self, id: &str) -> Result<()>;

    /// Updates the package with the given id, or a
    /// [`Backend::inventory`] entry by its `update_id`.
    async fn update(&self, id: &str, progress: ProgressTx) -> Result<()>;

    /// Downloads fresh package metadata (`apt update`, Flatpak appstream)
    /// so the next [`Backend::catalog`] and update check see new versions.
    /// Backends whose metadata is always live do nothing.
    async fn refresh_metadata(&self, _interactive: bool) -> Result<()> {
        Ok(())
    }

    /// Whether the update check has to wait for [`Backend::refresh_metadata`]
    /// to see new updates. `false` when the installed list asks the remote
    /// itself (Flatpak) and the metadata only freshens descriptions.
    fn refresh_finds_updates(&self) -> bool {
        true
    }

    /// The package with exactly this name, with its installed state, also one
    /// [`Backend::catalog`] leaves out such as a library. Formats whose
    /// catalog is complete find nothing here.
    async fn find(&self, _name: &str) -> Result<Option<Package>> {
        Ok(None)
    }

    /// Desktop entry that starts the installed package `id`; `None` when it
    /// ships none shown in app menus (command line tools) or is not installed.
    async fn launcher(&self, _id: &str) -> Option<PathBuf> {
        None
    }

    /// Sandbox state and permissions of package `id`; `installed` says
    /// whether to read the installed copy or the store's. The default is
    /// for formats without a sandbox (APT, RPM).
    async fn permissions(&self, _id: &str, _installed: bool) -> Result<Permissions> {
        Ok(Permissions::unsandboxed())
    }

    /// Installed components nothing uses any more (Flatpak runtimes left
    /// behind by removed apps). Pinned ones are not listed.
    async fn unused(&self) -> Result<Vec<UnusedComponent>> {
        Ok(Vec::new())
    }

    /// Removes what [`Backend::unused`] lists, as decided by the backend
    /// at the time of the call.
    async fn remove_unused(&self) -> Result<()> {
        Ok(())
    }

    /// Asks the backend to stop the operation running on `id`. `Ok(true)`:
    /// the request went out and the operation will end by itself (snapd
    /// undoes a change, PackageKit cancels a transaction), so keep waiting
    /// for it. `Ok(false)` (the default): dropping the operation stops it,
    /// e.g. its process is killed. An error means it cannot stop now.
    async fn cancel(&self, _id: &str) -> Result<bool> {
        Ok(false)
    }

    /// Names of other packages that removing `id` would remove as well.
    async fn removal_impact(&self, _id: &str) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// Operations that are still running outside Atlas' control, e.g. started
    /// by an earlier Atlas run, as package id and operation. Running the same
    /// operation again attaches to it.
    async fn pending(&self) -> Result<Vec<(String, Operation)>> {
        Ok(Vec::new())
    }
}
