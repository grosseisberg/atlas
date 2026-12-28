//! APT backend: Debian packages from the system's configured repositories
//! (ADR-021).
//!
//! - Catalog: the package lists apt already downloaded to `/var/lib/apt/lists`
//!   (`Packages`, `Translation-en`, `InRelease`) plus the DEP-11 AppStream data
//!   next to them for names and icons of graphical apps. No network access and
//!   no root needed. Libraries, development files, documentation and similar
//!   packages are left out (see [`filter`]).
//! - Installed packages: `/var/lib/dpkg/status`; updates: PackageKit GetUpdates.
//! - Operations: PackageKit over D-Bus (see [`super::packagekit`]).
//!
//! Packages from the official Debian and Ubuntu archives count as published
//! by a verified publisher.

pub mod control;
pub mod dep11;
pub mod filter;
pub mod local;

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use async_trait::async_trait;

use crate::backends::packagekit::{
    self, FILTER_ARCH, FILTER_INSTALLED, FILTER_NEWEST, FILTER_NOT_INSTALLED, PackageKit,
    Transactions,
};
use crate::backends::{Backend, ProgressTx, TERMINAL_ICON, critical, package_file, system_updates};
use crate::error::{AtlasError, Result};
use crate::model::{Icon, InstallState, Package, PackageFormat};
use crate::self_update;

use control::{Paragraph, compare_versions, long_description, paragraphs};
use dep11::Component;

/// Repository origins of the official archives.
const OFFICIAL_ORIGINS: [&str; 4] = ["Ubuntu", "Debian", "UbuntuESM", "UbuntuESMApps"];

/// Backend for Debian packages.
#[derive(Debug, Clone)]
pub struct AptBackend {
    lists_dir: PathBuf,
    dpkg_status: PathBuf,
    /// apt's record of packages installed automatically as dependencies.
    extended_states: PathBuf,
    icon_root: PathBuf,
    /// Prefix of paths listed by dpkg (`/` outside tests).
    root: PathBuf,
    arch: String,
    /// PackageKit transactions of the running operation, for cancelling.
    transactions: Transactions,
}

impl Default for AptBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl AptBackend {
    /// A backend reading the standard system locations.
    pub fn new() -> Self {
        Self::with_paths(
            "/var/lib/apt/lists",
            "/var/lib/dpkg/status",
            "/var/lib/apt/extended_states",
            "/var/lib/swcatalog/icons",
            debian_arch(),
        )
    }

    /// A backend reading the given locations (for tests).
    pub fn with_paths(
        lists_dir: impl Into<PathBuf>,
        dpkg_status: impl Into<PathBuf>,
        extended_states: impl Into<PathBuf>,
        icon_root: impl Into<PathBuf>,
        arch: impl Into<String>,
    ) -> Self {
        Self {
            lists_dir: lists_dir.into(),
            dpkg_status: dpkg_status.into(),
            extended_states: extended_states.into(),
            icon_root: icon_root.into(),
            root: PathBuf::from("/"),
            arch: arch.into(),
            transactions: Transactions::default(),
        }
    }

