//! Flatpak backend.
//!
//! - Catalog: AppStream XML that Flatpak already caches locally for each remote
//!   (no network access needed).
//! - Installed apps and operations: the `flatpak` CLI (see ADR-006).

pub mod appstream;
pub mod cli;
mod native;

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use crate::backends::local::{self, LocalApp};
use crate::backends::{Backend, Progress, ProgressStage, ProgressTx};
use crate::config::{FlatpakConfig, FlatpakScope};
use crate::error::{AtlasError, Result};
use crate::model::{InstallState, Package, PackageFormat, UnusedComponent};
use crate::permissions::{self, Permissions};

/// Name of the Flatpak executable.
const FLATPAK: &str = "flatpak";

/// A local AppStream catalog of one remote in one installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppstreamSource {
    pub remote: String,
    pub scope: FlatpakScope,
    /// `appstream.xml` or `appstream.xml.gz`.
    pub file: PathBuf,
    /// Directory with cached icons (`128x128/`, `64x64/`).
    pub icon_root: PathBuf,
}

/// Backend for Flatpak apps.
#[derive(Debug)]
pub struct FlatpakBackend {
    config: FlatpakConfig,
    system_dir: PathBuf,
    user_dir: Option<PathBuf>,
    arch: String,
    /// Remote each app id was found in by the last [`Backend::catalog`] call.
    origins: Mutex<HashMap<String, String>>,
}

impl FlatpakBackend {
    /// Creates a backend using the standard Flatpak installation directories
    /// (honoring `FLATPAK_SYSTEM_DIR`, `FLATPAK_USER_DIR` and `XDG_DATA_HOME`).
    pub fn new(config: FlatpakConfig) -> Self {
        let env = |key: &str| std::env::var(key).ok().filter(|v| !v.is_empty());
        let system_dir = env("FLATPAK_SYSTEM_DIR")
            .map_or_else(|| PathBuf::from("/var/lib/flatpak"), PathBuf::from);
        let user_dir = env("FLATPAK_USER_DIR").map(PathBuf::from).or_else(|| {
            env("XDG_DATA_HOME")
                .map(PathBuf::from)
                .or_else(|| env("HOME").map(|home| PathBuf::from(home).join(".local/share")))
                .map(|data| data.join("flatpak"))
        });
        Self::with_dirs(config, system_dir, user_dir)
    }

    /// Creates a backend with explicit installation directories.
    pub fn with_dirs(
        config: FlatpakConfig,
        system_dir: PathBuf,
        user_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            config,
            system_dir,
            user_dir,
            arch: flatpak_arch().to_owned(),
            origins: Mutex::new(HashMap::new()),
        }
    }

    /// Installation directories in lookup order: the configured scope first.
    fn installations(&self) -> Vec<(FlatpakScope, &Path)> {
        let system = (FlatpakScope::System, self.system_dir.as_path());
        let user = self
            .user_dir
            .as_deref()
            .map(|dir| (FlatpakScope::User, dir));
        match self.config.scope {
            FlatpakScope::User => user.into_iter().chain([system]).collect(),
            FlatpakScope::System => [system].into_iter().chain(user).collect(),
        }
    }

    /// Local AppStream catalogs that exist on disk, in priority order:
    /// configured remotes in order, configured scope first within a remote.
    pub fn appstream_sources(&self) -> Vec<AppstreamSource> {
        let mut sources = Vec::new();
        for remote in &self.config.remotes {
            for (scope, dir) in self.installations() {
                let active = dir
                    .join("appstream")
                    .join(remote)
                    .join(&self.arch)
                    .join("active");
                let file = ["appstream.xml", "appstream.xml.gz"]
                    .iter()
                    .map(|name| active.join(name))
                    .find(|path| path.is_file());
                if let Some(file) = file {
                    sources.push(AppstreamSource {
                        remote: remote.clone(),
                        scope,
                        file,
                        icon_root: active.join("icons"),
                    });
                }
            }
        }
        sources
    }

    fn remote_for(&self, id: &str) -> Result<String> {
        let origins = self.origins.lock().unwrap_or_else(PoisonError::into_inner);
        origins
            .get(id)
            .or_else(|| self.config.remotes.first())
            .cloned()
            .ok_or_else(|| AtlasError::Config("flatpak.remotes is empty".into()))
    }
}

