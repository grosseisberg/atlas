//! RPM backend: packages of Fedora and its derivatives (ADR-053).
//!
//! - Catalog: the AppStream data the distribution installs
//!   (`/usr/share/swcatalog`) for graphical apps, plus PackageKit's package
//!   list for versions, repositories and command line tools. PackageKit
//!   downloads the repository metadata itself and can take minutes the first
//!   time; without its answer the store shows the AppStream apps only.
//! - Installed packages: the `rpm` tool; whether the user asked for a package
//!   comes from DNF's system state; updates: PackageKit GetUpdates.
//! - Operations: PackageKit over D-Bus (see [`super::packagekit`]).
//!
//! Image-based systems (Silverblue, Kinoite) are left out: their packages
//! are layered with `rpm-ostree` and need a restart.

pub mod filter;
mod query;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;

use crate::backends::flatpak::appstream;
use crate::backends::packagekit::{
    self, FILTER_ARCH, FILTER_INSTALLED, FILTER_NEWEST, FILTER_NOT_INSTALLED, PackageKit,
    PkPackage, Transactions,
};
use crate::backends::{
    Backend, Inventory, ProgressTx, TERMINAL_ICON, critical, local, package_file, system_updates,
};
use crate::error::{AtlasError, Result};
use crate::model::{Icon, InstallState, Package, PackageFormat};
use crate::self_update;

use query::Record;

/// `Vendor` of packages built by the distribution.
const OFFICIAL_VENDORS: [&str; 1] = ["Fedora Project"];
/// Publisher shown for them.
const OFFICIAL_PUBLISHER: &str = "Fedora";
/// Repositories of the distribution.
const OFFICIAL_REPOS: [&str; 4] = [
    "fedora",
    "updates",
    "updates-testing",
    "fedora-cisco-openh264",
];

/// Longest wait for PackageKit's package list before the catalog falls back
/// to AppStream data. A ready daemon answers in about two seconds.
const LIST_TIMEOUT: Duration = Duration::from_secs(15);

/// Where the backend finds its data.
#[derive(Debug, Clone)]
struct Paths {
    os_release: PathBuf,
    /// Exists on image-based systems.
    ostree: PathBuf,
    rpm: PathBuf,
    /// AppStream catalog directories (`xml/`, `icons/<origin>/`).
    swcatalog: Vec<PathBuf>,
    /// Why DNF installed each package.
    reasons: PathBuf,
    /// Names of packages DNF refuses to remove, one per line.
    protected: Vec<PathBuf>,
}

impl Paths {
    fn below(root: &Path) -> Self {
        let path = |p: &str| root.join(p);
        Self {
            os_release: path("etc/os-release"),
            ostree: path("run/ostree-booted"),
            rpm: path("usr/bin/rpm"),
            swcatalog: vec![path("usr/share/swcatalog"), path("var/cache/swcatalog")],
            reasons: path("usr/lib/sysimage/libdnf5/packages.toml"),
            protected: vec![
                path("etc/dnf/protected.d"),
                path("usr/share/dnf5/protected.d"),
            ],
        }
    }
}

/// Backend for RPM packages.
#[derive(Debug, Clone)]
pub struct RpmBackend {
    paths: Paths,
    /// Prefix of paths listed by rpm (`/` outside tests).
    root: PathBuf,
    /// PackageKit transactions of the running operation, for cancelling.
    transactions: Transactions,
}

impl Default for RpmBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl RpmBackend {
    /// A backend reading the standard system locations.
    pub fn new() -> Self {
        Self::with_root("/")
    }

