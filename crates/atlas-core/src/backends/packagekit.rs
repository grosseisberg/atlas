//! Install, remove and update distribution packages (APT and RPM) through
//! PackageKit's D-Bus API (ADR-021, ADR-053). PackageKit asks for
//! authorization through polkit and reports progress; Atlas never runs `apt`
//! or `dnf` as root itself.
//!
//! Enum values follow PackageKit's `pk-enum.h`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use futures_util::StreamExt;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};
use zbus::{Connection, MatchRule, MessageStream, Proxy, message::Type as MessageType};

use crate::backends::{Progress, ProgressStage, ProgressTx};
use crate::error::{AtlasError, Result};
use crate::model::PackageFormat;
use crate::self_update::{self, SelfUpdate};

const SERVICE: &str = "org.freedesktop.PackageKit";
const ROOT_PATH: &str = "/org/freedesktop/PackageKit";
const TRANSACTION: &str = "org.freedesktop.PackageKit.Transaction";

/// Filter bits (`1 << PkFilterEnum`).
pub const FILTER_INSTALLED: u64 = 1 << 2;
pub const FILTER_NOT_INSTALLED: u64 = 1 << 3;
pub const FILTER_NEWEST: u64 = 1 << 16;
pub const FILTER_ARCH: u64 = 1 << 18;

/// Transaction flag bits (`1 << PkTransactionFlagEnum`).
const FLAG_ONLY_TRUSTED: u64 = 1 << 1;
const FLAG_SIMULATE: u64 = 1 << 2;

/// `PkExitEnum` values.
const EXIT_SUCCESS: u32 = 1;
const EXIT_CANCELLED: u32 = 3;

/// `PkInfoEnum` values of packages a removal takes with it.
const INFO_REMOVING: u32 = 13;
const INFO_REMOVE: u32 = 28;

/// `PkErrorEnum::PackageNotFound`: also what the apt backend reports when a
/// package is not an update candidate (e.g. a "blocked" upgrade that needs
/// new packages installed).
const ERROR_PACKAGE_NOT_FOUND: u32 = 8;
/// `PkErrorEnum::NotAuthorized`.
const ERROR_NOT_AUTHORIZED: u32 = 48;

/// Set in the maintenance service, whose transactions give way to the user's.
static BACKGROUND: AtomicBool = AtomicBool::new(false);

/// Marks every later transaction of this process as background work.
pub(crate) fn run_in_background() {
    BACKGROUND.store(true, Ordering::Relaxed);
}

/// A package reported by a transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PkPackage {
    pub info: u32,
    /// `name;version;arch;data`.
    pub id: String,
    pub summary: String,
}

impl PkPackage {
    pub fn name(&self) -> &str {
        self.id.split(';').next().unwrap_or_default()
    }
}

/// Object paths of the PackageKit transactions an operation has open, so
/// another task can cancel them.
#[derive(Debug, Clone, Default)]
pub struct Transactions(Arc<Mutex<Vec<OwnedObjectPath>>>);

impl Transactions {
    fn add(&self, path: &OwnedObjectPath) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(path.clone());
    }

    fn remove(&self, path: &OwnedObjectPath) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|p| p != path);
    }

    fn list(&self) -> Vec<OwnedObjectPath> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Removes a transaction from [`Transactions`] when it ends, also when the
/// waiting future is dropped.
struct Tracked<'a> {
    transactions: &'a Transactions,
    path: OwnedObjectPath,
}

impl Drop for Tracked<'_> {
    fn drop(&mut self) {
        self.transactions.remove(&self.path);
    }
}

/// A connection to the PackageKit daemon on the system bus.
pub struct PackageKit {
    /// Format errors are reported for.
    format: PackageFormat,
    interactive: bool,
    connection: Connection,
    /// Where open transactions are recorded, if anywhere.
    tracked: Option<Transactions>,
}

impl PackageKit {
    pub async fn connect(format: PackageFormat) -> Result<Self> {
        let connection = Connection::system()
            .await
            .map_err(|e| dbus_error(format, e))?;
        Ok(Self {
            format,
            connection,
            tracked: None,
            interactive: true,
        })
    }

    /// Like [`PackageKit::connect`], recording open transactions in
    /// `transactions` for [`cancel`].
    pub async fn connect_tracked(
        format: PackageFormat,
        transactions: &Transactions,
    ) -> Result<Self> {
        let mut pk = Self::connect(format).await?;
        pk.tracked = Some(transactions.clone());
        Ok(pk)
    }