    /// Resolves the files installed packages list below `root` (for tests).
    pub fn with_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.root = root.into();
        self
    }

    /// Whether this is a Debian-based system (dpkg database and apt lists
    /// exist). Blocking, but only checks two paths.
    pub fn is_present(&self) -> bool {
        self.dpkg_status.is_file() && self.lists_dir.is_dir()
    }

    /// Reads the catalog. Blocking.
    pub fn load_catalog(&self) -> Result<Vec<Package>> {
        self.read_catalog(None)
    }

    /// Finds the package `name` in the lists, whatever kind of package it is,
    /// with its installed state. Blocking.
    fn find_package(&self, name: &str) -> Result<Option<Package>> {
        let Some(mut package) = self.read_catalog(Some(name))?.pop() else {
            return Ok(None);
        };
        let text = std::fs::read_to_string(&self.dpkg_status)
            .map_err(|e| AtlasError::io(&self.dpkg_status, e))?;
        let records = paragraphs(&text);
        let version = records
            .iter()
            .filter(is_installed)
            .find(|p| {
                p.get("Package") == Some(name)
                    && p.get("Architecture")
                        .is_some_and(|a| a == self.arch || a == "all")
            })
            .and_then(|p| p.get("Version"));
        if let Some(version) = version {
            package.state = InstallState::Installed {
                version: Some(version.to_owned()),
            };
        }
        Ok(Some(package))
    }

    /// The programs in the lists, or only the package `only`.
    fn read_catalog(&self, only: Option<&str>) -> Result<Vec<Package>> {
        let files = list_files(&self.lists_dir)?;
        let releases: HashMap<String, Release> = files
            .iter()
            .filter_map(|(name, path)| {
                let prefix = name
                    .strip_suffix("InRelease")
                    .or_else(|| name.strip_suffix("_Release"))?;
                let text = std::fs::read_to_string(path).ok()?;
                Some((
                    prefix.trim_end_matches('_').to_owned(),
                    Release::parse(&text),
                ))
            })
            .collect();

        let binary = [
            format!("binary-{}_Packages", self.arch),
            "binary-all_Packages".to_owned(),
        ];
        let mut candidates: HashMap<String, Candidate> = HashMap::new();
        for (name, path) in &files {
            if !binary
                .iter()
                .any(|b| strip_compression(name).ends_with(b.as_str()))
            {
                continue;
            }
            let release = release_for(name, &releases).unwrap_or_default();
            for_each_paragraph(path, |paragraph| {
                let candidate = match only {
                    Some(name) if paragraph.get("Package") != Some(name) => None,
                    Some(_) => Candidate::of_any_kind(paragraph, &release, &self.arch),
                    None => Candidate::from_paragraph(paragraph, &release, &self.arch),
                };
                let Some(candidate) = candidate else {
                    return;
                };
                match candidates.get(&candidate.name) {
                    Some(existing) if !candidate.better_than(existing) => {}
                    _ => {
                        candidates.insert(candidate.name.clone(), candidate);
                    }
                }
            });
        }

        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        let wanted: HashSet<&str> = candidates
            .values()
            .filter(|c| c.description.is_none())
            .filter_map(|c| c.description_md5.as_deref())
            .collect();
        let translations = load_translations(&files, &wanted);
        let components = load_components(&files, &self.arch, &self.icon_root);

        let mut packages: Vec<Package> = candidates
            .into_values()
            .map(|c| {
                let description = c.description.clone().or_else(|| {
                    c.description_md5
                        .as_deref()
                        .and_then(|md5| translations.get(md5).cloned())
                });
                let component = components.get(&c.name);
                c.into_package(description, component)
            })
            .collect();
        packages.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(packages)
    }

    /// Reads installed packages from the dpkg database. Blocking.
    pub fn load_installed(&self) -> Result<Vec<Package>> {
        Ok(self.scan(Ok(Vec::new()))?.packages)
    }

    /// Parse dpkg once. Keep the unfiltered records for multiarch versions.
    fn scan(&self, candidates: Result<Vec<packagekit::PkPackage>>) -> Result<super::Inventory> {
        let text = std::fs::read_to_string(&self.dpkg_status)
            .map_err(|e| AtlasError::io(&self.dpkg_status, e))?;
        // Without the file every package counts as manually installed.
        let auto = match std::fs::read_to_string(&self.extended_states) {
            Ok(states) => parse_auto_installed(&states),
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    eprintln!("atlas: {}: {e}", self.extended_states.display());
                }
                HashSet::new()
            }
        };
        let records = paragraphs(&text);
        let mut packages = installed_apps(&records, &self.arch, &auto);
        // Packages without repository AppStream data: use their own desktop
        // entries and metainfo (e.g. a `.deb` installed from a file).
        let info_dir = self.dpkg_status.with_file_name("info");
        for package in packages.iter_mut().filter(|p| p.bare) {
            if let Some(app) = local::lookup(&info_dir, &self.root, &package.id, &self.arch) {
                app.apply(package);
            }
        }
        let system = candidates.and_then(|list| {
            let versions = records
                .iter()
                .filter_map(|p| {
                    let key = (p.get("Package")?, p.get("Architecture")?);
                    Some((key, p.get("Version")?))
                })
                .collect();
            system_updates::partition(&mut packages, list, [&self.arch, "all"], &versions)
        });
        Ok(super::Inventory { packages, system })
    }
}