impl FlatpakBackend {
    /// Installed apps, marked with the updates in `pending`.
    async fn scan(&self, pending: Result<cli::Updates>) -> Result<super::Inventory> {
        let list = run(&["list", "--app", &format!("--columns={}", cli::LIST_COLUMNS)]).await?;
        let (updates, system) = match pending {
            Ok(found) => (found.apps, Ok(found.runtimes)),
            Err(error) => (HashMap::new(), Err(error)),
        };

        let mut seen = std::collections::HashSet::new();
        let refs: Vec<_> = cli::parse_installed(&list)
            .into_iter()
            // An app installed both per-user and system-wide is shown once.
            .filter(|r| seen.insert(r.id.clone()))
            .collect();
        // Apps from bundles or single-app remotes have no catalog entry to
        // describe them; their own exported files do. Catalog data still
        // wins when the catalog has the app (see `catalog::apply_installed`).
        let (system_dir, user_dir) = (self.system_dir.clone(), self.user_dir.clone());
        let count = refs.len();
        let lookups: Vec<_> = refs
            .iter()
            .map(|r| (r.id.clone(), r.installation.clone()))
            .collect();
        let locals = tokio::task::spawn_blocking(move || {
            lookups
                .iter()
                .map(|(id, installation)| {
                    let dir = match installation.as_str() {
                        "system" => Some(system_dir.as_path()),
                        "user" => user_dir.as_deref(),
                        _ => None,
                    };
                    dir.and_then(|dir| local_app(dir, id))
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_else(|_| vec![None; count]);

        let packages = refs
            .into_iter()
            .zip(locals)
            .map(|(r, local)| {
                let mut package = Package::new(PackageFormat::Flatpak, &r.id, r.name);
                if let Some(local) = local {
                    local.fill(&mut package);
                }
                package.state = match updates.get(&r.id) {
                    Some(available) => InstallState::UpdateAvailable {
                        installed: r.version.clone(),
                        available: available.clone(),
                    },
                    None => InstallState::Installed {
                        version: r.version.clone(),
                    },
                };
                package.version = r.version;
                package
            })
            .collect();
        Ok(super::Inventory { packages, system })
    }
}

impl FlatpakBackend {
    /// Whether Flatpak is installed. Blocking, but only checks a few paths.
    pub fn is_present() -> bool {
        std::env::var_os("PATH")
            .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(FLATPAK).is_file()))
    }
}

#[async_trait]
impl Backend for FlatpakBackend {
    fn format(&self) -> PackageFormat {
        PackageFormat::Flatpak
    }

    async fn is_available(&self) -> bool {
        run(&["--version"]).await.is_ok()
    }

    async fn catalog(&self) -> Result<Vec<Package>> {
        let sources = self.appstream_sources();
        if sources.is_empty() {
            return Err(AtlasError::Metadata(format!(
                "no local AppStream data for remotes {:?}; run `flatpak update --appstream`",
                self.config.remotes
            )));
        }
        let (packages, origins) = tokio::task::spawn_blocking(move || load_sources(&sources))
            .await
            .map_err(|e| AtlasError::Metadata(format!("catalog loading task failed: {e}")))??;
        *self.origins.lock().unwrap_or_else(PoisonError::into_inner) = origins;
        Ok(packages)
    }

    /// Runtimes nothing uses, as `flatpak uninstall --unused` lists them in
    /// every installation before asking to proceed. Stdin is closed, which
    /// answers "no": nothing is removed (checked on a test installation).
    async fn unused(&self) -> Result<Vec<UnusedComponent>> {
        let mut found = Vec::new();
        for (scope, _) in self.installations() {
            let args = ["uninstall", scope_flag(scope), "--unused"];
            let output = command(&args).output().await.map_err(spawn_error)?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            let rows = cli::parse_unused(&stdout);
            // Declining the question exits with 1; anything else is a failure.
            if rows.is_empty() && !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(command_failed(&args, output.status.code(), &stderr));
            }
            found.extend(rows);
        }
        if found.is_empty() {
            return Ok(Vec::new());
        }
        let sizes = run(&["list", "--runtime", "--columns=application,branch,size"])
            .await
            .map(|list| cli::parse_runtime_sizes(&list))
            .unwrap_or_default();
        found.sort();
        found.dedup();
        Ok(found
            .into_iter()
            .map(|(id, branch)| {
                let size = sizes.get(&(id.clone(), branch.clone())).copied();
                UnusedComponent { id, branch, size }
            })
            .collect())
    }

    /// `flatpak uninstall --unused` in every installation; the system one
    /// asks for authorization through polkit if it has something to remove.
    async fn remove_unused(&self) -> Result<()> {
        for (scope, _) in self.installations() {
            run(&[
                "uninstall",
                scope_flag(scope),
                "--unused",
                "-y",
                "--noninteractive",
            ])
            .await?;
        }
        Ok(())
    }

    /// Downloads fresh AppStream metadata for the configured remotes
    /// (`flatpak update --appstream`).
    async fn refresh_metadata(&self, _interactive: bool) -> Result<()> {
        for remote in &self.config.remotes {
            run(&[
                "update",
                "--appstream",
                scope_flag(self.config.scope),
                "--noninteractive",
                remote,
            ])
            .await?;
        }
        Ok(())
    }

    /// Flatpak update discovery reads the
    /// remote's summary itself; the AppStream data is not needed for it.
    fn refresh_finds_updates(&self) -> bool {
        false
    }

    /// The exported `<id>.desktop` of the first installation that has it
    /// (configured scope first).
    async fn launcher(&self, id: &str) -> Option<PathBuf> {
        if id.is_empty() || id.contains('/') {
            return None;
        }
        let candidates = exported_entries(&self.installations(), id);
        tokio::task::spawn_blocking(move || {
            candidates
                .into_iter()
                .find(|path| local::is_launchable(path))
        })
        .await
        .ok()
        .flatten()
    }

    /// Installed: the permissions in effect (`flatpak info`, including
    /// overrides). Otherwise the metadata the remote publishes, which costs a
    /// small download; tried in the configured installation first.
    async fn permissions(&self, id: &str, installed: bool) -> Result<Permissions> {
        validate_id(id)?;
        if installed && let Ok(text) = run(&["info", "--show-permissions", id]).await {
            return Ok(permissions::from_flatpak_metadata(&text));
        }
        let remote = self.remote_for(id)?;
        let mut last = None;
        for (scope, _) in self.installations() {
            let args = [
                "remote-info",
                scope_flag(scope),
                "--show-metadata",
                &remote,
                id,
            ];
            match run(&args).await {
                Ok(text) => return Ok(permissions::from_flatpak_metadata(&text)),
                Err(e) => last = Some(e),
            }
        }
        Err(last.map_or_else(
            || AtlasError::Config("no Flatpak installation".into()),
            |e| not_found_or(e, id),
        ))
    }

    async fn installed_local(&self) -> Result<Vec<Package>> {
        Ok(self.scan(Ok(cli::Updates::default())).await?.packages)
    }

    async fn inventory(&self) -> Result<super::Inventory> {
        self.scan(pending_updates().await).await
    }

    async fn install(&self, id: &str, progress: ProgressTx) -> Result<()> {
        validate_id(id)?;
        let remote = self.remote_for(id)?;
        let args = [
            "install",
            scope_flag(self.config.scope),
            "--noninteractive",
            "-y",
            &remote,
            id,
        ];
        run_with_progress(&args, &progress)
            .await
            .map_err(|e| not_found_or(e, id))
    }

    async fn remove(&self, id: &str) -> Result<()> {
        validate_id(id)?;
        // No scope flag: flatpak finds the installation the app lives in.
        run(&["uninstall", "--noninteractive", "-y", id])
            .await
            .map(drop)
            .map_err(|e| not_found_or(e, id))
    }

    async fn update(&self, id: &str, progress: ProgressTx) -> Result<()> {
        if id.starts_with("runtime/") {
            return update_runtime(id, &progress).await;
        }
        validate_id(id)?;
        run_with_progress(&["update", "--noninteractive", "-y", id], &progress)
            .await
            .map_err(|e| not_found_or(e, id))
    }
}

/// Updates everything in the user's own installation and returns how many
/// apps had an update. Only the user's session can do this (ADR-068).
pub(crate) async fn update_user_apps() -> Result<u64> {
    let columns = format!("--columns={}", cli::UPDATE_COLUMNS);
    let listed = run(&["remote-ls", "--user", "--updates", &columns]).await?;
    let updates = cli::parse_updates(&listed);
    if updates.apps.is_empty() && updates.runtimes.is_empty() {
        return Ok(0);
    }
    run(&["update", "--user", "--noninteractive", "-y"]).await?;
    Ok(updates.apps.len() as u64)
}

/// Prefer transaction planning. Older minimal installations can still
/// report directly changed refs through the CLI.
async fn pending_updates() -> Result<cli::Updates> {
    if let Some(lib) = native::library() {
        let scopes = run(&["list", "--all", "--columns=installation"]).await?;
        // The plan names refs only; the versions offered come from the CLI.
        let (refs, listed) = tokio::join!(
            tokio::task::spawn_blocking(move || native::pending(lib, &scopes)),
            listed_updates(),
        );
        let refs = refs.map_err(|e| AtlasError::Metadata(e.to_string()))??;
        // Without versions the updates are still worth showing.
        let versions = listed
            .map(|out| cli::parse_update_versions(&out))
            .unwrap_or_default();
        let mut updates = cli::Updates::default();
        for reference in refs {
            if let Some(id) = reference.split('/').nth(1) {
                let version = versions.get(&reference).cloned();
                updates.add(id.to_owned(), version, reference);
            }
        }
        return Ok(updates);
    }
    Ok(cli::parse_updates(&listed_updates().await?))
}

/// Output of `flatpak remote-ls --updates` with `cli::UPDATE_COLUMNS`.
async fn listed_updates() -> Result<String> {
    let columns = format!("--columns={}", cli::UPDATE_COLUMNS);
    run(&["remote-ls", "--updates", &columns]).await
}

/// Updates a runtime by its full ref in every installation that has it.
///
/// Flatpak runs one transaction per installation, each counting its steps
/// from 1 again, so the progress bar would restart. Atlas runs the
/// installations one after another itself and spreads the progress over
/// them, giving one bar from 0 to 100%.
async fn update_runtime(reference: &str, progress: &ProgressTx) -> Result<()> {
    let list = run(&["list", "--runtime", "--columns=ref,installation"]).await?;
    let groups = cli::group_by_installation(&[reference], &cli::parse_runtime_installations(&list));
    let total = groups.len();
    for (index, (installation, refs)) in groups.iter().enumerate() {
        let flag = installation_flag(installation);
        let mut args = vec!["update", flag.as_str(), "--noninteractive", "-y"];
        args.extend(refs.iter().map(String::as_str));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let update = async move { run_with_progress(&args, &tx).await };
        let forward = async {
            while let Some(p) = rx.recv().await {
                let _ = progress.send(cli::scale_progress(p, index, total));
            }
        };
        let (result, ()) = tokio::join!(update, forward);
        result?;
    }
    Ok(())
}

/// Command-line option selecting a Flatpak installation.
fn installation_flag(installation: &str) -> String {
    match installation {
        "system" => "--system".to_owned(),
        "user" => "--user".to_owned(),
        custom => format!("--installation={custom}"),
    }
}

/// Parses every source; the first source providing an id wins.
fn load_sources(sources: &[AppstreamSource]) -> Result<(Vec<Package>, HashMap<String, String>)> {
    let mut packages = Vec::new();
    let mut origins = HashMap::new();
    for source in sources {
        for package in appstream::load_file(&source.file, Some(&source.icon_root))? {
            if !origins.contains_key(&package.id) {
                origins.insert(package.id.clone(), source.remote.clone());
                packages.push(package);
            }
        }
    }
    Ok((packages, origins))
}

/// Flatpak's name for the current CPU architecture.
fn flatpak_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86" => "i386",
        other => other,
    }
}