    /// Package ids for `name` matching `filter`.
    pub async fn resolve(&self, name: &str, filter: u64) -> Result<Vec<PkPackage>> {
        self.run("Resolve", &(filter, vec![name]), None).await
    }

    pub async fn install(&self, package_id: &str, progress: Option<&ProgressTx>) -> Result<()> {
        self.run(
            "InstallPackages",
            &(FLAG_ONLY_TRUSTED, vec![package_id]),
            progress,
        )
        .await
        .map(drop)
    }

    /// Every package matching `filter`, with its summary.
    pub async fn packages(&self, filter: u64) -> Result<Vec<PkPackage>> {
        self.run("GetPackages", &(filter,), None).await
    }

    /// Installs a local package file and the packages it depends on. Not
    /// limited to trusted packages: a file the user picked is not signed by
    /// a repository; polkit asks for the administrator password.
    pub async fn install_file(&self, path: &str, progress: Option<&ProgressTx>) -> Result<()> {
        self.run("InstallFiles", &(0u64, vec![path]), progress)
            .await
            .map(drop)
    }

    pub async fn updates(&self) -> Result<Vec<PkPackage>> {
        self.run("GetUpdates", &(0u64,), None).await
    }

    /// Simulate the whole set together. Some upgrades need additional
    /// dependencies, as for individual applications. Avoid implicit removals.
    pub(super) async fn plan_batch(&self, ids: &[&str]) -> Result<&'static str> {
        let args = (FLAG_ONLY_TRUSTED | FLAG_SIMULATE, ids);
        let outcome = self.transact("UpdatePackages", &args, None).await?;
        let (method, packages) = if outcome.is_not_update_candidate() {
            (
                "InstallPackages",
                self.run("InstallPackages", &args, None).await?,
            )
        } else {
            ("UpdatePackages", outcome.into_result(self.format)?)
        };
        if removes_others(&packages, ids) {
            return Err(self.error("The system update would remove packages"));
        }
        Ok(method)
    }

    pub(super) async fn update_many(&self, ids: &[&str], progress: &ProgressTx) -> Result<()> {
        let method = self.plan_batch(ids).await?;
        self.run(method, &(FLAG_ONLY_TRUSTED, ids), Some(progress))
            .await
            .map(drop)
    }

    pub async fn update(&self, package_id: &str, progress: Option<&ProgressTx>) -> Result<()> {
        self.run(
            "UpdatePackages",
            &(FLAG_ONLY_TRUSTED, vec![package_id]),
            progress,
        )
        .await
        .map(drop)
    }

    /// Downloads the package lists again (`apt update`). Not forced: the
    /// server's cache headers decide what is fetched.
    pub async fn refresh_cache(mut self, interactive: bool) -> Result<()> {
        self.interactive = interactive;
        self.run("RefreshCache", &(false,), None).await.map(drop)
    }

    /// Whether updating `package_id` has to go through `InstallPackages`.
    ///
    /// PackageKit's apt backend treats upgrades like `apt upgrade`: one that
    /// needs new packages (a new NVIDIA firmware package, a new kernel module)
    /// is "blocked" and `UpdatePackages` rejects it as not an update
    /// candidate. Installing the newer version pulls those packages in, like
    /// `apt full-upgrade`. Checked with a simulation, which needs no
    /// authorization.
    pub async fn update_needs_install(&self, package_id: &str) -> Result<bool> {
        let outcome = self
            .transact(
                "UpdatePackages",
                &(FLAG_ONLY_TRUSTED | FLAG_SIMULATE, vec![package_id]),
                None,
            )
            .await?;
        Ok(outcome.is_not_update_candidate())
    }

    /// Removes the package and everything that depends on it.
    pub async fn remove(&self, package_id: &str) -> Result<()> {
        let args = (FLAG_ONLY_TRUSTED, vec![package_id], true, false);
        self.run("RemovePackages", &args, None).await.map(drop)
    }

    /// Removes the installed packages `names`, or nothing if that would take
    /// any other package with it.
    pub(super) async fn remove_exactly(&self, names: &[String]) -> Result<()> {
        let installed = self
            .run("Resolve", &(FILTER_INSTALLED, names), None)
            .await?;
        let ids: Vec<&str> = installed.iter().map(|p| p.id.as_str()).collect();
        if ids.is_empty() {
            return Ok(());
        }
        let args = |flags: u64| (flags, ids.clone(), true, false);
        let planned = self
            .run("RemovePackages", &args(FLAG_SIMULATE), None)
            .await?;
        if removes_others(&planned, &ids) {
            return Err(self.error("Other packages still need the old ones"));
        }
        self.run("RemovePackages", &args(FLAG_ONLY_TRUSTED), None)
            .await
            .map(drop)
    }

    /// Names of the other packages removing `package_id` would remove.
    pub async fn removal_impact(&self, package_id: &str) -> Result<Vec<String>> {
        let args = (FLAG_SIMULATE, vec![package_id], true, false);
        let own = package_id.split(';').next().unwrap_or_default();
        let mut names: Vec<String> = self
            .run("RemovePackages", &args, None)
            .await?
            .into_iter()
            .filter(|p| matches!(p.info, INFO_REMOVING | INFO_REMOVE) && p.name() != own)
            .map(|p| p.name().to_owned())
            .collect();
        names.sort();
        names.dedup();
        Ok(names)
    }

    /// Creates a transaction, calls `method` on it and waits until it
    /// finishes, collecting the packages it reports.
    async fn run<B>(
        &self,
        method: &str,
        args: &B,
        progress: Option<&ProgressTx>,
    ) -> Result<Vec<PkPackage>>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        self.transact(method, args, progress)
            .await?
            .into_result(self.format)
    }

    /// Like [`Self::run`], but returns the raw outcome so callers can react
    /// to specific PackageKit error codes.
    async fn transact<B>(
        &self,
        method: &str,
        args: &B,
        progress: Option<&ProgressTx>,
    ) -> Result<Outcome>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let root = Proxy::new(&self.connection, SERVICE, ROOT_PATH, SERVICE)
            .await
            .map_err(|e| dbus_error(self.format, e))?;
        let path: OwnedObjectPath = root
            .call("CreateTransaction", &())
            .await
            .map_err(|e| dbus_error(self.format, e))?;
        let transaction = Proxy::new(&self.connection, SERVICE, path.clone(), TRANSACTION)
            .await
            .map_err(|e| dbus_error(self.format, e))?;
        let _tracked = self.tracked.as_ref().map(|transactions| {
            transactions.add(&path);
            Tracked {
                transactions,
                path: path.clone(),
            }
        });

        // Subscribe before starting so no signal is missed.
        let rule = MatchRule::builder()
            .msg_type(MessageType::Signal)
            .sender(SERVICE)
            .map_err(|e| dbus_error(self.format, e))?
            .path(path.clone())
            .map_err(|e| dbus_error(self.format, e))?
            .build();
        let mut stream = MessageStream::for_match_rule(rule, &self.connection, None)
            .await
            .map_err(|e| dbus_error(self.format, e))?;

        let locale = std::env::var("LANG").unwrap_or_else(|_| "C".into());
        let hints = vec![
            format!("interactive={}", self.interactive),
            format!("background={}", BACKGROUND.load(Ordering::Relaxed)),
            format!("locale={locale}"),
        ];
        transaction
            .call_method("SetHints", &(hints,))
            .await
            .map_err(|e| dbus_error(self.format, e))?;
        transaction
            .call_method(method, args)
            .await
            .map_err(|e| dbus_error(self.format, e))?;

        let mut packages = Vec::new();
        let mut error: Option<(u32, String)> = None;
        let mut reporter = Reporter::default();
        while let Some(message) = stream.next().await {
            let message = message.map_err(|e| dbus_error(self.format, e))?;
            let header = message.header();
            let member = header
                .member()
                .map(|m| m.as_str().to_owned())
                .unwrap_or_default();
            let interface = header.interface().map(|i| i.as_str().to_owned());
            let body = message.body();
            match (interface.as_deref(), member.as_str()) {
                (Some(TRANSACTION), "Package") => {
                    if let Ok((info, id, summary)) = body.deserialize::<(u32, String, String)>() {
                        packages.push(PkPackage { info, id, summary });
                    }
                }
                (Some(TRANSACTION), "Packages") => {
                    let batch = body
                        .deserialize::<Vec<(u32, String, String)>>()
                        .map_err(|e| dbus_error(self.format, e))?;
                    packages.extend(batch.into_iter().map(|(info, id, summary)| PkPackage {
                        info,
                        id,
                        summary,
                    }));
                }
                (Some(TRANSACTION), "ErrorCode") => {
                    if let Ok(code) = body.deserialize::<(u32, String)>() {
                        error = Some(code);
                    }
                }
                (Some(TRANSACTION), "Finished") => {
                    let (exit, _runtime) = body.deserialize::<(u32, u32)>().unwrap_or((0, 0));
                    return Ok(Outcome {
                        exit,
                        error,
                        packages,
                    });
                }
                (Some(TRANSACTION), "Destroy") => {
                    return Ok(Outcome {
                        exit: 0,
                        error,
                        packages,
                    });
                }
                (Some("org.freedesktop.DBus.Properties"), "PropertiesChanged") => {
                    if let (Some(tx), Ok((_, changed, _))) = (
                        progress,
                        body.deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>(),
                    ) {
                        reporter.update(&changed, tx);
                    }
                }
                _ => {}
            }
        }
        Err(self.error("PackageKit closed the transaction unexpectedly"))
    }

    fn error(&self, message: impl Into<String>) -> AtlasError {
        backend_error(self.format, message)
    }
}

