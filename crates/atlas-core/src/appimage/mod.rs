//! AppImage manager (see ADR-015).
//!
//! AppImages are not part of the store catalog. The user downloads them and
//! Atlas integrates them with the desktop: the file is moved into the install
//! directory (`~/AppImages` by default, like Gear Lever), its desktop entry and icon are read
//! from the embedded image (see [`bundle`]), and a menu entry is
//! written to `$XDG_DATA_HOME/applications`. Integrated apps are tracked in
//! `$XDG_DATA_HOME/atlas/appimage/installed.json`; updates use the update
//! information embedded in the AppImage.

pub mod bundle;
pub mod desktop;
pub mod elf;
pub mod state;
pub mod update;
pub mod zsync;

use std::collections::HashSet;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::StatusCode;
use sha1::{Digest, Sha1};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::Mutex;
use tokio::task::JoinSet;

use crate::backends::{Progress, ProgressStage, ProgressTx};
use crate::config::AppImageConfig;
use crate::error::{AtlasError, Result};

pub use bundle::{Bundle, IconData};
pub use desktop::LaunchOptions;
use state::{FileStamp, InstalledApp, State};
use update::UpdateInfo;

/// Timeout for metadata requests (GitHub API, `.zsync` files).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Timeout for one range request of a delta update.
const RANGE_TIMEOUT: Duration = Duration::from_secs(120);
/// Missing ranges closer than this are fetched in one request.
const RANGE_MAX_GAP: u64 = 64 << 10;
/// Largest range fetched in one request (bounds memory use).
const RANGE_MAX_LEN: u64 = 4 << 20;
/// More requests than this make a delta update slower than a full download.
const RANGE_MAX_COUNT: usize = 400;
/// Largest metadata answer read (GitHub API, `.zsync` files; the block table
/// of a 1 GB AppImage takes about 5 MB).
const MAX_METADATA: u64 = 64 << 20;
/// Range requests in flight at once.
const RANGE_PARALLEL: usize = 4;
/// Revision of the integration logic, stored per app. Apps written by an older
/// revision are rewritten by [`AppImageManager::repair`].
/// 1: `StartupWMClass` is filled in and DwarFS images are read.
/// 2: entries are named `<id>.desktop` instead of `atlas-appimage-<id>.desktop`.
/// 3: the file's size and time are recorded to notice apps that update themselves.
const INTEGRATION_REVISION: u32 = 3;
/// Default GitHub REST API base.
pub const GITHUB_API: &str = "https://api.github.com";

/// What an AppImage update transferred.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpdateStats {
    /// Bytes downloaded.
    pub downloaded: u64,
    /// Bytes taken over from the installed file (zsync delta update).
    pub reused: u64,
}

/// An integrated app with a newer file published.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableUpdate {
    pub id: String,
    /// Version of the newer file, when the release tag or file name tells it.
    pub version: Option<String>,
}

/// Local directories used by the manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    /// Where AppImage files are stored.
    pub install_dir: PathBuf,
    /// `$XDG_DATA_HOME` (desktop entries, icons and state live below it).
    pub data_home: PathBuf,
    /// `$XDG_DATA_DIRS`: system entries whose desktop id an AppImage must not take.
    pub data_dirs: Vec<PathBuf>,
}

impl Paths {
    /// Standard locations derived from `HOME`, `XDG_DATA_HOME` and the config.
    pub fn from_env(config: &AppImageConfig) -> Result<Self> {
        let env = |key: &str| std::env::var(key).ok().filter(|v| !v.is_empty());
        let home = env("HOME").map(PathBuf::from).ok_or_else(|| {
            AtlasError::Config("cannot determine AppImage directories: HOME is not set".into())
        })?;
        let data_home =
            env("XDG_DATA_HOME").map_or_else(|| home.join(".local/share"), PathBuf::from);
        let data_dirs = env("XDG_DATA_DIRS")
            .unwrap_or_else(|| "/usr/local/share:/usr/share".to_owned())
            .split(':')
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .collect();
        Ok(Self {
            install_dir: config.resolved_install_dir(&home),
            data_home,
            data_dirs,
        })
    }

    fn state_dir(&self) -> PathBuf {
        self.data_home.join("atlas/appimage")
    }

    fn state_file(&self) -> PathBuf {
        self.state_dir().join("installed.json")
    }

    fn icon_dir(&self) -> PathBuf {
        self.state_dir().join("icons")
    }

    fn applications_dir(&self) -> PathBuf {
        self.data_home.join("applications")
    }
}

/// An AppImage shown in the manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedApp {
    /// Id of an integrated app; `None` for files in the install directory that
    /// are not integrated yet.
    pub id: Option<String>,
    pub name: String,
    pub summary: String,
    pub version: Option<String>,
    pub file: PathBuf,
    pub icon: Option<PathBuf>,
    pub desktop_file: Option<PathBuf>,
    /// File size in bytes.
    pub size: u64,
    /// Whether Atlas knows where updates come from (the file's own update
    /// information or a source set by the user).
    pub updatable: bool,
    /// Update information embedded in the file, if any.
    pub builtin_update: Option<String>,
    /// Update source set by the user (stored form, see
    /// [`update::UpdateInfo::from_user_input`]).
    pub update_source: Option<String>,
    /// Not integrated by Atlas, but another tool (e.g. Gear Lever) has a menu
    /// entry for it (`desktop_file`). Integrating replaces that entry.
    pub external: bool,
    /// Processor architecture of the file, named like `std::env::consts::ARCH`.
    pub arch: Option<String>,
    /// What the user added to the start of an integrated app.
    pub launch: LaunchOptions,
}

/// Whether a file built for `arch` runs on this computer.
pub fn runs_here(arch: &str) -> bool {
    let here = std::env::consts::ARCH;
    arch == here || (arch == "x86" && here == "x86_64")
}

/// What an AppImage file would look like once integrated.
#[derive(Debug, Clone)]
pub struct Preview {
    pub file: PathBuf,
    pub id: String,
    pub name: String,
    pub summary: String,
    pub version: Option<String>,
    pub icon: Option<IconData>,
    pub size: u64,
    pub updatable: bool,
    /// An app with the same id is already integrated (it will be replaced).
    pub replaces: bool,
    /// The embedded image format is not supported: name from the file name, no icon.
    pub limited: bool,
    /// Processor architecture of the file, named like `std::env::consts::ARCH`.
    pub arch: Option<String>,
}

/// An app rewritten by [`AppImageManager::repair`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repaired {
    pub id: String,
    /// Old and new desktop file names when the entry was renamed, so desktop
    /// settings that refer to it (e.g. dock favorites) can follow.
    pub renamed: Option<(String, String)>,
}

/// Integrates and manages AppImages.
#[derive(Debug)]
pub struct AppImageManager {
    paths: Paths,
    client: reqwest::Client,
    github_api: String,
    /// Serializes read-modify-write cycles of the state file.
    state_lock: Mutex<()>,
}

impl AppImageManager {
    /// Creates a manager with the standard directories.
    pub fn new(config: &AppImageConfig) -> Result<Self> {
        Self::with(Paths::from_env(config)?, GITHUB_API.to_owned())
    }

    /// Creates a manager with explicit directories and GitHub API base.
    pub fn with(paths: Paths, github_api: String) -> Result<Self> {
        let client = crate::net::client_builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .map_err(|e| AtlasError::Network(format!("cannot create HTTP client: {e}")))?;
        Ok(Self::with_client(client, paths, github_api))
    }

    fn with_client(client: reqwest::Client, paths: Paths, github_api: String) -> Self {
        Self {
            paths,
            client,
            github_api,
            state_lock: Mutex::new(()),
        }
    }

    /// Directory AppImages are moved into.
    pub fn install_dir(&self) -> &Path {
        &self.paths.install_dir
    }