/// Name and definition of the Flathub remote.
const FLATHUB: &str = "flathub";
const FLATHUB_REPO: &str = "https://dl.flathub.org/repo/flathub.flatpakrepo";

/// Whether Atlas is configured to show Flathub but Flatpak does not know it,
/// as on a new Fedora installation. `false` without Flatpak.
pub async fn flathub_missing(config: &FlatpakConfig) -> bool {
    config.remotes.iter().any(|r| r == FLATHUB)
        && run(&["remotes", "--columns=name"])
            .await
            .is_ok_and(|out| !out.lines().any(|line| line.trim() == FLATHUB))
}

/// Adds the Flathub remote (or enables a disabled one) and downloads its
/// catalog. Flatpak asks for authorization through polkit.
pub async fn add_flathub(config: &FlatpakConfig) -> Result<()> {
    let scope = scope_flag(config.scope);
    run(&[
        "remote-add",
        scope,
        "--if-not-exists",
        FLATHUB,
        FLATHUB_REPO,
    ])
    .await?;
    run(&["remote-modify", scope, "--enable", FLATHUB]).await?;
    run(&["update", "--appstream", scope, "--noninteractive", FLATHUB]).await?;
    Ok(())
}

fn scope_flag(scope: FlatpakScope) -> &'static str {
    match scope {
        FlatpakScope::User => "--user",
        FlatpakScope::System => "--system",
    }
}