/// Removes kernels that APT no longer needs. It never lists the running one
/// or the newest ones. Ubuntu leaves this to `unattended-upgrades`, which Atlas
/// turns off (ADR-068); other unused packages stay, as they do there.
pub(crate) async fn remove_old_kernels() -> Result<()> {
    let output = tokio::process::Command::new("apt-get")
        .args(["--simulate", "autoremove"])
        .env("LC_ALL", "C")
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .map_err(|e| AtlasError::io("apt-get", e))?;
    if !output.status.success() {
        return Err(AtlasError::CommandFailed {
            command: "apt-get --simulate autoremove".into(),
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    let kernels = old_kernels(&String::from_utf8_lossy(&output.stdout));
    if kernels.is_empty() {
        return Ok(());
    }
    eprintln!("atlas: removing old kernels: {}", kernels.join(" "));
    PackageKit::connect(PackageFormat::Apt)
        .await?
        .remove_exactly(&kernels)
        .await
}

/// Kernel packages of one version (`linux-image-7.0.0-42-generic`) among the
/// removals `apt-get` simulated.
fn old_kernels(simulation: &str) -> Vec<String> {
    let versioned = |name: &str| {
        name.split('-')
            .any(|part| part.contains('.') && part.starts_with(|c: char| c.is_ascii_digit()))
    };
    simulation
        .lines()
        .filter_map(|line| line.strip_prefix("Remv ")?.split_whitespace().next())
        .filter(|name| name.starts_with("linux-") && versioned(name))
        .map(str::to_owned)
        .collect()
}

#[async_trait]
impl Backend for AptBackend {
    fn format(&self) -> PackageFormat {
        PackageFormat::Apt
    }

    async fn is_available(&self) -> bool {
        self.is_present()
    }

    async fn catalog(&self) -> Result<Vec<Package>> {
        if !self.lists_dir.is_dir() {
            return Err(AtlasError::BackendUnavailable(PackageFormat::Apt));
        }
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.load_catalog())
            .await
            .map_err(|e| AtlasError::Metadata(format!("APT catalog task failed: {e}")))?
    }

    async fn find(&self, name: &str) -> Result<Option<Package>> {
        if validate_name(name).is_err() {
            return Ok(None);
        }
        let (this, name) = (self.clone(), name.to_owned());
        tokio::task::spawn_blocking(move || this.find_package(&name))
            .await
            .map_err(|e| AtlasError::Metadata(format!("APT package task failed: {e}")))?
    }

    async fn installed_local(&self) -> Result<Vec<Package>> {
        let this = self.clone();
        let scan = tokio::task::spawn_blocking(move || this.scan(Ok(Vec::new())))
            .await
            .map_err(|e| AtlasError::Metadata(format!("dpkg status task failed: {e}")))??;
        Ok(scan.packages)
    }

    async fn inventory(&self) -> Result<super::Inventory> {
        let this = self.clone();
        let candidates = async {
            PackageKit::connect(PackageFormat::Apt)
                .await?
                .updates()
                .await
        }
        .await;
        tokio::task::spawn_blocking(move || {
            let mut scan = this.scan(candidates)?;
            self_update::mark(PackageFormat::Apt, &mut scan.packages);
            Ok(scan)
        })
        .await
        .map_err(|e| AtlasError::Metadata(format!("dpkg status task failed: {e}")))?
    }

    /// Installs a package by name, or a local `.deb` file by its path
    /// (ADR-042).
    async fn install(&self, id: &str, progress: ProgressTx) -> Result<()> {
        let pk = PackageKit::connect_tracked(PackageFormat::Apt, &self.transactions).await?;
        if package_file::is_path(id) {
            return pk.install_file(id, Some(&progress)).await;
        }
        let package = resolve(&pk, id, FILTER_NOT_INSTALLED | FILTER_ARCH | FILTER_NEWEST).await?;
        pk.install(&package, Some(&progress)).await
    }

    async fn remove(&self, id: &str) -> Result<()> {
        let pk = PackageKit::connect_tracked(PackageFormat::Apt, &self.transactions).await?;
        let package = resolve(&pk, id, FILTER_INSTALLED).await?;
        pk.remove(&package).await
    }

    async fn update(&self, id: &str, progress: ProgressTx) -> Result<()> {
        let pk = PackageKit::connect_tracked(PackageFormat::Apt, &self.transactions).await?;
        if let Some(batch) = id.strip_prefix(system_updates::PREFIX) {
            return system_updates::apply(&pk, batch, &progress).await;
        }
        if packagekit::update_atlas(&pk, id, &progress).await? {
            return Ok(());
        }
        let package = resolve(&pk, id, FILTER_NOT_INSTALLED | FILTER_ARCH | FILTER_NEWEST).await?;
        // Upgrades that need new packages are rejected by UpdatePackages;
        // installing the newer version handles them (`apt full-upgrade`).
        if pk.update_needs_install(&package).await? {
            pk.install(&package, Some(&progress)).await
        } else {
            pk.update(&package, Some(&progress)).await
        }
    }

    /// Cancels the running operation's PackageKit transaction; PackageKit
    /// refuses while dpkg changes packages (`AllowCancel` is false). Between
    /// two transactions dropping the operation stops it.
    async fn cancel(&self, _id: &str) -> Result<bool> {
        packagekit::cancel(PackageFormat::Apt, &self.transactions).await
    }

    /// `apt update` through PackageKit (`RefreshCache`), and a look for a new
    /// version of Atlas.
    async fn refresh_metadata(&self, interactive: bool) -> Result<()> {
        packagekit::refresh(PackageFormat::Apt, interactive).await
    }

    async fn launcher(&self, id: &str) -> Option<PathBuf> {
        let info_dir = self.dpkg_status.with_file_name("info");
        let (root, arch, id) = (self.root.clone(), self.arch.clone(), id.to_owned());
        tokio::task::spawn_blocking(move || local::launcher(&info_dir, &root, &id, &arch))
            .await
            .ok()
            .flatten()
    }

    async fn removal_impact(&self, id: &str) -> Result<Vec<String>> {
        removal_impact(id).await
    }
}

/// Names of other packages that removing the installed package `name` would
/// remove too (a PackageKit simulation; needs no authorization).
pub async fn removal_impact(name: &str) -> Result<Vec<String>> {
    let pk = PackageKit::connect(PackageFormat::Apt).await?;
    let package = resolve(&pk, name, FILTER_INSTALLED).await?;
    pk.removal_impact(&package).await
}

/// PackageKit id of `name` matching `filter`.
async fn resolve(pk: &PackageKit, name: &str, filter: u64) -> Result<String> {
    validate_name(name)?;
    pk.resolve(name, filter)
        .await?
        .into_iter()
        .find(|p| p.name() == name)
        .map(|p| p.id)
        .ok_or_else(|| AtlasError::NotFound {
            format: PackageFormat::Apt,
            id: name.to_owned(),
        })
}

/// Debian package names: lowercase letters, digits, `+`, `-`, `.`.
fn validate_name(name: &str) -> Result<()> {
    let valid = name.len() >= 2
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"+-.".contains(&b))
        && name.as_bytes()[0].is_ascii_alphanumeric();
    if valid {
        Ok(())
    } else {
        Err(AtlasError::NotFound {
            format: PackageFormat::Apt,
            id: name.to_owned(),
        })
    }
}

/// Debian architecture name of this machine.
pub fn debian_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "x86" => "i386",
        "aarch64" => "arm64",
        "arm" => "armhf",
        "powerpc64" => "ppc64el",
        "riscv64" => "riscv64",
        "s390x" => "s390x",
        "loongarch64" => "loong64",
        other => other,
    }
}