    /// Integrated apps whose file still exists, followed by AppImage files in
    /// the install directory that are not integrated.
    pub async fn list(&self) -> Result<Vec<ManagedApp>> {
        let state = self.load_state().await?;
        let mut known: HashSet<PathBuf> = HashSet::new();
        let mut out = Vec::new();
        for (id, app) in state.apps {
            let Ok(meta) = tokio::fs::metadata(&app.file).await else {
                continue;
            };
            known.insert(app.file.clone());
            let updatable = app.effective_update().is_some_and(|u| u.is_secure());
            let arch = file_arch(&app.file).await;
            out.push(ManagedApp {
                id: Some(id),
                name: app.name,
                summary: app.summary,
                updatable,
                version: app.version,
                builtin_update: app.update_info,
                update_source: app.update_source,
                file: app.file,
                icon: app.icon_file,
                desktop_file: Some(app.desktop_file),
                size: meta.len(),
                external: false,
                arch,
                launch: app.launch,
            });
        }
        out.sort_by_key(|a| a.name.to_lowercase());

        let external = self.external_entries().await;
        let mut loose = Vec::new();
        let mut dir = match tokio::fs::read_dir(&self.paths.install_dir).await {
            Ok(dir) => dir,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(out),
            Err(err) => return Err(AtlasError::io(&self.paths.install_dir, err)),
        };
        while let Some(entry) = dir
            .next_entry()
            .await
            .map_err(|e| AtlasError::io(&self.paths.install_dir, e))?
        {
            let path = entry.path();
            let is_appimage = path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("appimage"));
            let hidden = entry.file_name().to_string_lossy().starts_with('.');
            if !is_appimage || hidden || known.contains(&path) {
                continue;
            }
            let Ok(meta) = entry.metadata().await else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let stem = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let entry = external.iter().find(|(_, e)| runs(e, &path));
            let get = |key: &str| {
                entry
                    .and_then(|(_, e)| e.get_string(key))
                    .filter(|v| !v.trim().is_empty())
            };
            let icon = get("Icon")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute() && p.is_file());
            let arch = file_arch(&path).await;
            loose.push(ManagedApp {
                id: None,
                name: get("Name").unwrap_or(stem),
                summary: get("Comment").unwrap_or_default(),
                version: get("X-AppImage-Version"),
                icon,
                desktop_file: entry.map(|(p, _)| p.clone()),
                external: entry.is_some(),
                file: path,
                size: meta.len(),
                updatable: false,
                builtin_update: None,
                update_source: None,
                arch,
                launch: LaunchOptions::default(),
            });
        }
        loose.sort_by_key(|a| a.name.to_lowercase());
        out.extend(loose);
        Ok(out)
    }

    /// Reads an AppImage file without changing anything or running anything
    /// from it.
    pub async fn inspect(&self, file: &Path) -> Result<Preview> {
        let path = file.to_path_buf();
        let bundle = blocking(move || bundle::inspect(&path)).await?;
        let size = tokio::fs::metadata(file)
            .await
            .map_err(|e| AtlasError::io(file, e))?
            .len();
        let replaces = self.load_state().await?.apps.contains_key(bundle.id());
        Ok(Preview {
            file: file.to_path_buf(),
            id: bundle.id().to_owned(),
            name: display_name(&bundle),
            summary: bundle.desktop.get_string("Comment").unwrap_or_default(),
            version: version_of(&bundle),
            updatable: bundle
                .update_info
                .as_deref()
                .and_then(UpdateInfo::parse)
                .is_some_and(|u| u.is_secure()),
            limited: bundle.limited,
            arch: file_arch(file).await,
            icon: bundle.icon,
            size,
            replaces,
        })
    }

    /// Moves `file` into the install directory and adds it to the menu.
    /// An already integrated app with the same id is replaced.
    pub async fn integrate(&self, file: &Path) -> Result<String> {
        self.integrate_as(file, None, None, None)
            .await
            .map(|(id, _)| id)
    }

    /// Like [`Self::integrate`], reporting how much of the file is copied
    /// when it has to be copied to another file system (ADR-052).
    pub async fn integrate_reporting(&self, file: &Path, progress: &ProgressTx) -> Result<String> {
        self.integrate_as(file, None, None, Some(progress))
            .await
            .map(|(id, _)| id)
    }

    /// Integrates `file`; returns the id and the desktop file written.
    /// `release` is the release file it came from (`gh-releases-appimage`
    /// updates); re-integrating the installed file keeps the recorded one.
    /// `progress`, if given, hears about a copy across file systems.
    async fn integrate_as(
        &self,
        file: &Path,
        forced_id: Option<&str>,
        release: Option<String>,
        progress: Option<&ProgressTx>,
    ) -> Result<(String, PathBuf)> {
        let source = file.to_path_buf();
        let mut bundle = blocking(move || bundle::inspect_trusted(&source)).await?;
        let id = forced_id.unwrap_or(bundle.id()).to_owned();
        let dir = &self.paths.install_dir;
        create_dir(dir).await?;
        let target = self.target_for(&id, file).await?;
        if file != target {
            move_file(file, &target, progress).await?;
        }
        tokio::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))
            .await
            .map_err(|e| AtlasError::io(&target, e))?;
        // Images the runtime has to extract can only be read once executable.
        if bundle.limited {
            let executable = target.clone();
            if let Ok(full) = blocking(move || bundle::inspect_trusted(&executable)).await
                && !full.limited
            {
                bundle = full;
            }
        }

        let _guard = self.state_lock.lock().await;
        let state_path = self.paths.state_file();
        let mut state = State::load(&state_path).await?;

        let icon_file = match &bundle.icon {
            Some(icon) => {
                let icons = self.paths.icon_dir();
                create_dir(&icons).await?;
                // Named like the file, which no other app has.
                let stem = target.file_stem().unwrap_or_default().to_string_lossy();
                let path = icons.join(format!("{stem}.{}", icon.extension));
                tokio::fs::write(&path, &icon.bytes)
                    .await
                    .map_err(|e| AtlasError::io(&path, e))?;
                Some(path)
            }
            None => None,
        };
        // An icon of another type from a previous version would be left behind.
        if let Some(old) = state.apps.get(&id).and_then(|a| a.icon_file.clone())
            && Some(&old) != icon_file.as_ref()
        {
            remove_if_exists(&old).await?;
        }

        create_dir(&self.paths.applications_dir()).await?;
        let desktop_file = self.desktop_file_for(&id, &[file, &target]).await;
        let launch = state
            .apps
            .get(&id)
            .map(|a| a.launch.clone())
            .unwrap_or_default();
        let entry =
            bundle
                .desktop
                .integrate(&id, &target, icon_file.as_deref(), bundle.id(), &launch);
        tokio::fs::write(&desktop_file, entry)
            .await
            .map_err(|e| AtlasError::io(&desktop_file, e))?;
        // An entry under an older name (e.g. `atlas-appimage-<id>.desktop`) would
        // show the app twice.
        if let Some(old) = state.apps.get(&id).map(|a| a.desktop_file.clone())
            && old != desktop_file
        {
            remove_if_exists(&old).await?;
        }

        let hashed = target.clone();
        let sha1 = blocking(move || sha1_file(&hashed)).await?;
        let stamp = tokio::fs::metadata(&target)
            .await
            .ok()
            .map(|m| FileStamp::of(&m));
        let previous = state.apps.get(&id);
        let update_source = previous.and_then(|a| a.update_source.clone());
        let installed_release = release.or_else(|| {
            previous
                .filter(|_| file == target)
                .and_then(|a| a.installed_release.clone())
        });
        state.apps.insert(
            id.clone(),
            InstalledApp {
                name: display_name(&bundle),
                summary: bundle.desktop.get_string("Comment").unwrap_or_default(),
                version: version_of(&bundle),
                update_info: bundle.update_info.clone(),
                sha1,
                file: target,
                desktop_file: desktop_file.clone(),
                icon_file,
                integration: INTEGRATION_REVISION,
                update_source,
                installed_release,
                launch,
                stamp,
            },
        );
        state.save(&state_path).await?;
        drop(_guard);

        // Entries of other tools would point at the old location now.
        for (path, entry) in self.external_entries().await {
            if runs(&entry, file) {
                remove_if_exists(&path).await?;
            }
        }
        Ok((id, desktop_file))
    }

    /// Where the AppImage `file` of the app `id` goes: the place of the
    /// version it replaces, else `<id>.AppImage`, numbered when that belongs
    /// to another app or is a file Atlas did not put there.
    async fn target_for(&self, id: &str, file: &Path) -> Result<PathBuf> {
        let state = self.load_state().await?;
        let dir = &self.paths.install_dir;
        if let Some(app) = state.apps.get(id)
            && app.file.parent() == Some(dir)
        {
            return Ok(app.file.clone());
        }
        let safe = desktop::safe_name(id);
        let mut number = 1;
        loop {
            let name = match number {
                1 => format!("{safe}.AppImage"),
                n => format!("{safe}-{n}.AppImage"),
            };
            let target = dir.join(name);
            let other = state.apps.values().any(|a| a.file == target);
            let exists = tokio::fs::symlink_metadata(&target).await.is_ok();
            if target == file || !(other || exists) {
                return Ok(target);
            }
            number += 1;
        }
    }

    /// Where the menu entry of `id` goes: `<id>.desktop`, the app's own desktop
    /// id, unless another entry already uses it (a user entry that is not this
    /// app's, or a system one); then `<id>.appimage.desktop`, so the AppImage
    /// never overwrites or hides it. Entries that run one of `files` belong to
    /// this app and are replaced.
    async fn desktop_file_for(&self, id: &str, files: &[&Path]) -> PathBuf {
        let applications = self.paths.applications_dir();
        let name = desktop::file_name(id);
        let preferred = applications.join(&name);
        let fallback = applications.join(desktop::fallback_file_name(id));
        match tokio::fs::read_to_string(&preferred).await {
            Ok(text) => {
                let entry = desktop::DesktopFile::parse(&text);
                let ours = entry.get_string(desktop::ID_KEY).as_deref() == Some(id);
                if !ours && !files.iter().any(|f| runs(&entry, f)) {
                    return fallback;
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(_) => return fallback,
        }
        let system = self
            .paths
            .data_dirs
            .iter()
            .any(|dir| dir.join("applications").join(&name).exists());
        if system { fallback } else { preferred }
    }

    /// Rewrites the menu entries of apps integrated by an older revision of
    /// this code, and reads apps again whose file changed since (apps that
    /// update themselves), keeping their ids. Returns the apps that were
    /// rewritten; apps that fail are reported on stderr and skipped.
    pub async fn repair(&self) -> Result<Vec<Repaired>> {
        let mut stale = Vec::new();
        for (id, app) in self.load_state().await?.apps {
            let Ok(meta) = tokio::fs::metadata(&app.file).await else {
                continue;
            };
            let changed = app.stamp.is_some_and(|s| s != FileStamp::of(&meta));
            if meta.is_file() && (app.integration < INTEGRATION_REVISION || changed) {
                stale.push((id, app.file, app.desktop_file));
            }
        }
        let mut repaired = Vec::new();
        for (id, file, old) in stale {
            match self.integrate_as(&file, Some(&id), None, None).await {
                Ok((id, new)) => {
                    let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned());
                    let renamed = match (name(&old), name(&new)) {
                        (Some(old), Some(new)) if old != new => Some((old, new)),
                        _ => None,
                    };
                    repaired.push(Repaired { id, renamed });
                }
                Err(err) => eprintln!("atlas: cannot refresh AppImage {id}: {err}"),
            }
        }
        Ok(repaired)
    }

    /// Desktop entries in the applications directory not written by Atlas.
    async fn external_entries(&self) -> Vec<(PathBuf, desktop::DesktopFile)> {
        let dir = self.paths.applications_dir();
        let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
            return Vec::new();
        };
        let mut out = Vec::new();
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".desktop") || name.starts_with(desktop::LEGACY_PREFIX) {
                continue;
            }
            let Ok(text) = tokio::fs::read_to_string(&path).await else {
                continue;
            };
            let parsed = desktop::DesktopFile::parse(&text);
            if parsed.get(desktop::ID_KEY).is_none() {
                out.push((path, parsed));
            }
        }
        out
    }

    /// Removes the menu entry and icon of an integrated app. The AppImage file
    /// is deleted too unless `keep_file` is set.
    pub async fn remove(&self, id: &str, keep_file: bool) -> Result<()> {
        let _guard = self.state_lock.lock().await;
        let path = self.paths.state_file();
        let mut state = State::load(&path).await?;
        let app = state.apps.remove(id).ok_or_else(|| not_found(id))?;
        let file = (!keep_file).then_some(&app.file);
        for path in [file, Some(&app.desktop_file), app.icon_file.as_ref()]
            .into_iter()
            .flatten()
        {
            remove_if_exists(path).await?;
        }
        state.save(&path).await
    }

    /// Deletes an AppImage file that is not integrated.
    pub async fn delete_file(&self, file: &Path) -> Result<()> {
        let state = self.load_state().await?;
        if state.apps.values().any(|a| a.file == file) {
            return Err(AtlasError::AppImage(
                "the file belongs to an integrated app; remove the app instead".into(),
            ));
        }
        remove_if_exists(file).await
    }

    /// Sets where updates of the integrated app `id` come from: a GitHub
    /// repository, a `.zsync` address or update information. An empty input
    /// goes back to the file's own update information.
    pub async fn set_update_source(&self, id: &str, input: &str) -> Result<()> {
        let source = if input.trim().is_empty() {
            None
        } else {
            Some(UpdateInfo::from_user_input(input).ok_or_else(|| {
                AtlasError::AppImage(format!(
                    "{} is not a GitHub repository, https .zsync address or update information",
                    input.trim()
                ))
            })?)
        };
        let _guard = self.state_lock.lock().await;
        let path = self.paths.state_file();
        let mut state = State::load(&path).await?;
        let app = state.apps.get_mut(id).ok_or_else(|| not_found(id))?;
        if app.update_source != source {
            app.update_source = source;
            app.installed_release = None;
            state.save(&path).await?;
        }
        Ok(())
    }

    /// Sets the arguments and environment variables added when the integrated
    /// app `id` starts, and rewrites its menu entry.
    pub async fn set_launch_options(&self, id: &str, launch: LaunchOptions) -> Result<()> {
        if !launch.is_valid() {
            return Err(AtlasError::AppImage(
                "launch options have an unclosed quote or an invalid variable name".into(),
            ));
        }
        let file = {
            let _guard = self.state_lock.lock().await;
            let path = self.paths.state_file();
            let mut state = State::load(&path).await?;
            let app = state.apps.get_mut(id).ok_or_else(|| not_found(id))?;
            if app.launch == launch {
                return Ok(());
            }
            app.launch = launch;
            let file = app.file.clone();
            state.save(&path).await?;
            file
        };
        self.integrate_as(&file, Some(id), None, None)
            .await
            .map(|_| ())
    }

    /// Integrated apps with an update available, sorted by id. Apps whose
    /// check fails are left out.
    pub async fn check_updates(&self) -> Result<Vec<AvailableUpdate>> {
        let state = self.load_state().await?;
        let mut checks = JoinSet::new();
        for (id, app) in state.apps {
            let Some(info) = app.effective_update() else {
                continue;
            };
            let remote = self.remote();
            checks.spawn(async move {
                let found = remote.newest(&info).await;
                found.map(|(newest, version)| {
                    newest
                        .differs_from(&app, version.as_deref())
                        .then_some(AvailableUpdate { id, version })
                })
            });
        }
        let mut updates = Vec::new();
        while let Some(joined) = checks.join_next().await {
            if let Ok(Ok(Some(update))) = joined {
                updates.push(update);
            }
        }
        updates.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(updates)
    }

    /// Downloads the newest version of an integrated app if it differs from
    /// the installed file. Returns what was transferred, or `None` when the
    /// installed file is already the newest.
    pub async fn update(&self, id: &str, progress: ProgressTx) -> Result<Option<UpdateStats>> {
        send(&progress, ProgressStage::Preparing, None);
        let app = self
            .load_state()
            .await?
            .apps
            .remove(id)
            .ok_or_else(|| not_found(id))?;
        let info = app
            .effective_update()
            .ok_or_else(|| AtlasError::AppImage(format!("{id} has no update information")))?;
        let (newest, version) = self.remote().newest(&info).await?;
        if !newest.differs_from(&app, version.as_deref()) {
            send(&progress, ProgressStage::Finishing, Some(1.0));
            return Ok(None);
        }

        let dir = &self.paths.install_dir;
        create_dir(dir).await?;
        let part = self.partial_file(id);
        let result = async {
            let (stats, release) = match &newest {
                Newest::Zsync(header) => {
                    let delta = self
                        .remote()
                        .delta(header, &app.file, &part, &progress)
                        .await;
                    let stats = match delta {
                        Some(stats) => stats,
                        None => self.remote().full(header, &part, &progress).await?,
                    };
                    (stats, None)
                }
                Newest::Asset { url } => {
                    let stats = self.remote().unchecked(url, &part, &progress).await?;
                    (stats, Some(url.clone()))
                }
            };
            send(&progress, ProgressStage::Installing, None);
            self.integrate_as(&part, Some(id), release, None).await?;
            Ok(stats)
        }
        .await;
        if result.is_err() {
            let _ = tokio::fs::remove_file(&part).await;
        }
        let stats = result?;
        send(&progress, ProgressStage::Finishing, Some(1.0));
        Ok(Some(stats))
    }

    /// Where an update of `id` is downloaded to.
    fn partial_file(&self, id: &str) -> PathBuf {
        self.paths
            .install_dir
            .join(format!(".{}.AppImage.part", desktop::safe_name(id)))
    }

    /// Deletes what a cancelled [`AppImageManager::update`] left behind.
    pub async fn discard_download(&self, id: &str) {
        let _ = tokio::fs::remove_file(self.partial_file(id)).await;
    }

    fn remote(&self) -> Remote {
        Remote {
            client: self.client.clone(),
            github_api: self.github_api.clone(),
        }
    }

    async fn load_state(&self) -> Result<State> {
        let _guard = self.state_lock.lock().await;
        State::load(&self.paths.state_file()).await
    }
}