/// Whether a simulated update removes a package it does not also bring in.
/// Old versions of packages that are installed side by side (Fedora's
/// kernels) go away when a new one arrives; that is part of the update.
fn removes_others(planned: &[PkPackage], ids: &[&str]) -> bool {
    planned
        .iter()
        .filter(|p| matches!(p.info, INFO_REMOVE | INFO_REMOVING))
        .any(|p| !ids.iter().any(|id| id.split(';').next() == Some(p.name())))
}

/// Refreshes the package lists and, at the same time, looks for a new version
/// of Atlas itself.
pub(super) async fn refresh(format: PackageFormat, interactive: bool) -> Result<()> {
    let lists = async {
        PackageKit::connect(format)
            .await?
            .refresh_cache(interactive)
            .await
    };
    tokio::join!(lists, self_update::refresh()).0
}

/// Updates the package `id` from Atlas' own releases (ADR-064). `false` when
/// it is not Atlas or no newer release is known.
pub(super) async fn update_atlas(pk: &PackageKit, id: &str, progress: &ProgressTx) -> Result<bool> {
    if self_update::package_name(pk.format) != Some(id) {
        return Ok(false);
    }
    let Some(updater) = SelfUpdate::new() else {
        return Ok(false);
    };
    let installed = pk.resolve(id, FILTER_INSTALLED).await?;
    let offer = installed
        .iter()
        .find(|p| p.name() == id)
        .and_then(|p| p.id.split(';').nth(1))
        .and_then(|version| updater.offer(pk.format, version));
    let Some(offer) = offer else {
        return Ok(false);
    };
    let download = updater.download(&offer, progress).await?;
    let path = download.path().to_string_lossy();
    pk.install_file(&path, Some(progress)).await?;
    Ok(true)
}