/// What a repository's `InRelease` file says about it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Release {
    pub origin: String,
    pub label: String,
    /// Packages are only installed on request (e.g. backports).
    pub not_automatic: bool,
}

impl Release {
    pub fn parse(text: &str) -> Self {
        let list = paragraphs(text);
        let Some(p) = list.first() else {
            return Self::default();
        };
        Self {
            origin: p.get("Origin").unwrap_or_default().to_owned(),
            label: p.get("Label").unwrap_or_default().to_owned(),
            not_automatic: p
                .get("NotAutomatic")
                .is_some_and(|v| v.eq_ignore_ascii_case("yes")),
        }
    }

    pub fn is_official(&self) -> bool {
        OFFICIAL_ORIGINS.contains(&self.origin.as_str())
    }

    /// Publisher shown for packages of this repository.
    fn publisher(&self) -> Option<String> {
        [&self.origin, &self.label]
            .into_iter()
            .find(|s| !s.is_empty())
            .map(|s| match s.as_str() {
                "UbuntuESM" | "UbuntuESMApps" => "Ubuntu".to_owned(),
                other => other.to_owned(),
            })
    }
}

/// The release file belonging to a list file: the longest release prefix
/// (`<host>_<path>_dists_<suite>`) the list file name starts with.
fn release_for(list_name: &str, releases: &HashMap<String, Release>) -> Option<Release> {
    releases
        .iter()
        .filter(|(prefix, _)| {
            list_name.len() > prefix.len()
                && list_name.starts_with(prefix.as_str())
                && list_name.as_bytes()[prefix.len()] == b'_'
        })
        .max_by_key(|(prefix, _)| prefix.len())
        .map(|(_, release)| release.clone())
}