    /// A backend reading the system below `root` (for tests).
    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            paths: Paths::below(&root),
            root,
            transactions: Transactions::default(),
        }
    }

    /// Whether this is Fedora or a derivative whose packages can be changed
    /// while it runs. Blocking, but only reads one small file.
    pub fn is_present(&self) -> bool {
        self.paths.rpm.exists()
            && !self.paths.ostree.exists()
            && std::fs::read_to_string(&self.paths.os_release)
                .is_ok_and(|text| is_fedora_like(&text))
    }

    /// Graphical and described console apps from the AppStream data, by
    /// package name. Blocking.
    fn appstream(&self) -> HashMap<String, Package> {
        let mut apps: HashMap<String, Package> = HashMap::new();
        for dir in &self.paths.swcatalog {
            let Ok(entries) = std::fs::read_dir(dir.join("xml")) else {
                continue;
            };
            let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            files.sort();
            for file in files {
                match appstream::load_system_file(&file, &dir.join("icons"), PackageFormat::Rpm) {
                    Ok(found) => {
                        for package in found {
                            let better = apps.get(&package.id).is_none_or(|old| {
                                !matches!(old.icon, Some(Icon::Local(_)))
                                    && matches!(package.icon, Some(Icon::Local(_)))
                            });
                            if better {
                                apps.insert(package.id.clone(), package);
                            }
                        }
                    }
                    Err(e) => eprintln!("atlas: {e}"),
                }
            }
        }
        apps
    }

    /// Names of packages DNF refuses to remove. Blocking.
    fn protected(&self) -> HashSet<String> {
        let mut names = HashSet::new();
        for dir in &self.paths.protected {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let text = std::fs::read_to_string(entry.path()).unwrap_or_default();
                names.extend(
                    text.lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty() && !l.starts_with('#'))
                        .map(str::to_owned),
                );
            }
        }
        names
    }

    /// The package `name` in PackageKit's answer for it, whatever kind of
    /// package it is. Blocking.
    fn describe(&self, name: &str, list: &[PkPackage], installed: &[Record]) -> Option<Package> {
        let list: Vec<PkPackage> = list.iter().filter(|p| p.name() == name).cloned().collect();
        let summary = &list.first()?.summary;
        let mut package = self.join(&list, installed, true).pop()?;
        package.hidden = package.bare && !filter::is_app(name, summary);
        let record = installed.iter().find(|r| r.name == name && r.is_native());
        if let Some(record) = record {
            package.state = InstallState::Installed {
                version: Some(record.version.clone()),
            };
        }
        Some(package)
    }

    /// Joins the AppStream apps with PackageKit's `list`. Blocking.
    fn build_catalog(&self, list: &[PkPackage], installed: &[Record]) -> Vec<Package> {
        self.join(list, installed, false)
    }

    /// `all` keeps packages that are no programs.
    fn join(&self, list: &[PkPackage], installed: &[Record], all: bool) -> Vec<Package> {
        let mut apps = self.appstream();
        let protected = self.protected();
        // PackageKit does not say which repository an installed package is from.
        let vendors: HashMap<&str, &Record> =
            installed.iter().map(|r| (r.name.as_str(), r)).collect();
        let mut packages: HashMap<String, Package> = HashMap::new();
        for item in list {
            let mut fields = item.id.splitn(4, ';');
            let (Some(name), Some(version), Some(_), Some(repo)) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            if packages.contains_key(name) {
                continue;
            }
            let component = apps.remove(name);
            if !all && component.is_none() && !filter::is_app(name, &item.summary) {
                continue;
            }
            let mut package = component.unwrap_or_else(|| bare(name, &item.summary));
            package.version = Some(version.to_owned());
            let record = vendors.get(name);
            let official = if repo.starts_with("installed") {
                record.is_some_and(|r| r.is_official())
            } else {
                OFFICIAL_REPOS.contains(&repo)
            };
            package.verified = official;
            if package.developer.is_none() {
                package.developer = if official {
                    Some(OFFICIAL_PUBLISHER.to_owned())
                } else if repo.starts_with("installed") {
                    record.and_then(|r| r.vendor.clone())
                } else {
                    Some(repo.to_owned())
                };
            }
            if package.homepage.is_none() {
                package.homepage = record.and_then(|r| r.url.clone());
            }
            package.system = protected.contains(name) || critical::is_critical(name);
            packages.insert(name.to_owned(), package);
        }
        if list.is_empty() {
            // PackageKit is not ready; the AppStream data is the
            // distribution's own.
            packages.extend(apps.into_iter().map(|(name, mut package)| {
                package.verified = true;
                package.system = protected.contains(&name) || critical::is_critical(&name);
                package
                    .developer
                    .get_or_insert_with(|| OFFICIAL_PUBLISHER.to_owned());
                (name, package)
            }));
        }
        let mut packages: Vec<Package> = packages.into_values().collect();
        packages.sort_by(|a, b| a.id.cmp(&b.id));
        packages
    }

    /// Installed apps and pending system updates. `files` lists the desktop
    /// entries and metainfo files by package. Blocking.
    fn scan(
        &self,
        records: &[Record],
        files: &HashMap<String, Vec<String>>,
        candidates: Result<Vec<PkPackage>>,
    ) -> Inventory {
        let reasons = std::fs::read_to_string(&self.paths.reasons)
            .map(|text| query::user_installed(&text))
            .unwrap_or_default();
        let protected = self.protected();
        let names: HashSet<&str> = records.iter().map(|r| r.name.as_str()).collect();
        let apps = self.appstream();
        let mut packages: HashMap<&str, Package> = HashMap::new();
        for record in records {
            // Several versions (kernels) and architectures share a name.
            if packages.contains_key(record.name.as_str()) || !record.is_native() {
                continue;
            }
            let local = files
                .get(&record.name)
                .and_then(|list| local::from_files(list, &self.root));
            let component = apps.get(&record.name);
            if local.is_none()
                && component.is_none()
                && !filter::is_app(&record.name, &record.summary)
            {
                continue;
            }
            let mut package = component
                .cloned()
                .unwrap_or_else(|| bare(&record.name, &record.summary));
            if let Some(local) = local.filter(|_| package.bare) {
                local.apply(&mut package);
            }
            package.version = Some(record.version.clone());
            package.state = InstallState::Installed {
                version: Some(record.version.clone()),
            };
            package.verified = record.is_official();
            package.system = protected.contains(&record.name)
                || critical::is_critical_with(&record.name, &names);
            package.manual = !protected.contains(&record.name)
                && !critical::is_core(&record.name)
                && reasons.contains(&record.name);
            if package.homepage.is_none() {
                package.homepage = record.url.clone();
            }
            if package.license.is_none() {
                package.license = record.license.clone();
            }
            packages.insert(&record.name, package);
        }
        let mut packages: Vec<Package> = packages.into_values().collect();
        packages.sort_by(|a, b| a.id.cmp(&b.id));
        let system = candidates.and_then(|list| {
            let versions = records
                .iter()
                .map(|r| ((r.name.as_str(), r.arch.as_str()), r.version.as_str()))
                .collect();
            let arches = [std::env::consts::ARCH, "noarch"];
            system_updates::partition(&mut packages, list, arches, &versions)
        });
        Inventory { packages, system }
    }

    async fn connect_tracked(&self) -> Result<PackageKit> {
        PackageKit::connect_tracked(PackageFormat::Rpm, &self.transactions).await
    }
}