/// App ids are ASCII letters, digits, `.`, `_` and `-`, and never start with
/// `-`, which `flatpak` would read as an option.
fn validate_id(id: &str) -> Result<()> {
    let valid = !id.is_empty()
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    if valid {
        Ok(())
    } else {
        Err(AtlasError::NotFound {
            format: PackageFormat::Flatpak,
            id: id.to_owned(),
        })
    }
}

/// Maps a "no such ref" command failure to [`AtlasError::NotFound`].
fn not_found_or(err: AtlasError, id: &str) -> AtlasError {
    match err {
        AtlasError::CommandFailed { ref stderr, .. } if cli::is_not_found(stderr) => {
            AtlasError::NotFound {
                format: PackageFormat::Flatpak,
                id: id.to_owned(),
            }
        }
        other => other,
    }
}

fn command(args: &[&str]) -> Command {
    let mut cmd = Command::new(FLATPAK);
    cmd.args(args)
        // Stable, untranslated output for the parsers.
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    cmd
}

fn spawn_error(err: io::Error) -> AtlasError {
    if err.kind() == io::ErrorKind::NotFound {
        AtlasError::BackendUnavailable(PackageFormat::Flatpak)
    } else {
        AtlasError::io(FLATPAK, err)
    }
}

fn command_failed(args: &[&str], code: Option<i32>, stderr: &str) -> AtlasError {
    AtlasError::CommandFailed {
        command: format!("{FLATPAK} {}", args.join(" ")),
        code,
        stderr: stderr.trim().to_owned(),
    }
}