/// One version of a package from a `Packages` file.
#[derive(Debug, Clone)]
struct Candidate {
    name: String,
    version: String,
    summary: String,
    description: Option<String>,
    description_md5: Option<String>,
    homepage: Option<String>,
    size: Option<u64>,
    system: bool,
    /// Not a program, see [`filter`].
    hidden: bool,
    release: Release,
}

impl Candidate {
    /// The package described by `p` if it is a program.
    fn from_paragraph(p: &Paragraph<'_>, release: &Release, arch: &str) -> Option<Self> {
        Self::of_any_kind(p, release, arch).filter(|c| !c.hidden)
    }

    fn of_any_kind(p: &Paragraph<'_>, release: &Release, arch: &str) -> Option<Self> {
        let name = p.get("Package")?;
        let package_arch = p.get("Architecture").unwrap_or("all");
        if package_arch != arch && package_arch != "all" {
            return None;
        }
        let description = p.get("Description").or_else(|| p.get("Description-en"));
        let summary = description
            .and_then(|d| d.lines().next())
            .unwrap_or_default()
            .trim()
            .to_owned();
        let hidden = !filter::is_app(name, p.get("Section").unwrap_or_default(), &summary);
        let long = description
            .filter(|d| d.contains('\n'))
            .map(long_description)
            .filter(|d| !d.is_empty());
        Some(Self {
            name: name.to_owned(),
            version: p.get("Version")?.to_owned(),
            summary,
            description: long,
            description_md5: p.get("Description-md5").map(str::to_owned),
            homepage: p.get("Homepage").map(str::to_owned),
            size: p.get("Size").and_then(|s| s.parse().ok()),
            system: is_system(p) || critical::is_critical(name),
            hidden,
            release: release.clone(),
        })
    }