/// A package without AppStream data, shown like a command line tool.
fn bare(name: &str, summary: &str) -> Package {
    let mut package = Package::new(PackageFormat::Rpm, name, name);
    package.summary = summary.to_owned();
    package.icon = Some(Icon::Themed(TERMINAL_ICON.to_owned()));
    package.bare = true;
    package
}

/// Whether an `os-release` file names Fedora or a system based on it.
fn is_fedora_like(os_release: &str) -> bool {
    os_release
        .lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(key, _)| matches!(*key, "ID" | "ID_LIKE"))
        .any(|(_, value)| {
            value
                .trim_matches(['"', '\''])
                .split_whitespace()
                .any(|id| id == "fedora")
        })
}

#[async_trait]
impl Backend for RpmBackend {
    fn format(&self) -> PackageFormat {
        PackageFormat::Rpm
    }

    async fn is_available(&self) -> bool {
        self.is_present()
    }

    async fn catalog(&self) -> Result<Vec<Package>> {
        let list = async {
            PackageKit::connect(PackageFormat::Rpm)
                .await?
                .packages(FILTER_NEWEST | FILTER_ARCH)
                .await
        };
        let (list, installed) =
            tokio::join!(tokio::time::timeout(LIST_TIMEOUT, list), query::installed());
        let list = match list {
            Ok(Ok(list)) => list,
            Ok(Err(e)) => {
                eprintln!("atlas: RPM package list: {e}");
                Vec::new()
            }
            Err(_) => {
                eprintln!("atlas: RPM package list: PackageKit is still loading its data");
                Vec::new()
            }
        };
        let installed = installed?;
        let this = self.clone();
        let packages = tokio::task::spawn_blocking(move || this.build_catalog(&list, &installed))
            .await
            .map_err(|e| AtlasError::Metadata(format!("RPM catalog task failed: {e}")))?;
        if packages.is_empty() {
            return Err(AtlasError::Metadata("no RPM package data".into()));
        }
        Ok(packages)
    }

    async fn find(&self, name: &str) -> Result<Option<Package>> {
        if validate_name(name).is_err() {
            return Ok(None);
        }
        let list = PackageKit::connect(PackageFormat::Rpm)
            .await?
            .resolve(name, FILTER_NEWEST | FILTER_ARCH)
            .await?;
        if list.is_empty() {
            return Ok(None);
        }
        let installed = query::installed().await?;
        let (this, name) = (self.clone(), name.to_owned());
        tokio::task::spawn_blocking(move || this.describe(&name, &list, &installed))
            .await
            .map_err(|e| AtlasError::Metadata(format!("RPM package task failed: {e}")))
    }