/// Where the newest version of an AppImage comes from.
#[derive(Debug, Clone)]
enum Newest {
    /// A file described by a `.zsync` file.
    Zsync(update::ZsyncHeader),
    /// A GitHub release file without `.zsync` file.
    Asset { url: String },
}

impl Newest {
    /// Whether this is another version than the installed `app`.
    fn differs_from(&self, app: &InstalledApp, version: Option<&str>) -> bool {
        match self {
            Self::Zsync(header) => header.sha1 != app.sha1,
            Self::Asset { url } => match (&app.installed_release, app.version.as_deref()) {
                (Some(release), _) => release != url,
                (None, Some(installed)) => version.is_none_or(|v| v != installed),
                (None, None) => true,
            },
        }
    }
}

/// HTTP access for update checks and downloads. Cheap to clone.
#[derive(Debug, Clone)]
struct Remote {
    client: reqwest::Client,
    github_api: String,
}

impl Remote {
    async fn get(&self, url: &str) -> Result<Vec<u8>> {
        let response = self
            .client
            .get(url)
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|e| network(url, e))?;
        if !response.status().is_success() {
            return Err(status_error(url, &response));
        }
        crate::net::read_body(response, MAX_METADATA).await
    }

    /// The newest version and, if it can be told, its version number: from
    /// the GitHub release tag, else from the file name.
    async fn newest(&self, info: &UpdateInfo) -> Result<(Newest, Option<String>)> {
        let (zsync_url, tag) = match info {
            UpdateInfo::Zsync { url } => (url.clone(), None),
            UpdateInfo::GitHub { pattern, .. } => {
                let release = self.release(info).await?;
                let url = update::find_asset(&release, pattern)
                    .ok_or_else(|| {
                        AtlasError::AppImage(format!("no release file matches {pattern}"))
                    })?
                    .to_owned();
                (url, release.tag_name)
            }
            UpdateInfo::GitHubAppImage { .. } => {
                let release = self.release(info).await?;
                let asset = update::find_appimage_asset(&release, std::env::consts::ARCH)
                    .ok_or_else(|| {
                        AtlasError::AppImage(
                            "the newest release has no AppImage for this computer".into(),
                        )
                    })?;
                let version = release
                    .tag_name
                    .as_deref()
                    .and_then(update::version_from_tag)
                    .or_else(|| update::version_from_filename(&asset.name));
                let url = asset.browser_download_url.clone();
                return Ok((Newest::Asset { url }, version));
            }
        };
        let header = update::parse_zsync(&self.get(&zsync_url).await?, &zsync_url)?;
        let version = tag
            .as_deref()
            .and_then(update::version_from_tag)
            .or_else(|| {
                let name = header
                    .filename
                    .as_deref()
                    .or_else(|| header.url.rsplit('/').next());
                name.and_then(update::version_from_filename)
            });
        Ok((Newest::Zsync(header), version))
    }

    async fn release(&self, info: &UpdateInfo) -> Result<update::Release> {
        let path = info.release_path().unwrap_or_default();
        let api = self.github_api.trim_end_matches('/');
        update::parse_release(&self.get(&format!("{api}{path}")).await?)
    }

    /// Downloads a release file that comes without a checksum (the client only
    /// connects over HTTPS).
    async fn unchecked(
        &self,
        url: &str,
        part: &Path,
        progress: &ProgressTx,
    ) -> Result<UpdateStats> {
        self.download(url, part, progress).await?;
        let size = tokio::fs::metadata(part)
            .await
            .map_err(|e| AtlasError::io(part, e))?
            .len();
        Ok(UpdateStats {
            downloaded: size,
            reused: 0,
        })
    }

    /// Downloads the whole new file into `part` and checks its SHA-1.
    async fn full(
        &self,
        header: &update::ZsyncHeader,
        part: &Path,
        progress: &ProgressTx,
    ) -> Result<UpdateStats> {
        self.download(&header.url, part, progress).await?;
        let hashed = part.to_owned();
        let sha1 = blocking(move || sha1_file(&hashed)).await?;
        if sha1 != header.sha1 {
            return Err(AtlasError::AppImage(
                "downloaded file does not match the published checksum".into(),
            ));
        }
        let size = tokio::fs::metadata(part)
            .await
            .map_err(|e| AtlasError::io(part, e))?
            .len();
        Ok(UpdateStats {
            downloaded: size,
            reused: 0,
        })
    }

    /// Builds the new file in `part` from the blocks of `old` it shares and
    /// range requests for the rest. `None` when the `.zsync` file has no block
    /// table, a delta would not pay off, or anything fails (the caller then
    /// downloads the whole file).
    async fn delta(
        &self,
        header: &update::ZsyncHeader,
        old: &Path,
        part: &Path,
        progress: &ProgressTx,
    ) -> Option<UpdateStats> {
        let control = header.delta.as_ref()?;
        match self.try_delta(header, control, old, part, progress).await {
            Ok(stats) => stats,
            Err(err) => {
                eprintln!("atlas: delta update failed, downloading the whole file: {err}");
                let _ = tokio::fs::remove_file(part).await;
                None
            }
        }
    }

    async fn try_delta(
        &self,
        header: &update::ZsyncHeader,
        control: &zsync::ControlFile,
        old: &Path,
        part: &Path,
        progress: &ProgressTx,
    ) -> Result<Option<UpdateStats>> {
        let _ = progress.send(Progress {
            stage: ProgressStage::Preparing,
            fraction: None,
            bytes: None,
            message: Some("Comparing with the installed version".into()),
        });
        let (c, o) = (control.clone(), old.to_owned());
        let sources = blocking(move || zsync::find_matches(&c, &o)).await?;
        let ranges = zsync::missing_ranges(control, &sources, RANGE_MAX_GAP, RANGE_MAX_LEN);
        let needed: u64 = ranges.iter().map(|r| r.end - r.start).sum();
        if needed >= control.length || ranges.len() > RANGE_MAX_COUNT {
            return Ok(None);
        }
        let (c, o, p) = (control.clone(), old.to_owned(), part.to_owned());
        blocking(move || zsync::write_known(&c, &sources, &o, &p).map(drop)).await?;

        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .open(part)
            .await
            .map_err(|e| AtlasError::io(part, e))?;
        let mut fetched = futures_util::stream::iter(ranges)
            .map(|range| self.fetch_range(&header.url, range))
            .buffer_unordered(RANGE_PARALLEL);
        let mut downloaded = 0u64;
        send(progress, ProgressStage::Downloading, Some(0.0));
        while let Some(chunk) = fetched.next().await {
            let (offset, bytes) = chunk?;
            file.seek(std::io::SeekFrom::Start(offset))
                .await
                .map_err(|e| AtlasError::io(part, e))?;
            file.write_all(&bytes)
                .await
                .map_err(|e| AtlasError::io(part, e))?;
            downloaded += bytes.len() as u64;
            let _ = progress.send(Progress {
                stage: ProgressStage::Downloading,
                fraction: Some((downloaded as f64 / needed.max(1) as f64).min(1.0) as f32),
                bytes: Some((downloaded, needed)),
                message: None,
            });
        }
        file.flush().await.map_err(|e| AtlasError::io(part, e))?;
        drop(file);

        let hashed = part.to_owned();
        let sha1 = blocking(move || sha1_file(&hashed)).await?;
        if sha1 != header.sha1 {
            return Err(AtlasError::AppImage(
                "assembled file does not match the published checksum".into(),
            ));
        }
        Ok(Some(UpdateStats {
            downloaded,
            reused: control.length - needed,
        }))
    }

    /// Fetches one byte range; fails unless the server answers with exactly
    /// that range.
    async fn fetch_range(&self, url: &str, range: std::ops::Range<u64>) -> Result<(u64, Vec<u8>)> {
        let response = self
            .client
            .get(url)
            .header(
                reqwest::header::RANGE,
                format!("bytes={}-{}", range.start, range.end - 1),
            )
            .timeout(RANGE_TIMEOUT)
            .send()
            .await
            .map_err(|e| network(url, e))?;
        if response.status() != StatusCode::PARTIAL_CONTENT {
            return Err(AtlasError::Network(format!(
                "{url}: no range support (HTTP {})",
                response.status()
            )));
        }
        let length = range.end - range.start;
        let bytes = crate::net::read_body(response, length).await?;
        if bytes.len() as u64 != length {
            return Err(AtlasError::Network(format!("{url}: short range response")));
        }
        Ok((range.start, bytes))
    }

    /// Streams `url` into `dest`, reporting download progress.
    async fn download(&self, url: &str, dest: &Path, progress: &ProgressTx) -> Result<()> {
        let mut response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|e| network(url, e))?;
        if !response.status().is_success() {
            return Err(status_error(url, &response));
        }
        let total = response.content_length().filter(|n| *n > 0);
        let mut file = tokio::fs::File::create(dest)
            .await
            .map_err(|e| AtlasError::io(dest, e))?;
        let mut received: u64 = 0;
        let mut last_percent = None;
        send(progress, ProgressStage::Downloading, Some(0.0));
        while let Some(chunk) = response.chunk().await.map_err(|e| network(url, e))? {
            file.write_all(&chunk)
                .await
                .map_err(|e| AtlasError::io(dest, e))?;
            received += chunk.len() as u64;
            let fraction = total.map(|t| (received as f64 / t as f64).min(1.0) as f32);
            // Report at most once per percent to keep the channel quiet.
            let percent = fraction.map(|f| (f * 100.0) as u32);
            if percent.is_none() || percent != last_percent {
                last_percent = percent;
                let _ = progress.send(Progress {
                    stage: ProgressStage::Downloading,
                    fraction,
                    bytes: total.map(|t| (received, t)),
                    message: None,
                });
            }
        }
        file.flush().await.map_err(|e| AtlasError::io(dest, e))?;
        Ok(())
    }
}