    /// Whether apt would rather pick this version: automatic repositories
    /// first, then the higher version.
    fn better_than(&self, other: &Candidate) -> bool {
        match (self.release.not_automatic, other.release.not_automatic) {
            (false, true) => true,
            (true, false) => false,
            _ => compare_versions(&self.version, &other.version).is_gt(),
        }
    }

    fn into_package(self, description: Option<String>, component: Option<&Component>) -> Package {
        let mut package = Package::new(PackageFormat::Apt, &self.name, &self.name);
        package.summary = self.summary;
        package.description = description.unwrap_or_default();
        package.version = Some(self.version);
        package.homepage = self.homepage;
        package.download_size = self.size;
        package.verified = self.release.is_official();
        package.developer = self.release.publisher();
        package.system = self.system;
        package.icon = Some(Icon::Themed(TERMINAL_ICON.to_owned()));
        match component {
            Some(c) => apply_component(&mut package, c),
            None => {
                package.bare = true;
                package.hidden = self.hidden;
            }
        }
        package
    }
}

/// Fills in AppStream metadata of a graphical (or described console) app.
fn apply_component(package: &mut Package, c: &Component) {
    package.name = c.name.clone();
    if !c.summary.is_empty() {
        package.summary = c.summary.clone();
    }
    if !c.description.is_empty() {
        package.description = c.description.clone();
    }
    if c.developer.is_some() {
        package.developer = c.developer.clone();
    }
    if package.homepage.is_none() {
        package.homepage = c.homepage.clone();
    }
    package.license = c.license.clone();
    package.categories = c.categories.clone();
    package.keywords = c.keywords.clone();
    package.screenshots = c.screenshots.clone();
    package.icon = match (&c.icon, &c.stock_icon) {
        (Some(path), _) => Some(Icon::Local(path.clone())),
        (None, Some(name)) => Some(Icon::Themed(name.clone())),
        (None, None) => package.icon.take(),
    };
}

/// Essential, required and important packages make up the base system.
fn is_system(p: &Paragraph<'_>) -> bool {
    let yes = |key: &str| p.get(key).is_some_and(|v| v.eq_ignore_ascii_case("yes"));
    yes("Essential")
        || yes("Protected")
        || matches!(p.get("Priority"), Some("required" | "important"))
}

/// Names of packages apt installed automatically (`Auto-Installed: 1` in
/// `extended_states`).
pub fn parse_auto_installed(text: &str) -> HashSet<String> {
    paragraphs(text)
        .iter()
        .filter(|p| p.get("Auto-Installed") == Some("1"))
        .filter_map(|p| p.get("Package").map(str::to_owned))
        .collect()
}

/// Installed packages that pass the catalog filter; `auto` names the ones
/// installed as dependencies. The others count as installed on the user's
/// request unless they belong to the base system (`standard` priority or
/// above, essential, protected).
pub fn parse_status(text: &str, arch: &str, auto: &HashSet<String>) -> Vec<Package> {
    installed_apps(&paragraphs(text), arch, auto)
}

fn installed_apps(records: &[Paragraph<'_>], arch: &str, auto: &HashSet<String>) -> Vec<Package> {
    let names: HashSet<&str> = records
        .iter()
        .filter(is_installed)
        .filter_map(|p| p.get("Package"))
        .collect();
    let mut packages: Vec<Package> = records
        .iter()
        .filter(is_installed)
        .filter_map(|p| {
            let release = Release::default();
            let candidate = Candidate::from_paragraph(p, &release, arch)?;
            let version = candidate.version.clone();
            let description = candidate.description.clone();
            let mut package = candidate.into_package(description, None);
            package.developer = None;
            package.system |= critical::is_critical_with(&package.id, &names);
            package.state = InstallState::Installed {
                version: Some(version),
            };
            package.manual = !auto.contains(&package.id)
                && !is_system(p)
                && p.get("Priority") != Some("standard");
            Some(package)
        })
        .collect();
    packages.sort_by(|a, b| a.id.cmp(&b.id));
    packages
}

/// Whether a `dpkg/status` paragraph is of an installed package.
fn is_installed(p: &&Paragraph<'_>) -> bool {
    p.get("Status")
        .is_some_and(|s| s.split_whitespace().last() == Some("installed"))
}

/// Files in a directory as name and path; a missing directory is empty.
fn list_files(dir: &Path) -> Result<Vec<(String, PathBuf)>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(AtlasError::io(dir, e)),
    };
    let mut files: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file() || t.is_symlink()))
        .filter_map(|e| Some((e.file_name().into_string().ok()?, e.path())))
        .collect();
    files.sort();
    Ok(files)
}