/// Runs `flatpak <args>` and returns its stdout.
async fn run(args: &[&str]) -> Result<String> {
    let output = command(args).output().await.map_err(spawn_error)?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    if output.status.success() {
        Ok(stdout)
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(command_failed(args, output.status.code(), &stderr))
    }
}

/// Runs `flatpak <args>`, forwarding progress lines from stdout to `progress`.
///
/// `--noninteractive` switches flatpak to a quiet transaction that never
/// reports progress, so it is dropped when a pseudo-terminal is available;
/// `-y` still answers every question and stdin stays closed.
async fn run_with_progress(args: &[&str], progress: &ProgressTx) -> Result<()> {
    // A closed receiver only means nobody is watching; keep going.
    let report = |stage, fraction, message: Option<String>| {
        let _ = progress.send(Progress {
            stage,
            fraction,
            bytes: None,
            message,
        });
    };
    report(ProgressStage::Preparing, None, None);

    // Flatpak prints progress only to a terminal: give it a pseudo-terminal
    // as stdout, falling back to a pipe (no percentages) if none can be opened.
    let pty = open_pty()
        .inspect_err(|e| eprintln!("atlas: no pseudo-terminal for flatpak progress: {e}"))
        .ok();
    let interactive: Vec<&str>;
    let args = if pty.is_some() {
        interactive = args
            .iter()
            .copied()
            .filter(|a| *a != "--noninteractive")
            .collect();
        &interactive[..]
    } else {
        args
    };
    let mut cmd = command(args);
    cmd.stderr(Stdio::piped());
    let reader: Option<Box<dyn AsyncRead + Unpin + Send>> = match pty {
        Some((master, slave)) => {
            cmd.stdout(Stdio::from(slave));
            Some(Box::new(tokio::fs::File::from_std(master)))
        }
        None => {
            cmd.stdout(Stdio::piped());
            None
        }
    };
    let mut child = cmd.spawn().map_err(spawn_error)?;
    // The child holds the only copy of the terminal end now, so reading the
    // other end ends when flatpak exits.
    drop(cmd);
    let reader = reader.or_else(|| {
        child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn AsyncRead + Unpin + Send>)
    });
    let stderr = child.stderr.take();

    let forward = async {
        if let Some(reader) = reader {
            read_lines(reader, |line| {
                if let Some(p) = cli::parse_progress(&cli::strip_escapes(line)) {
                    let _ = progress.send(p);
                }
            })
            .await?;
        }
        Ok::<_, io::Error>(())
    };
    let collect = async {
        let mut text = String::new();
        if let Some(mut stderr) = stderr {
            let mut bytes = Vec::new();
            stderr.read_to_end(&mut bytes).await?;
            text = String::from_utf8_lossy(&bytes).into_owned();
        }
        Ok::<_, io::Error>(text)
    };
    let (forwarded, collected) = tokio::join!(forward, collect);
    forwarded.map_err(|e| AtlasError::io(FLATPAK, e))?;
    let stderr = collected.map_err(|e| AtlasError::io(FLATPAK, e))?;

    let status = child.wait().await.map_err(|e| AtlasError::io(FLATPAK, e))?;
    if !status.success() {
        return Err(command_failed(args, status.code(), &stderr));
    }
    report(ProgressStage::Finishing, Some(1.0), None);
    Ok(())
}