/// Cancels the open transactions in `transactions`; `false` when none is
/// open (between two transactions of an operation). PackageKit refuses
/// while a transaction cannot be cancelled (dpkg or rpm is changing packages).
pub async fn cancel(format: PackageFormat, transactions: &Transactions) -> Result<bool> {
    let paths = transactions.list();
    if paths.is_empty() {
        return Ok(false);
    }
    let connection = Connection::system()
        .await
        .map_err(|e| dbus_error(format, e))?;
    for path in paths {
        let transaction = Proxy::new(&connection, SERVICE, path, TRANSACTION)
            .await
            .map_err(|e| dbus_error(format, e))?;
        transaction
            .call_method("Cancel", &())
            .await
            .map_err(|e| backend_error(format, format!("cannot cancel now: {e}")))?;
    }
    Ok(true)
}

/// Turns the transaction's Status and Percentage properties into [`Progress`].
#[derive(Default)]
struct Reporter {
    status: u32,
    percentage: u32,
}

impl Reporter {
    fn update(&mut self, changed: &HashMap<String, OwnedValue>, tx: &ProgressTx) {
        let read = |key: &str| changed.get(key).and_then(|v| u32::try_from(v).ok());
        let mut dirty = false;
        if let Some(status) = read("Status") {
            dirty |= status != self.status;
            self.status = status;
        }
        if let Some(percentage) = read("Percentage") {
            dirty |= percentage != self.percentage;
            self.percentage = percentage;
        }
        if dirty {
            let _ = tx.send(progress(self.status, self.percentage));
        }
    }
}

/// Progress report for a PackageKit status and percentage (101 = unknown).
pub fn progress(status: u32, percentage: u32) -> Progress {
    let (stage, message) = match status {
        8 | 20..=25 => (ProgressStage::Downloading, None),
        6 | 9 | 10 | 12 | 16 | 26 | 35 | 36 => (ProgressStage::Installing, None),
        11 | 18 => (ProgressStage::Finishing, None),
        30 => (
            ProgressStage::Preparing,
            Some("Waiting for another package manager"),
        ),
        31 => (ProgressStage::Preparing, Some("Waiting for authentication")),
        _ => (ProgressStage::Preparing, None),
    };
    Progress {
        stage,
        fraction: (percentage <= 100).then(|| percentage as f32 / 100.0),
        bytes: None,
        message: message.map(str::to_owned),
    }
}