fn strip_compression(name: &str) -> &str {
    name.strip_suffix(".gz").unwrap_or(name)
}

/// Reads a list file, decompressing `.gz` files, and calls `each` with every
/// part between lines that are a `separator`. One part at a time is in
/// memory: the index of Ubuntu's universe alone has 77 MB.
/// A file that cannot be read further ends there.
fn for_each_part(path: &Path, separator: fn(&[u8]) -> bool, mut each: impl FnMut(&str)) {
    let mut read = || -> std::io::Result<()> {
        let file = std::fs::File::open(path)?;
        let source: Box<dyn Read> = if path.extension().is_some_and(|e| e == "gz") {
            Box::new(flate2::read::MultiGzDecoder::new(BufReader::new(file)))
        } else {
            Box::new(file)
        };
        let mut lines = BufReader::with_capacity(128 * 1024, source);
        let mut part = Vec::new();
        loop {
            let start = part.len();
            let end = lines.read_until(b'\n', &mut part)? == 0;
            if end || separator(&part[start..]) {
                part.truncate(start);
                if !part.is_empty() {
                    each(&String::from_utf8_lossy(&part));
                    part.clear();
                }
            }
            if end {
                return Ok(());
            }
        }
    };
    if let Err(e) = read() {
        eprintln!("atlas: reading {}: {e}", path.display());
    }
}

/// Calls `each` with the paragraphs of a deb822 list file.
fn for_each_paragraph(path: &Path, mut each: impl FnMut(&Paragraph<'_>)) {
    let blank = |line: &[u8]| line.trim_ascii().is_empty();
    for_each_part(path, blank, |text| {
        paragraphs(text).iter().for_each(&mut each)
    });
}

/// Long descriptions from `Translation-en` files, by description md5.
fn load_translations(
    files: &[(String, PathBuf)],
    wanted: &HashSet<&str>,
) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for (name, path) in files {
        if !strip_compression(name).ends_with("_i18n_Translation-en") {
            continue;
        }
        for_each_paragraph(path, |p| {
            let (Some(md5), Some(description)) =
                (p.get("Description-md5"), p.get("Description-en"))
            else {
                return;
            };
            if wanted.contains(md5) && !map.contains_key(md5) {
                map.insert(md5.to_owned(), long_description(description));
            }
        });
    }
    map
}

/// DEP-11 app components by package name; with several, the one with an icon wins.
fn load_components(
    files: &[(String, PathBuf)],
    arch: &str,
    icon_root: &Path,
) -> HashMap<String, Component> {
    let suffix = format!("_dep11_Components-{arch}.yml");
    let mut map: HashMap<String, Component> = HashMap::new();
    for (name, path) in files {
        if !strip_compression(name).ends_with(&suffix) {
            continue;
        }
        let mut parser = dep11::Parser::new(icon_root);
        for_each_part(
            path,
            |line| line.starts_with(b"---"),
            |document| {
                let Some(component) = parser.document(document) else {
                    return;
                };
                let replace = map
                    .get(&component.package)
                    .is_none_or(|old| old.icon.is_none() && component.icon.is_some());
                if replace {
                    map.insert(component.package.clone(), component);
                }
            },
        );
    }
    map
}

#[cfg(test)]
mod tests;