/// Opens a pseudo-terminal: the controlling end to read from and the
/// terminal end to hand to the child as stdout. The terminal is wide enough
/// for flatpak's progress line.
fn open_pty() -> io::Result<(std::fs::File, std::os::fd::OwnedFd)> {
    use rustix::fs::{Mode, OFlags};
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};

    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)?;
    grantpt(&master)?;
    unlockpt(&master)?;
    let name = ptsname(&master, Vec::new())?;
    let slave = rustix::fs::open(
        name.as_c_str(),
        OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let size = rustix::termios::Winsize {
        ws_row: 24,
        ws_col: 160,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    rustix::termios::tcsetwinsize(&slave, size)?;
    Ok((std::fs::File::from(master), slave))
}

/// Calls `on_line` for every line of `reader`; both `\n` and `\r` end a line,
/// since progress bars redraw with carriage returns.
async fn read_lines<R: AsyncRead + Unpin>(
    mut reader: R,
    mut on_line: impl FnMut(&str),
) -> io::Result<()> {
    let mut chunk = [0u8; 4096];
    let mut pending = Vec::new();
    loop {
        let n = match reader.read(&mut chunk).await {
            Ok(n) => n,
            // A pseudo-terminal reports EIO once the child closed its end.
            Err(e) if e.raw_os_error() == Some(rustix::io::Errno::IO.raw_os_error()) => 0,
            Err(e) => return Err(e),
        };
        if n == 0 {
            break;
        }
        for &byte in &chunk[..n] {
            if byte == b'\n' || byte == b'\r' {
                if !pending.is_empty() {
                    on_line(&String::from_utf8_lossy(&pending));
                    pending.clear();
                }
            } else {
                pending.push(byte);
            }
        }
    }
    if !pending.is_empty() {
        on_line(&String::from_utf8_lossy(&pending));
    }
    Ok(())
}

/// Paths of the exported desktop entry of `id` in each installation.
fn exported_entries(installations: &[(FlatpakScope, &Path)], id: &str) -> Vec<PathBuf> {
    installations
        .iter()
        .map(|(_, dir)| {
            dir.join("exports/share/applications")
                .join(format!("{id}.desktop"))
        })
        .collect()
}

/// What the exported files of the app `id` installed in the installation
/// `dir` say about it: `app/<id>/current/active/export/share/` holds the
/// desktop entry, the metainfo and the icons. Blocking.
fn local_app(dir: &Path, id: &str) -> Option<LocalApp> {
    let share = dir.join("app").join(id).join("current/active/export/share");
    let mut app = LocalApp::from_desktop(
        &share.join("applications").join(format!("{id}.desktop")),
        Path::new("/"),
    )?;
    for path in [
        share.join("metainfo").join(format!("{id}.metainfo.xml")),
        share.join("metainfo").join(format!("{id}.appdata.xml")),
        share.join("appdata").join(format!("{id}.appdata.xml")),
    ] {
        if app.add_metainfo(&path) {
            break;
        }
    }
    app.resolve_icon(&[share.join("icons")]);
    Some(app)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_never_options() {
        for id in ["org.gimp.GIMP", "com.x_y.App-2"] {
            assert!(validate_id(id).is_ok(), "{id}");
        }
        for id in ["", "--all", "-y", "org.x.A//stable", "a b"] {
            assert!(validate_id(id).is_err(), "{id}");
        }
    }

    #[tokio::test]
    async fn child_sees_a_terminal_and_reading_ends_when_it_exits() {
        let (master, slave) = open_pty().unwrap();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "test -t 1 && printf 'tty\\r 50%%\\n'"])
            .stdout(Stdio::from(slave))
            .stdin(Stdio::null());
        let mut child = cmd.spawn().unwrap();
        drop(cmd);
        let mut lines = Vec::new();
        read_lines(tokio::fs::File::from_std(master), |l| {
            lines.push(l.to_owned())
        })
        .await
        .unwrap();
        assert!(child.wait().await.unwrap().success());
        assert_eq!(lines, ["tty", " 50%"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn launcher_finds_the_exported_entry() {
        let dir = tempfile::tempdir().unwrap();
        let (system, user) = (dir.path().join("system"), dir.path().join("user"));
        let apps = user.join("exports/share/applications");
        std::fs::create_dir_all(&apps).unwrap();
        std::fs::write(
            apps.join("io.x.Satchel.desktop"),
            "[Desktop Entry]\nName=Satchel\nExec=/usr/bin/flatpak run io.x.Satchel\n",
        )
        .unwrap();
        let backend = FlatpakBackend::with_dirs(FlatpakConfig::default(), system, Some(user));
        assert_eq!(
            backend.launcher("io.x.Satchel").await,
            Some(apps.join("io.x.Satchel.desktop"))
        );
        assert_eq!(backend.launcher("io.x.Missing").await, None);
        assert_eq!(backend.launcher("../io.x.Satchel").await, None);
    }

    #[test]
    fn local_app_reads_exported_files() {
        let dir = tempfile::tempdir().unwrap();
        let share = dir
            .path()
            .join("app/io.x.Satchel/current/active/export/share");
        let write = |path: &str, text: &str| {
            let full = share.join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, text).unwrap();
        };
        write(
            "applications/io.x.Satchel.desktop",
            "[Desktop Entry]\nName=Satchel\nIcon=io.x.Satchel\n",
        );
        write(
            "metainfo/io.x.Satchel.metainfo.xml",
            r#"<component type="desktop-application"><id>io.x.Satchel</id>
            <name>Satchel</name><summary>Keeps things</summary></component>"#,
        );
        write("icons/hicolor/scalable/apps/io.x.Satchel.svg", "<svg/>");

        let app = local_app(dir.path(), "io.x.Satchel").unwrap();
        assert_eq!(app.summary, "Keeps things");
        assert_eq!(
            app.icon,
            Some(crate::model::Icon::Local(
                share.join("icons/hicolor/scalable/apps/io.x.Satchel.svg")
            ))
        );
        assert_eq!(local_app(dir.path(), "io.x.Missing"), None);
    }

    const MINI: &str = r#"<components>
  <component type="desktop-application"><id>org.a.App</id><name>A</name></component>
  <component type="desktop-application"><id>org.b.App</id><name>B</name></component>
</components>"#;

    fn write_catalog(dir: &Path, remote: &str, xml: &str) {
        let active = dir
            .join("appstream")
            .join(remote)
            .join(flatpak_arch())
            .join("active");
        std::fs::create_dir_all(active.join("icons")).unwrap();
        std::fs::write(active.join("appstream.xml"), xml).unwrap();
    }

    fn config(scope: FlatpakScope, remotes: &[&str]) -> FlatpakConfig {
        FlatpakConfig {
            scope,
            remotes: remotes.iter().map(|r| r.to_string()).collect(),
        }
    }

    #[test]
    fn sources_follow_remote_then_scope_order() {
        let tmp = tempfile::tempdir().unwrap();
        let (system, user) = (tmp.path().join("system"), tmp.path().join("user"));
        write_catalog(&system, "flathub", MINI);
        write_catalog(&user, "flathub", MINI);
        write_catalog(&system, "other", MINI);

        let backend = FlatpakBackend::with_dirs(
            config(FlatpakScope::User, &["other", "flathub", "missing"]),
            system.clone(),
            Some(user.clone()),
        );
        let found: Vec<_> = backend
            .appstream_sources()
            .into_iter()
            .map(|s| (s.remote, s.scope))
            .collect();
        assert_eq!(
            found,
            [
                ("other".into(), FlatpakScope::System),
                ("flathub".into(), FlatpakScope::User),
                ("flathub".into(), FlatpakScope::System),
            ]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn catalog_merges_sources_and_records_origin() {
        let tmp = tempfile::tempdir().unwrap();
        let system = tmp.path().join("system");
        write_catalog(&system, "flathub", MINI);
        write_catalog(
            &system,
            "beta",
            r#"<components><component type="desktop-application"><id>org.b.App</id><name>B beta</name></component></components>"#,
        );
        let backend = FlatpakBackend::with_dirs(
            config(FlatpakScope::System, &["beta", "flathub"]),
            system,
            None,
        );
        let names: Vec<_> = backend
            .catalog()
            .await
            .unwrap()
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(names, ["B beta", "A"]);
        assert_eq!(backend.remote_for("org.b.App").unwrap(), "beta");
        assert_eq!(backend.remote_for("org.a.App").unwrap(), "flathub");
        assert_eq!(backend.remote_for("org.unknown").unwrap(), "beta");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn catalog_without_data_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let backend = FlatpakBackend::with_dirs(
            config(FlatpakScope::User, &["flathub"]),
            tmp.path().to_path_buf(),
            None,
        );
        assert!(matches!(
            backend.catalog().await,
            Err(AtlasError::Metadata(_))
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn read_lines_splits_on_cr_and_lf() {
        let input: &[u8] =
            b"Installing 1/1\xe2\x80\xa6 10%\rInstalling 1/1\xe2\x80\xa6 90%\r\nDone.";
        let mut lines = Vec::new();
        read_lines(input, |l| lines.push(l.to_owned()))
            .await
            .unwrap();
        assert_eq!(
            lines,
            ["Installing 1/1… 10%", "Installing 1/1… 90%", "Done."]
        );
    }

    #[test]
    fn not_found_mapping() {
        let err = command_failed(&["uninstall"], Some(1), "error: org.x.Y not installed");
        assert!(matches!(
            not_found_or(err, "org.x.Y"),
            AtlasError::NotFound { .. }
        ));
    }

    /// Reads the real system catalog and installed apps. Run with
    /// `cargo test -p atlas-core -- --ignored --nocapture`.
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "needs flatpak and local Flathub metadata"]
    async fn live_system() {
        let backend = FlatpakBackend::new(FlatpakConfig {
            scope: FlatpakScope::System,
            remotes: vec!["flathub".into()],
        });
        assert!(backend.is_available().await);
        let start = std::time::Instant::now();
        let catalog = backend.catalog().await.unwrap();
        println!("catalog: {} apps in {:?}", catalog.len(), start.elapsed());
        let verified = catalog.iter().filter(|p| p.verified).count();
        println!("verified: {verified}");
        assert!(catalog.len() > 1000);
        let scan = backend.inventory().await.unwrap();
        for p in &scan.packages {
            println!("{} {:?} {:?}", p.id, p.state, p.icon);
        }
        println!("runtime updates: {:?}", scan.system.unwrap());
    }

    /// Permissions of an installed app and of one from Flathub:
    /// `cargo test -p atlas-core live_flatpak_permissions -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "needs flatpak, an installed app and network access"]
    async fn live_flatpak_permissions() {
        let backend = FlatpakBackend::new(FlatpakConfig::default());
        let installed = backend.installed().await.unwrap();
        let app = installed.first().expect("an installed Flatpak app");
        let local = backend.permissions(&app.id, true).await.unwrap();
        println!("{}: {local:#?}", app.id);
        let remote = backend
            .permissions("org.gnome.Calculator", false)
            .await
            .unwrap();
        println!("org.gnome.Calculator: {remote:#?}");
        assert!(remote.sandbox.is_sandboxed());
    }
}