/// How a transaction ended.
#[derive(Debug)]
struct Outcome {
    /// `PkExitEnum` (0 if the transaction vanished without finishing).
    exit: u32,
    /// The last `ErrorCode` signal: `PkErrorEnum` and details.
    error: Option<(u32, String)>,
    packages: Vec<PkPackage>,
}

impl Outcome {
    fn is_not_update_candidate(&self) -> bool {
        self.exit != EXIT_SUCCESS && matches!(self.error, Some((ERROR_PACKAGE_NOT_FOUND, _)))
    }

    fn into_result(self, format: PackageFormat) -> Result<Vec<PkPackage>> {
        finish(format, self.exit, self.error, self.packages)
    }
}

fn finish(
    format: PackageFormat,
    exit: u32,
    error: Option<(u32, String)>,
    packages: Vec<PkPackage>,
) -> Result<Vec<PkPackage>> {
    match (exit, error) {
        (EXIT_SUCCESS, _) => Ok(packages),
        (_, Some((ERROR_NOT_AUTHORIZED, _))) => Err(backend_error(
            format,
            "authentication was cancelled or failed",
        )),
        (_, Some((_, details))) => Err(backend_error(format, details.trim())),
        (EXIT_CANCELLED, None) => Err(backend_error(format, "the operation was cancelled")),
        _ => Err(backend_error(format, "the operation failed")),
    }
}

fn backend_error(format: PackageFormat, message: impl Into<String>) -> AtlasError {
    AtlasError::Backend {
        format,
        message: message.into(),
    }
}

fn dbus_error(format: PackageFormat, err: impl std::fmt::Display) -> AtlasError {
    backend_error(format, format!("PackageKit: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_maps_to_stages() {
        let p = progress(8, 42);
        assert_eq!(p.stage, ProgressStage::Downloading);
        assert_eq!(p.fraction, Some(0.42));
        assert_eq!(progress(9, 101).fraction, None);
        assert_eq!(progress(9, 101).stage, ProgressStage::Installing);
        assert_eq!(progress(18, 100).stage, ProgressStage::Finishing);
        let auth = progress(31, 101);
        assert_eq!(auth.stage, ProgressStage::Preparing);
        assert!(auth.message.is_some());
    }

    #[test]
    fn finish_maps_errors() {
        assert!(finish(PackageFormat::Apt, EXIT_SUCCESS, None, Vec::new()).is_ok());
        let denied = finish(
            PackageFormat::Rpm,
            2,
            Some((ERROR_NOT_AUTHORIZED, "x".into())),
            Vec::new(),
        );
        assert!(denied.unwrap_err().to_string().contains("authentication"));
        let failed = finish(
            PackageFormat::Rpm,
            2,
            Some((13, "dependency problem\n".into())),
            Vec::new(),
        );
        assert!(
            failed
                .unwrap_err()
                .to_string()
                .ends_with("dependency problem")
        );
    }

    #[test]
    fn blocked_upgrades_are_detected() {
        let outcome = |exit, error: Option<(u32, &str)>| Outcome {
            exit,
            error: error.map(|(code, text)| (code, text.to_owned())),
            packages: Vec::new(),
        };
        let blocked = outcome(
            2,
            Some((
                ERROR_PACKAGE_NOT_FOUND,
                "is not available as an update candidate",
            )),
        );
        assert!(blocked.is_not_update_candidate());
        assert!(!outcome(EXIT_SUCCESS, None).is_not_update_candidate());
        assert!(!outcome(2, Some((13, "dependency problem"))).is_not_update_candidate());
        assert!(!outcome(2, None).is_not_update_candidate());
    }

    #[test]
    fn package_names() {
        let p = PkPackage {
            info: 2,
            id: "fastfetch;2.57;amd64;ubuntu".into(),
            summary: String::new(),
        };
        assert_eq!(p.name(), "fastfetch");
    }

    #[test]
    fn replaced_kernels_are_not_removals() {
        let package = |info, id: &str| PkPackage {
            info,
            id: id.into(),
            summary: String::new(),
        };
        let ids = ["kernel-core;7.3;x86_64;updates", "bash;6;x86_64;updates"];
        let old_kernel = package(INFO_REMOVING, "kernel-core;7.0;x86_64;installed");
        assert!(!removes_others(std::slice::from_ref(&old_kernel), &ids));
        let other = package(INFO_REMOVING, "gedit;1;x86_64;installed");
        assert!(removes_others(&[old_kernel, other], &ids));
    }
}