/// Whether a desktop entry runs `file` (its path appears in `Exec` or `TryExec`).
fn runs(entry: &desktop::DesktopFile, file: &Path) -> bool {
    let path = file.to_string_lossy();
    ["Exec", "TryExec"].iter().any(|key| {
        entry.get_string(key).is_some_and(|value| {
            value
                .split(|c: char| c.is_whitespace() || c == '"' || c == '\'')
                .any(|token| token == path)
        })
    })
}

/// Builds an [`AtlasError::AppImage`] for malformed AppImages.
pub(crate) fn invalid(message: impl Into<String>) -> AtlasError {
    AtlasError::AppImage(message.into())
}

/// Architecture of an AppImage from its ELF header; `None` when unreadable.
async fn file_arch(file: &Path) -> Option<String> {
    use tokio::io::AsyncReadExt;
    let mut header = [0u8; 20];
    let mut f = tokio::fs::File::open(file).await.ok()?;
    f.read_exact(&mut header).await.ok()?;
    elf::machine(&header).map(str::to_owned)
}

fn display_name(bundle: &Bundle) -> String {
    bundle
        .desktop
        .get_string("Name")
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| bundle.id().to_owned())
}

fn version_of(bundle: &Bundle) -> Option<String> {
    bundle
        .desktop
        .get_string("X-AppImage-Version")
        .filter(|v| !v.trim().is_empty())
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| AtlasError::AppImage(format!("background task failed: {e}")))?
}