    async fn installed_local(&self) -> Result<Vec<Package>> {
        let (records, files) = tokio::join!(query::installed(), query::app_files());
        let (records, files) = (records?, files?);
        let this = self.clone();
        let scan = tokio::task::spawn_blocking(move || this.scan(&records, &files, Ok(Vec::new())))
            .await
            .map_err(|e| AtlasError::Metadata(format!("RPM database task failed: {e}")))?;
        Ok(scan.packages)
    }

    async fn inventory(&self) -> Result<Inventory> {
        let candidates = async {
            PackageKit::connect(PackageFormat::Rpm)
                .await?
                .updates()
                .await
        };
        let (candidates, records, files) =
            tokio::join!(candidates, query::installed(), query::app_files());
        let (records, files) = (records?, files?);
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut scan = this.scan(&records, &files, candidates);
            self_update::mark(PackageFormat::Rpm, &mut scan.packages);
            scan
        })
        .await
        .map_err(|e| AtlasError::Metadata(format!("RPM database task failed: {e}")))
    }

    /// Installs a package by name, or a local `.rpm` file by its path.
    async fn install(&self, id: &str, progress: ProgressTx) -> Result<()> {
        let pk = self.connect_tracked().await?;
        if package_file::is_path(id) {
            return pk.install_file(id, Some(&progress)).await;
        }
        let package = resolve(&pk, id, FILTER_NOT_INSTALLED | FILTER_ARCH | FILTER_NEWEST).await?;
        pk.install(&package, Some(&progress)).await
    }

    async fn remove(&self, id: &str) -> Result<()> {
        let pk = self.connect_tracked().await?;
        let package = resolve(&pk, id, FILTER_INSTALLED | FILTER_ARCH).await?;
        pk.remove(&package).await
    }

    async fn update(&self, id: &str, progress: ProgressTx) -> Result<()> {
        let pk = self.connect_tracked().await?;
        if let Some(batch) = id.strip_prefix(system_updates::PREFIX) {
            system_updates::apply(&pk, batch, &progress).await?;
            if batch.lines().any(filter::needs_restart) {
                super::request_restart();
            }
            return Ok(());
        }
        if packagekit::update_atlas(&pk, id, &progress).await? {
            return Ok(());
        }
        let package = resolve(&pk, id, FILTER_NOT_INSTALLED | FILTER_ARCH | FILTER_NEWEST).await?;
        pk.update(&package, Some(&progress)).await
    }

    /// Cancels the running operation's PackageKit transaction; PackageKit
    /// refuses while rpm changes packages.
    async fn cancel(&self, _id: &str) -> Result<bool> {
        packagekit::cancel(PackageFormat::Rpm, &self.transactions).await
    }

    async fn refresh_metadata(&self, interactive: bool) -> Result<()> {
        packagekit::refresh(PackageFormat::Rpm, interactive).await
    }

    async fn launcher(&self, id: &str) -> Option<PathBuf> {
        validate_name(id).ok()?;
        let files = query::files_of(id).await.ok()?;
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || local::launcher_in(&files, &root))
            .await
            .ok()
            .flatten()
    }

    async fn removal_impact(&self, id: &str) -> Result<Vec<String>> {
        let pk = PackageKit::connect(PackageFormat::Rpm).await?;
        let package = resolve(&pk, id, FILTER_INSTALLED | FILTER_ARCH).await?;
        pk.removal_impact(&package).await
    }
}

/// PackageKit id of `name` matching `filter`.
async fn resolve(pk: &PackageKit, name: &str, filter: u64) -> Result<String> {
    validate_name(name)?;
    pk.resolve(name, filter)
        .await?
        .into_iter()
        .find(|p| p.name() == name)
        .map(|p| p.id)
        .ok_or_else(|| not_found(name))
}

/// RPM package names: ASCII letters, digits and `+-._^~`, starting with a
/// letter, a digit or `_` (never an option for the `rpm` tool).
fn validate_name(name: &str) -> Result<()> {
    let first = name.bytes().next();
    let valid = first.is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-._^~".contains(&b));
    if valid { Ok(()) } else { Err(not_found(name)) }
}

fn not_found(name: &str) -> AtlasError {
    AtlasError::NotFound {
        format: PackageFormat::Rpm,
        id: name.to_owned(),
    }
}

#[cfg(test)]
mod tests;