fn sha1_file(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path).map_err(|e| AtlasError::io(path, e))?;
    let mut hasher = Sha1::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = file.read(&mut buf).map_err(|e| AtlasError::io(path, e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

async fn create_dir(dir: &Path) -> Result<()> {
    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|e| AtlasError::io(dir, e))
}

/// Renames `from` to `to`, copying across file systems; `progress` hears
/// about the copy.
async fn move_file(from: &Path, to: &Path, progress: Option<&ProgressTx>) -> Result<()> {
    match tokio::fs::rename(from, to).await {
        Ok(()) => Ok(()),
        Err(err) if err.raw_os_error() == Some(18) => {
            // EXDEV: copy to a temporary name next to the target, then rename.
            let tmp = to.with_extension("AppImage.part");
            let copied = async {
                match progress {
                    Some(progress) => copy_reporting(from, &tmp, progress).await?,
                    None => {
                        tokio::fs::copy(from, &tmp)
                            .await
                            .map_err(|e| AtlasError::io(&tmp, e))?;
                    }
                }
                tokio::fs::rename(&tmp, to)
                    .await
                    .map_err(|e| AtlasError::io(to, e))
            }
            .await;
            if copied.is_err() {
                let _ = tokio::fs::remove_file(&tmp).await;
            }
            copied?;
            remove_if_exists(from).await
        }
        Err(err) => Err(AtlasError::io(from, err)),
    }
}

/// Copies `from` to `to`, reporting the bytes copied at most once per percent.
async fn copy_reporting(from: &Path, to: &Path, progress: &ProgressTx) -> Result<()> {
    use tokio::io::AsyncReadExt;
    let mut source = tokio::fs::File::open(from)
        .await
        .map_err(|e| AtlasError::io(from, e))?;
    let total = source
        .metadata()
        .await
        .map_err(|e| AtlasError::io(from, e))?
        .len();
    let mut target = tokio::fs::File::create(to)
        .await
        .map_err(|e| AtlasError::io(to, e))?;
    let mut buf = vec![0u8; 1 << 20];
    let mut copied: u64 = 0;
    let mut last_percent = None;
    loop {
        let n = source
            .read(&mut buf)
            .await
            .map_err(|e| AtlasError::io(from, e))?;
        if n == 0 {
            break;
        }
        target
            .write_all(&buf[..n])
            .await
            .map_err(|e| AtlasError::io(to, e))?;
        copied += n as u64;
        let fraction = (copied as f64 / total.max(1) as f64).min(1.0) as f32;
        let percent = (fraction * 100.0) as u32;
        if last_percent != Some(percent) {
            last_percent = Some(percent);
            // A closed receiver only means nobody is watching.
            let _ = progress.send(Progress {
                stage: ProgressStage::Installing,
                fraction: Some(fraction),
                bytes: Some((copied, total.max(copied))),
                message: None,
            });
        }
    }
    target.flush().await.map_err(|e| AtlasError::io(to, e))
}

async fn remove_if_exists(path: &Path) -> Result<()> {
    match tokio::fs::remove_file(path).await {
        Err(err) if err.kind() != ErrorKind::NotFound => Err(AtlasError::io(path, err)),
        _ => Ok(()),
    }
}

fn send(progress: &ProgressTx, stage: ProgressStage, fraction: Option<f32>) {
    // A closed receiver only means nobody is watching.
    let _ = progress.send(Progress {
        stage,
        fraction,
        bytes: None,
        message: None,
    });
}

fn not_found(id: &str) -> AtlasError {
    AtlasError::AppImage(format!("no integrated AppImage with id {id}"))
}

fn network(url: &str, err: reqwest::Error) -> AtlasError {
    if err.is_builder() && url.starts_with("http://") {
        return AtlasError::Network(format!("{url}: updates are only downloaded over HTTPS"));
    }
    AtlasError::Network(format!("{url}: {err}"))
}

fn status_error(url: &str, response: &reqwest::Response) -> AtlasError {
    let status = response.status();
    let rate_limited = matches!(
        status,
        StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS
    ) && response
        .headers()
        .get("x-ratelimit-remaining")
        .is_some_and(|v| v == "0");
    if rate_limited {
        AtlasError::Network("GitHub API rate limit exceeded; try again later".into())
    } else {
        AtlasError::Network(format!("{url}: HTTP {status}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex as StdMutex};
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    type Routes = Arc<StdMutex<HashMap<String, (u16, Vec<u8>)>>>;

    /// Minimal HTTP/1.1 server answering GETs from a route table.
    async fn fake_server(routes: Routes) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let routes = Arc::clone(&routes);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 1024];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        let n = socket.read(&mut chunk).await.unwrap();
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let head = String::from_utf8_lossy(&buf);
                    let path = head.split(' ').nth(1).unwrap_or("/").to_owned();
                    let (status, body) = routes
                        .lock()
                        .unwrap()
                        .get(&path)
                        .cloned()
                        .unwrap_or((404, b"{}".to_vec()));
                    // `Range: bytes=a-b` is honoured unless the path says `norange`.
                    let range = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("range: bytes=")
                                .map(str::to_owned)
                        })
                        .and_then(|r| {
                            let (a, b) = r.trim().split_once('-')?;
                            Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?))
                        })
                        .filter(|_| status == 200 && !path.contains("norange"));
                    let (status, body) = match range {
                        Some((a, b)) if a <= b && b < body.len() => (206, body[a..=b].to_vec()),
                        _ => (status, body),
                    };
                    let header = format!(
                        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    socket.write_all(header.as_bytes()).await.unwrap();
                    socket.write_all(&body).await.unwrap();
                });
            }
        });
        format!("http://{addr}")
    }

    struct Fixture {
        dir: tempfile::TempDir,
        manager: AppImageManager,
        routes: Routes,
        base: String,
        paths: Paths,
    }

    async fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let routes: Routes = Arc::default();
        let base = fake_server(Arc::clone(&routes)).await;
        let paths = Paths {
            install_dir: dir.path().join("Applications"),
            data_home: dir.path().join("share"),
            data_dirs: vec![dir.path().join("system")],
        };
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let manager = AppImageManager::with_client(client, paths.clone(), base.clone());
        Fixture {
            dir,
            manager,
            routes,
            base,
            paths,
        }
    }

    fn zsync_for(bytes: &[u8], url: &str) -> Vec<u8> {
        let mut hasher = Sha1::new();
        hasher.update(bytes);
        let sha: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        format!("zsync: 0.6.2\nURL: {url}\nSHA-1: {sha}\n\n").into_bytes()
    }

    fn sha1_hex(bytes: &[u8]) -> String {
        Sha1::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// A `.zsync` file with a block table, as `zsyncmake` writes it.
    fn zsync_with_blocks(bytes: &[u8], url: &str) -> Vec<u8> {
        zsync::tests::make(bytes, 1024, 2, 3, 8, url, &sha1_hex(bytes))
    }

    /// Serves `target` at `path` and runs a delta update from `old`.
    async fn run_delta(
        old: &[u8],
        target: &[u8],
        path: &str,
        sha1: &str,
    ) -> (Option<UpdateStats>, Option<Vec<u8>>) {
        let fx = fixture().await;
        fx.routes
            .lock()
            .unwrap()
            .insert(path.into(), (200, target.to_vec()));
        let url = format!("{}{path}", fx.base);
        let body = zsync::tests::make(target, 1024, 2, 3, 8, &url, sha1);
        let header = update::parse_zsync(&body, &format!("{}/z.zsync", fx.base)).unwrap();
        let old_path = fx.dir.path().join("old.AppImage");
        std::fs::write(&old_path, old).unwrap();
        let part = fx.dir.path().join("new.part");
        let (tx, _rx) = mpsc::unbounded_channel();
        let stats = fx
            .manager
            .remote()
            .delta(&header, &old_path, &part, &tx)
            .await;
        (stats, std::fs::read(&part).ok())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn delta_update_downloads_only_changed_blocks() {
        let old = zsync::tests::noise(400_000, 11);
        let mut target = old[..150_000].to_vec();
        target.extend_from_slice(&zsync::tests::noise(5_000, 12));
        target.extend_from_slice(&old[160_000..]);
        let (stats, part) = run_delta(&old, &target, "/new", &sha1_hex(&target)).await;
        let stats = stats.expect("delta update");
        assert_eq!(part.as_deref(), Some(&target[..]));
        assert!(stats.downloaded < 80_000, "downloaded {}", stats.downloaded);
        assert_eq!(stats.downloaded + stats.reused, target.len() as u64);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn delta_update_gives_way_to_a_full_download() {
        let old = zsync::tests::noise(100_000, 13);
        let mut target = old.clone();
        target[50_000] ^= 1;
        // The server ignores ranges.
        let (stats, part) = run_delta(&old, &target, "/norange", &sha1_hex(&target)).await;
        assert_eq!((stats, part), (None, None));
        // The assembled file does not match the published checksum.
        let (stats, part) = run_delta(&old, &target, "/new", &sha1_hex(b"other")).await;
        assert_eq!((stats, part), (None, None));
        // Nothing in common: a delta would not save anything.
        let other = zsync::tests::noise(100_000, 14);
        let (stats, _) = run_delta(&old, &other, "/new", &sha1_hex(&other)).await;
        assert_eq!(stats, None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn files_of_other_apps_are_never_overwritten() {
        let fx = fixture().await;
        let dir = fx.paths.install_dir.clone();
        std::fs::create_dir_all(&dir).unwrap();
        let app = |name: &str, mark: &str| {
            let mut bytes = elf::tests::fake_runtime(None);
            bytes[8..11].copy_from_slice(b"AI\x02");
            bytes.extend_from_slice(format!("XXXX {mark}").as_bytes());
            let path = fx.dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        };
        // A file Atlas did not put there.
        std::fs::write(dir.join("a_b.AppImage"), b"mine").unwrap();
        // Two ids with the same file name form.
        let first = fx
            .manager
            .integrate(&app("a+b.AppImage", "1"))
            .await
            .unwrap();
        let second = fx
            .manager
            .integrate(&app("a b.AppImage", "2"))
            .await
            .unwrap();
        assert_ne!(first, second);
        assert_eq!(std::fs::read(dir.join("a_b.AppImage")).unwrap(), b"mine");
        let state = fx.manager.load_state().await.unwrap();
        assert_eq!(state.apps[&first].file, dir.join("a_b-2.AppImage"));
        assert_eq!(state.apps[&second].file, dir.join("a_b-3.AppImage"));
        assert_ne!(
            state.apps[&first].desktop_file,
            state.apps[&second].desktop_file
        );

        // A new version takes the place of the old one.
        fx.manager
            .integrate(&app("a+b.AppImage", "new"))
            .await
            .unwrap();
        let state = fx.manager.load_state().await.unwrap();
        assert_eq!(state.apps[&first].file, dir.join("a_b-2.AppImage"));
        assert!(
            std::fs::read(dir.join("a_b-2.AppImage"))
                .unwrap()
                .ends_with(b"new")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn updates_through_a_source_set_by_the_user() {
        let fx = fixture().await;
        let downloads = fx.dir.path().join("Downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        let Some(v1) = bundle::tests::build(&downloads, "Cool-1", None, "1.0") else {
            eprintln!("mksquashfs missing; skipping");
            return;
        };
        let id = fx.manager.integrate(&v1).await.unwrap();
        let list = fx.manager.list().await.unwrap();
        assert!(!list[0].updatable);

        let err = fx.manager.set_update_source(&id, "hello").await;
        assert!(err.is_err());
        fx.manager
            .set_update_source(&id, "https://github.com/jane/cool")
            .await
            .unwrap();
        let list = fx.manager.list().await.unwrap();
        assert!(list[0].updatable);
        assert_eq!(
            list[0].update_source.as_deref(),
            Some("gh-releases-appimage|jane|cool")
        );

        let publish = |tag: &str, file: &str| {
            let release = format!(
                r#"{{"tag_name":"{tag}","assets":[{{"name":"{file}","browser_download_url":"{}/dl/{file}"}}]}}"#,
                fx.base
            );
            fx.routes.lock().unwrap().insert(
                "/repos/jane/cool/releases/latest".into(),
                (200, release.into_bytes()),
            );
        };
        // The newest release is the installed version.
        publish("v1.0", "Cool-1.0.AppImage");
        assert!(fx.manager.check_updates().await.unwrap().is_empty());

        let staging = fx.dir.path().join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        let v2 = bundle::tests::build(&staging, "Cool-2", None, "2.0").unwrap();
        fx.routes.lock().unwrap().insert(
            "/dl/Cool-2.0.AppImage".into(),
            (200, std::fs::read(&v2).unwrap()),
        );
        publish("v2.0", "Cool-2.0.AppImage");
        assert_eq!(
            fx.manager.check_updates().await.unwrap(),
            [AvailableUpdate {
                id: id.clone(),
                version: Some("2.0".into()),
            }]
        );
        let (tx, _rx) = mpsc::unbounded_channel();
        assert!(fx.manager.update(&id, tx).await.unwrap().is_some());
        let list = fx.manager.list().await.unwrap();
        assert_eq!(list[0].version.as_deref(), Some("2.0"));
        // The source survives the update; the installed release is known now.
        assert!(list[0].update_source.is_some());
        assert!(fx.manager.check_updates().await.unwrap().is_empty());

        // An empty input goes back to the file's own update information.
        fx.manager.set_update_source(&id, " ").await.unwrap();
        assert!(!fx.manager.list().await.unwrap()[0].updatable);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn integrate_update_remove_cycle() {
        let fx = fixture().await;
        let downloads = fx.dir.path().join("Downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        let info = "gh-releases-zsync|jane|cool|latest|Cool-*.AppImage.zsync";
        let Some(v1) = bundle::tests::build(&downloads, "Cool-1", Some(info), "1.0") else {
            eprintln!("mksquashfs missing; skipping");
            return;
        };

        let preview = fx.manager.inspect(&v1).await.unwrap();
        assert_eq!(preview.id, "org.example.Cool");
        assert_eq!(preview.name, "Cool App");
        assert_eq!(preview.version.as_deref(), Some("1.0"));
        assert!(preview.updatable);
        assert!(!preview.replaces);

        let id = fx.manager.integrate(&v1).await.unwrap();
        assert_eq!(id, "org.example.Cool");
        assert!(!v1.exists(), "the file is moved");
        let file = fx.paths.install_dir.join("org.example.Cool.AppImage");
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        let icon = fx.paths.icon_dir().join("org.example.Cool.svg");
        assert!(icon.exists());
        let desktop_file = fx.paths.applications_dir().join("org.example.Cool.desktop");
        let entry = std::fs::read_to_string(&desktop_file).unwrap();
        assert!(entry.contains(&format!("Exec=\"{}\" %U", file.display())));
        assert!(entry.contains(&format!("Icon={}", icon.display())));
        assert!(!entry.contains("TryExec"));

        // A loose file in the install directory is listed as not integrated.
        std::fs::write(fx.paths.install_dir.join("Other.AppImage"), b"\x7fELF").unwrap();
        let list = fx.manager.list().await.unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id.as_deref(), Some("org.example.Cool"));
        assert!(list[0].updatable);
        assert_eq!(list[1].id, None);
        assert_eq!(list[1].name, "Other");

        // The published version is the installed one: no update.
        let installed = std::fs::read(&file).unwrap();
        {
            let mut r = fx.routes.lock().unwrap();
            let release = format!(
                r#"{{"assets":[{{"name":"Cool-1.AppImage.zsync","browser_download_url":"{}/dl/Cool.zsync"}}]}}"#,
                fx.base
            );
            r.insert(
                "/repos/jane/cool/releases/latest".into(),
                (200, release.into_bytes()),
            );
            r.insert(
                "/dl/Cool.zsync".into(),
                (200, zsync_for(&installed, "Cool-1.AppImage")),
            );
        }
        assert!(fx.manager.check_updates().await.unwrap().is_empty());

        // A new version is published.
        let staging = fx.dir.path().join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        let v2 = bundle::tests::build(&staging, "Cool-2", Some(info), "2.0").unwrap();
        let v2_bytes = std::fs::read(&v2).unwrap();
        {
            let mut r = fx.routes.lock().unwrap();
            r.insert(
                "/dl/Cool.zsync".into(),
                (200, zsync_with_blocks(&v2_bytes, "Cool-2.AppImage")),
            );
            r.insert("/dl/Cool-2.AppImage".into(), (200, v2_bytes.clone()));
        }
        assert_eq!(
            fx.manager.check_updates().await.unwrap(),
            [AvailableUpdate {
                id: "org.example.Cool".into(),
                version: Some("2".into()),
            }]
        );
        let (tx, mut rx) = mpsc::unbounded_channel();
        assert!(
            fx.manager
                .update("org.example.Cool", tx)
                .await
                .unwrap()
                .is_some()
        );
        let mut stages = Vec::new();
        while let Ok(p) = rx.try_recv() {
            stages.push(p.stage);
        }
        assert!(stages.contains(&ProgressStage::Downloading));
        assert_eq!(std::fs::read(&file).unwrap(), v2_bytes);
        let list = fx.manager.list().await.unwrap();
        assert_eq!(list[0].version.as_deref(), Some("2.0"));
        assert!(fx.manager.check_updates().await.unwrap().is_empty());
        let (tx, _rx) = mpsc::unbounded_channel();
        assert!(
            fx.manager
                .update("org.example.Cool", tx)
                .await
                .unwrap()
                .is_none()
        );

        // Remove only the integration, then integrate again and remove fully.
        fx.manager.remove("org.example.Cool", true).await.unwrap();
        assert!(file.exists());
        assert!(!desktop_file.exists());
        assert!(!icon.exists());
        fx.manager.integrate(&file).await.unwrap();
        fx.manager.remove("org.example.Cool", false).await.unwrap();
        assert!(!file.exists());
        assert!(fx.manager.remove("org.example.Cool", false).await.is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn repairs_entries_of_older_revisions() {
        let fx = fixture().await;
        let Some(app) = bundle::tests::build(&fx.dir.path().join("dl"), "cool", None, "1") else {
            return;
        };
        let id = fx.manager.integrate(&app).await.unwrap();
        let state_path = fx.paths.state_file();
        let mut state = State::load(&state_path).await.unwrap();
        let entry = &state.apps[&id];
        assert_eq!(entry.integration, INTEGRATION_REVISION);
        let desktop_file = entry.desktop_file.clone();
        let text = std::fs::read_to_string(&desktop_file).unwrap();
        assert!(text.contains("StartupWMClass=org.example.Cool\n"));

        // Nothing to do for current entries.
        assert!(fx.manager.repair().await.unwrap().is_empty());

        // Simulate an entry written by an older Atlas.
        std::fs::write(
            &desktop_file,
            text.replace("StartupWMClass=org.example.Cool\n", ""),
        )
        .unwrap();
        state.apps.get_mut(&id).unwrap().integration = 0;
        state.save(&state_path).await.unwrap();

        let repaired = fx.manager.repair().await.unwrap();
        assert_eq!(repaired.len(), 1);
        assert_eq!(repaired[0].id, id);
        assert_eq!(repaired[0].renamed, None);
        let text = std::fs::read_to_string(&desktop_file).unwrap();
        assert!(text.contains("StartupWMClass=org.example.Cool\n"));
        let state = State::load(&state_path).await.unwrap();
        assert_eq!(state.apps[&id].integration, INTEGRATION_REVISION);
        assert_eq!(state.apps.len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn launch_options_and_self_updates() {
        let fx = fixture().await;
        let dl = fx.dir.path().join("dl");
        let Some(app) = bundle::tests::build(&dl, "cool", None, "1") else {
            return;
        };
        let id = fx.manager.integrate(&app).await.unwrap();
        let launch = LaunchOptions {
            args: "--ozone-platform=wayland".into(),
            env: vec![("GDK_BACKEND".into(), "x11".into())],
        };
        let bad = LaunchOptions {
            args: "\"open".into(),
            env: Vec::new(),
        };
        assert!(fx.manager.set_launch_options(&id, bad).await.is_err());
        fx.manager
            .set_launch_options(&id, launch.clone())
            .await
            .unwrap();
        let listed = fx.manager.list().await.unwrap();
        assert_eq!(listed[0].launch, launch);
        let desktop_file = listed[0].desktop_file.clone().unwrap();
        let text = std::fs::read_to_string(&desktop_file).unwrap();
        assert!(text.contains("Exec=env \"GDK_BACKEND=x11\" "), "{text}");
        assert!(text.contains("\"--ozone-platform=wayland\""), "{text}");

        // The app replaces its own file with a newer version.
        let file = listed[0].file.clone();
        let Some(newer) = bundle::tests::build(&dl, "cool", None, "2") else {
            return;
        };
        std::fs::copy(&newer, &file).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000))
            .unwrap();
        assert_eq!(fx.manager.repair().await.unwrap().len(), 1);
        let listed = fx.manager.list().await.unwrap();
        assert_eq!(listed[0].version.as_deref(), Some("2"));
        assert_eq!(listed[0].launch, launch);
        assert!(fx.manager.repair().await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn takes_over_entries_of_other_tools() {
        let fx = fixture().await;
        std::fs::create_dir_all(&fx.paths.install_dir).unwrap();
        let Some(app) = bundle::tests::build(&fx.paths.install_dir, "cool", None, "1") else {
            return;
        };
        let applications = fx.paths.applications_dir();
        std::fs::create_dir_all(&applications).unwrap();
        let foreign = applications.join("cool.desktop");
        std::fs::write(
            &foreign,
            format!(
                "[Desktop Entry]\nName=Cool (Gear Lever)\nX-AppImage-Version=0.9\n\
                 Exec=env DESKTOPINTEGRATION=1 {} %F\n",
                app.display()
            ),
        )
        .unwrap();
        let unrelated = applications.join("other.desktop");
        std::fs::write(&unrelated, "[Desktop Entry]\nName=Other\nExec=other\n").unwrap();

        let list = fx.manager.list().await.unwrap();
        assert_eq!(list.len(), 1);
        assert!(list[0].external);
        assert_eq!(list[0].id, None);
        assert_eq!(list[0].name, "Cool (Gear Lever)");
        assert_eq!(list[0].version.as_deref(), Some("0.9"));
        assert_eq!(list[0].desktop_file.as_ref(), Some(&foreign));

        fx.manager.integrate(&app).await.unwrap();
        assert!(!foreign.exists(), "the old entry is replaced");
        assert!(unrelated.exists());
        let list = fx.manager.list().await.unwrap();
        assert_eq!(list.len(), 1);
        assert!(!list[0].external);
        assert_eq!(list[0].name, "Cool App");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn renames_legacy_entries() {
        let fx = fixture().await;
        let Some(app) = bundle::tests::build(&fx.dir.path().join("dl"), "cool", None, "1") else {
            return;
        };
        let id = fx.manager.integrate(&app).await.unwrap();
        let applications = fx.paths.applications_dir();
        let current = applications.join("org.example.Cool.desktop");
        let legacy = applications.join("atlas-appimage-org.example.Cool.desktop");

        // Simulate an entry written by Atlas up to v0.15.
        std::fs::rename(&current, &legacy).unwrap();
        let state_path = fx.paths.state_file();
        let mut state = State::load(&state_path).await.unwrap();
        let entry = state.apps.get_mut(&id).unwrap();
        entry.desktop_file = legacy.clone();
        entry.integration = 1;
        state.save(&state_path).await.unwrap();

        let repaired = fx.manager.repair().await.unwrap();
        assert_eq!(
            repaired,
            [Repaired {
                id: id.clone(),
                renamed: Some((
                    "atlas-appimage-org.example.Cool.desktop".into(),
                    "org.example.Cool.desktop".into()
                )),
            }]
        );
        assert!(current.exists());
        assert!(!legacy.exists());
        let state = State::load(&state_path).await.unwrap();
        assert_eq!(state.apps[&id].desktop_file, current);
        assert_eq!(fx.manager.list().await.unwrap().len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn keeps_desktop_ids_of_other_apps() {
        let fx = fixture().await;
        let Some(app) = bundle::tests::build(&fx.dir.path().join("dl"), "cool", None, "1") else {
            return;
        };
        // The same app installed as a system package, and an unrelated user entry
        // with the desktop id of a second AppImage.
        let system = fx.paths.data_dirs[0].join("applications");
        std::fs::create_dir_all(&system).unwrap();
        std::fs::write(system.join("org.example.Cool.desktop"), "[Desktop Entry]\n").unwrap();

        fx.manager.integrate(&app).await.unwrap();
        let applications = fx.paths.applications_dir();
        assert!(!applications.join("org.example.Cool.desktop").exists());
        assert!(
            applications
                .join("org.example.Cool.appimage.desktop")
                .exists()
        );

        std::fs::remove_file(system.join("org.example.Cool.desktop")).unwrap();
        let user = applications.join("org.example.Cool.desktop");
        let text = "[Desktop Entry]\nName=Mine\nExec=mine\n";
        std::fs::write(&user, text).unwrap();
        let file = fx.paths.install_dir.join("org.example.Cool.AppImage");
        fx.manager.integrate(&file).await.unwrap();
        assert_eq!(std::fs::read_to_string(&user).unwrap(), text);
        assert!(
            applications
                .join("org.example.Cool.appimage.desktop")
                .exists()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rejected_download_leaves_no_files() {
        let fx = fixture().await;
        let info = format!("zsync|{}/c.zsync", fx.base);
        let Some(v1) = bundle::tests::build(fx.dir.path(), "Cool", Some(&info), "1") else {
            return;
        };
        fx.manager.integrate(&v1).await.unwrap();
        {
            let mut r = fx.routes.lock().unwrap();
            r.insert(
                "/c.zsync".into(),
                (200, zsync_for(b"expected", "new.AppImage")),
            );
            r.insert("/new.AppImage".into(), (200, b"tampered".to_vec()));
        }
        let (tx, _rx) = mpsc::unbounded_channel();
        assert!(fx.manager.update("org.example.Cool", tx).await.is_err());
        let names: Vec<_> = std::fs::read_dir(&fx.paths.install_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["org.example.Cool.AppImage"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn copy_reports_bytes_copied() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("big.AppImage");
        let to = dir.path().join("copy.part");
        let data: Vec<u8> = (0..(3 << 20) + 17).map(|i| (i % 251) as u8).collect();
        std::fs::write(&from, &data).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        copy_reporting(&from, &to, &tx).await.unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), data);
        let mut reports = Vec::new();
        while let Ok(p) = rx.try_recv() {
            reports.push(p);
        }
        assert!(reports.len() >= 2, "one report per chunk at least");
        let last = reports.last().unwrap();
        assert_eq!(last.fraction, Some(1.0));
        assert_eq!(last.bytes, Some((data.len() as u64, data.len() as u64)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rejects_non_appimage_and_protects_integrated_files() {
        let fx = fixture().await;
        let bogus = fx.dir.path().join("bogus.AppImage");
        std::fs::write(&bogus, b"<html></html>").unwrap();
        assert!(fx.manager.integrate(&bogus).await.is_err());
        assert!(bogus.exists(), "rejected files are not moved");
        assert!(fx.manager.list().await.unwrap().is_empty());

        let Some(app) = bundle::tests::build(fx.dir.path(), "Cool", None, "1") else {
            return;
        };
        fx.manager.integrate(&app).await.unwrap();
        let file = fx.paths.install_dir.join("org.example.Cool.AppImage");
        assert!(fx.manager.delete_file(&file).await.is_err());
        assert!(!fx.manager.list().await.unwrap()[0].updatable);
    }

    /// Checks real AppImages for updates (reads `.zsync` files only). Run with
    /// `ATLAS_APPIMAGES=<dir> cargo test -p atlas-core -- --ignored --nocapture live_update_check`.
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "needs real AppImage files and network access"]
    async fn live_update_check() {
        let Ok(dir) = std::env::var("ATLAS_APPIMAGES") else {
            eprintln!("set ATLAS_APPIMAGES");
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths {
            install_dir: tmp.path().join("a"),
            data_home: tmp.path().join("s"),
            data_dirs: Vec::new(),
        };
        let remote = AppImageManager::with(paths, GITHUB_API.to_owned())
            .unwrap()
            .remote();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let Ok(bundle) = bundle::inspect(&path) else {
                continue;
            };
            let Some(info) = bundle.update_info.as_deref().and_then(UpdateInfo::parse) else {
                continue;
            };
            let local = sha1_file(&path).unwrap();
            match remote.newest(&info).await {
                Ok((Newest::Zsync(h), version)) => println!(
                    "{}: update={} version={version:?} url={}",
                    path.display(),
                    h.sha1 != local,
                    h.url
                ),
                Ok((Newest::Asset { url }, version)) => {
                    println!("{}: version={version:?} url={url}", path.display())
                }
                Err(e) => println!("{}: ERROR {e}", path.display()),
            }
        }
    }

    /// Shows how much of the newest version each real AppImage could reuse
    /// (reads `.zsync` files and the local files; downloads nothing else).
    /// Run with `ATLAS_APPIMAGES=~/AppImages cargo test -p atlas-core --release
    /// live_delta_plan -- --ignored --nocapture`. `ATLAS_APPIMAGES` may name a
    /// single file; `ATLAS_ZSYNC_URL` then compares it with that `.zsync` file
    /// (e.g. an older release) instead of the newest one.
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "needs real AppImage files and network access"]
    async fn live_delta_plan() {
        let Ok(dir) = std::env::var("ATLAS_APPIMAGES") else {
            eprintln!("set ATLAS_APPIMAGES");
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths {
            install_dir: tmp.path().join("a"),
            data_home: tmp.path().join("s"),
            data_dirs: Vec::new(),
        };
        let remote = AppImageManager::with(paths, GITHUB_API.to_owned())
            .unwrap()
            .remote();
        let dir = PathBuf::from(dir);
        let files: Vec<PathBuf> = if dir.is_file() {
            vec![dir]
        } else {
            let entries = std::fs::read_dir(dir).unwrap();
            entries.map(|e| e.unwrap().path()).collect()
        };
        for path in files {
            let Ok(bundle) = bundle::inspect(&path) else {
                continue;
            };
            let info = match std::env::var("ATLAS_ZSYNC_URL") {
                Ok(url) => UpdateInfo::Zsync { url },
                Err(_) => match bundle.update_info.as_deref().and_then(UpdateInfo::parse) {
                    Some(info) => info,
                    None => continue,
                },
            };
            let header = match remote.newest(&info).await {
                Ok((Newest::Zsync(h), _)) => h,
                Ok((Newest::Asset { url }, _)) => {
                    println!("{}: release file {url} (no .zsync)", path.display());
                    continue;
                }
                Err(e) => {
                    println!("{}: ERROR {e}", path.display());
                    continue;
                }
            };
            let Some(control) = header.delta.as_ref() else {
                println!("{}: no block table", path.display());
                continue;
            };
            let started = std::time::Instant::now();
            let sources = zsync::find_matches(control, &path).unwrap();
            let ranges = zsync::missing_ranges(control, &sources, RANGE_MAX_GAP, RANGE_MAX_LEN);
            let needed: u64 = ranges.iter().map(|r| r.end - r.start).sum();
            println!(
                "{}: {} blocks of {} B, target {} MB, download {} MB in {} requests, scan {:?}",
                path.display(),
                control.block_count(),
                control.blocksize,
                control.length >> 20,
                needed >> 20,
                ranges.len(),
                started.elapsed()
            );
        }
    }
}
