//! Snap backend, talking to snapd's REST API over its Unix socket (see ADR-007).
//!
//! The Snap Store has no downloadable catalog: [`Backend::catalog`] merges the
//! store sections (~1500 apps) and [`SnapBackend::search`] queries the whole store.

pub mod api;
pub mod http;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use tokio::task::JoinSet;

use crate::backends::local::{self, LocalApp};
use crate::backends::{Backend, ProgressTx};
use crate::config::SnapConfig;
use crate::error::{AtlasError, Result};
use crate::model::{Icon, InstallState, Package, PackageFormat};
use crate::operation::Operation;
use crate::permissions::{self, Permissions};

use api::{Change, Envelope, SnapInfo};

/// Default snapd socket.
pub const SNAPD_SOCKET: &str = "/run/snapd.socket";

/// Where snapd mounts installed snaps.
const SNAP_DIR: &str = "/snap";
/// The same on systems without a `/snap` directory (Fedora).
const SNAP_DIR_ALT: &str = "/var/lib/snapd/snap";

/// Store section of the snaps picked by the Snap Store editors.
const FEATURED_SECTION: &str = "featured";

/// How often a running change is polled.
const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Backend for Snap packages.
#[derive(Debug, Clone)]
pub struct SnapBackend {
    config: SnapConfig,
    socket: PathBuf,
    /// Mount directory of installed snaps.
    snap_dir: PathBuf,
}

impl SnapBackend {
    pub fn new(config: SnapConfig) -> Self {
        Self::with_socket(config, SNAPD_SOCKET)
    }

    /// Whether snapd is installed. Blocking, but only checks one path.
    pub fn is_present() -> bool {
        Path::new(SNAPD_SOCKET).exists()
    }

    /// Creates a backend talking to a custom snapd socket.
    pub fn with_socket(config: SnapConfig, socket: impl Into<PathBuf>) -> Self {
        Self {
            config,
            socket: socket.into(),
            snap_dir: snap_dir(Path::new(SNAP_DIR), Path::new(SNAP_DIR_ALT)),
        }
    }

    /// Uses `dir` instead of `/snap` to find installed snaps' files.
    pub fn with_snap_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.snap_dir = dir.into();
        self
    }

    /// Searches the whole Snap Store. Only applications are returned.
    pub async fn search(&self, query: &str) -> Result<Vec<Package>> {
        let path = format!("/v2/find?q={}", http::encode_query(query));
        match get_snaps(&self.socket, &path).await {
            Ok(snaps) => Ok(to_packages(snaps)),
            // snapd answers "not found" when nothing matches.
            Err(AtlasError::NotFound { .. }) => Ok(Vec::new()),
            Err(err) => Err(err),
        }
    }

    async fn get(&self, path: &str) -> Result<Envelope> {
        get(&self.socket, path).await
    }

    /// Store information about one snap.
    async fn store_info(&self, name: &str) -> Result<SnapInfo> {
        let path = format!("/v2/find?name={}", http::encode_query(name));
        get_snaps(&self.socket, &path)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| not_found(name))
    }

    /// Unfinished changes, oldest first.
    async fn running_changes(&self) -> Result<Vec<Change>> {
        let changes: Vec<Change> = self.get("/v2/changes?select=in-progress").await?.result()?;
        Ok(changes.into_iter().filter(|c| !c.ready).collect())
    }

    /// Starts `operation` on a snap and waits for it. A change already running
    /// for the snap (e.g. started before Atlas was restarted) is waited for
    /// first; if it is the same operation, its outcome is the result.
    async fn act(
        &self,
        name: &str,
        operation: Operation,
        body: serde_json::Value,
        progress: Option<&ProgressTx>,
    ) -> Result<()> {
        validate_name(name)?;
        let running = self
            .running_changes()
            .await?
            .into_iter()
            .find(|c| c.is_running_for(name));
        if let Some(change) = running {
            let result = self.wait(&change.id, progress).await;
            if change.operation() == Some(operation) {
                return result;
            }
        }
        let body = body.to_string();
        let response = http::request(
            &self.socket,
            "POST",
            &format!("/v2/snaps/{name}"),
            Some(body.as_bytes()),
            true,
        )
        .await?;
        let envelope = Envelope::parse(&response.body).map_err(|e| with_id(e, name))?;
        let change = envelope.change.ok_or_else(|| AtlasError::Backend {
            format: PackageFormat::Snap,
            message: "snapd did not return a change id".into(),
        })?;
        self.wait(&change, progress).await
    }

    /// Polls a change until it is ready, reporting progress.
    async fn wait(&self, id: &str, progress: Option<&ProgressTx>) -> Result<()> {
        loop {
            let change: Change = self.get(&format!("/v2/changes/{id}")).await?.result()?;
            if let Some(tx) = progress {
                // A closed receiver only means nobody is watching.
                let _ = tx.send(change.progress());
            }
            if change.ready {
                return change.error().map_or(Ok(()), Err);
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }
}

impl SnapBackend {
    /// Installed apps, marked with the updates in `refresh`.
    fn scan(&self, snaps: Vec<SnapInfo>, refresh: Result<Vec<SnapInfo>>) -> super::Inventory {
        let mut updates: HashMap<_, _> = refresh
            .as_ref()
            .into_iter()
            .flatten()
            .map(|s| (s.name.clone(), s.version.clone()))
            .collect();
        let packages = snaps
            .into_iter()
            .filter(|s| s.is_app() && s.has_desktop_entry())
            .map(|s| {
                let available = updates.remove(&s.name);
                let desktop = s.desktop_file().map(PathBuf::from);
                let mut package = s.into_package();
                if package.icon.is_none() {
                    // Not from the store (`snap install --dangerous`): no icon URL.
                    package.icon = local_icon(&self.snap_dir, &package.id, desktop.as_deref());
                }
                let installed = package.version.clone();
                package.state = match available {
                    Some(available) => InstallState::UpdateAvailable {
                        installed,
                        available: Some(available).filter(|v| !v.is_empty()),
                    },
                    None => InstallState::Installed { version: installed },
                };
                package
            })
            .collect();
        let system = refresh.map(|_| {
            let mut list: Vec<_> = updates
                .into_iter()
                .map(|(id, version)| crate::model::SystemUpdate {
                    update_id: id.clone(),
                    id,
                    version: Some(version),
                    branch: String::new(),
                    packages: vec![],
                })
                .collect();
            list.sort_by(|a, b| a.id.cmp(&b.id));
            list
        });
        super::Inventory { packages, system }
    }
}

#[async_trait]
impl Backend for SnapBackend {
    fn format(&self) -> PackageFormat {
        PackageFormat::Snap
    }

    async fn is_available(&self) -> bool {
        self.get("/v2/system-info").await.is_ok()
    }

    /// Union of all store sections. Sections that fail are skipped unless all fail.
    async fn catalog(&self) -> Result<Vec<Package>> {
        let sections: Vec<String> = self.get("/v2/sections").await?.result()?;
        let mut tasks = JoinSet::new();
        for (index, section) in sections.iter().enumerate() {
            let socket = self.socket.clone();
            let path = format!("/v2/find?section={}", http::encode_query(section));
            tasks.spawn(async move { (index, get_snaps(&socket, &path).await) });
        }

        let mut results: Vec<Option<Vec<SnapInfo>>> = (0..sections.len()).map(|_| None).collect();
        let mut first_error = None;
        while let Some(joined) = tasks.join_next().await {
            let (index, result) = joined.map_err(|e| AtlasError::Backend {
                format: PackageFormat::Snap,
                message: format!("section request task failed: {e}"),
            })?;
            match result {
                Ok(snaps) => results[index] = Some(snaps),
                Err(err) => {
                    first_error.get_or_insert(err);
                }
            }
        }
        if results.iter().all(Option::is_none) {
            if let Some(err) = first_error {
                return Err(err);
            }
        }

        let featured: HashSet<String> = sections
            .iter()
            .position(|s| s == FEATURED_SECTION)
            .and_then(|i| results[i].as_ref())
            .map(|snaps| snaps.iter().map(|s| s.name.clone()).collect())
            .unwrap_or_default();
        // Sections list popular snaps first; the editors' section does not.
        let mut ranks: HashMap<String, u32> = HashMap::new();
        for (section, snaps) in sections.iter().zip(&results) {
            if section == FEATURED_SECTION {
                continue;
            }
            for (position, snap) in snaps.iter().flatten().enumerate() {
                let position = u32::try_from(position).unwrap_or(u32::MAX);
                ranks
                    .entry(snap.name.clone())
                    .and_modify(|r| *r = (*r).min(position))
                    .or_insert(position);
            }
        }
        // Keep section order so the result is deterministic.
        let mut packages = to_packages(results.into_iter().flatten().flatten());
        for package in &mut packages {
            package.featured = featured.contains(&package.id);
            package.store_rank = ranks.get(&package.id).copied();
        }
        Ok(packages)
    }

    /// Installed snaps that provide a desktop entry (runtimes, bases and
    /// services are hidden).
    async fn installed_local(&self) -> Result<Vec<Package>> {
        let snaps: Vec<SnapInfo> = self.get("/v2/snaps").await?.result()?;
        Ok(self.scan(snaps, Ok(Vec::new())).packages)
    }

    async fn inventory(&self) -> Result<super::Inventory> {
        let snaps: Vec<SnapInfo> = self.get("/v2/snaps").await?.result()?;
        // Needs the store; installed apps are still worth showing offline.
        let refresh = get_snaps(&self.socket, "/v2/find?select=refresh").await;
        Ok(self.scan(snaps, refresh))
    }

    async fn install(&self, id: &str, progress: ProgressTx) -> Result<()> {
        validate_name(id)?;
        let classic = self.store_info(id).await?.is_classic();
        let body = json!({
            "action": "install",
            "channel": self.config.channel.as_str(),
            "classic": classic,
        });
        self.act(id, Operation::Install, body, Some(&progress))
            .await
    }

    async fn remove(&self, id: &str) -> Result<()> {
        self.act(id, Operation::Remove, json!({ "action": "remove" }), None)
            .await
    }

    async fn update(&self, id: &str, progress: ProgressTx) -> Result<()> {
        let body = json!({ "action": "refresh" });
        self.act(id, Operation::Update, body, Some(&progress)).await
    }

    /// The first desktop entry of the installed snap shown in app menus
    /// (snapd lists them per app; helper apps are often hidden).
    async fn launcher(&self, id: &str) -> Option<PathBuf> {
        validate_name(id).ok()?;
        let snap: SnapInfo = self
            .get(&format!("/v2/snaps/{id}"))
            .await
            .ok()?
            .result()
            .ok()?;
        let entries: Vec<PathBuf> = snap.desktop_files().map(PathBuf::from).collect();
        tokio::task::spawn_blocking(move || {
            entries.into_iter().find(|path| local::is_launchable(path))
        })
        .await
        .ok()
        .flatten()
    }

    /// Installed: confinement and the interfaces connected to the snap's
    /// plugs. Otherwise only the store's confinement is known.
    async fn permissions(&self, id: &str, installed: bool) -> Result<Permissions> {
        validate_name(id)?;
        if !installed {
            // snapd does not tell the plugs of a snap it has not installed;
            // the store's copy of its `snap.yaml` does.
            return match store_snap_yaml(id).await {
                Ok((confinement, yaml)) => {
                    let plugs = permissions::snap_yaml_plugs(&yaml);
                    Ok(permissions::from_snap(&confinement, Some(&plugs)))
                }
                Err(e) => {
                    eprintln!("atlas: reading {id} from the Snap Store: {e}");
                    let snap = self.store_info(id).await?;
                    Ok(permissions::from_snap(&snap.confinement, None))
                }
            };
        }
        let snap: SnapInfo = self.get(&format!("/v2/snaps/{id}")).await?.result()?;
        let connections: api::Connections = self
            .get(&format!("/v2/connections?snap={}", http::encode_query(id)))
            .await?
            .result()?;
        let plugs = connections.plugs_of(id);
        Ok(permissions::from_snap(&snap.confinement, Some(&plugs)))
    }

    async fn pending(&self) -> Result<Vec<(String, Operation)>> {
        Ok(self
            .running_changes()
            .await?
            .into_iter()
            .filter_map(|c| match (c.operation(), c.data.snap_names.as_slice()) {
                (Some(op), [name]) => Some((name.clone(), op)),
                _ => None,
            })
            .collect())
    }

    /// Aborts the snap's running change; snapd undoes what it did and the
    /// change ends, which [`SnapBackend::act`] is waiting for. Without a
    /// change yet, dropping the operation stops it before one starts.
    async fn cancel(&self, id: &str) -> Result<bool> {
        validate_name(id)?;
        let Some(change) = self
            .running_changes()
            .await?
            .into_iter()
            .find(|c| c.is_running_for(id))
        else {
            return Ok(false);
        };
        let body = json!({ "action": "abort" }).to_string();
        let response = http::request(
            &self.socket,
            "POST",
            &format!("/v2/changes/{}", change.id),
            Some(body.as_bytes()),
            true,
        )
        .await?;
        Envelope::parse(&response.body)?;
        Ok(true)
    }
}

/// Snap Store API that serves a snap's `snap.yaml`.
const STORE_INFO_URL: &str = "https://api.snapcraft.io/v2/snaps/info/";
/// Time limit for one store request.
const STORE_TIMEOUT: Duration = Duration::from_secs(10);
/// Largest store answer read.
const STORE_MAX_SIZE: u64 = 16 * 1024 * 1024;

/// Confinement and `snap.yaml` of the stable release of `name` for this
/// computer's architecture, from the Snap Store.
async fn store_snap_yaml(name: &str) -> Result<(String, String)> {
    #[derive(serde::Deserialize)]
    struct Info {
        #[serde(rename = "channel-map")]
        channel_map: Vec<Release>,
    }
    #[derive(serde::Deserialize)]
    struct Release {
        channel: Channel,
        #[serde(default)]
        confinement: String,
        #[serde(default, rename = "snap-yaml")]
        snap_yaml: String,
    }
    #[derive(serde::Deserialize)]
    struct Channel {
        #[serde(default)]
        name: String,
        #[serde(default)]
        track: String,
    }

    let network = |e: reqwest::Error| AtlasError::Network(format!("Snap Store: {e}"));
    let client = crate::net::client_builder()
        .timeout(STORE_TIMEOUT)
        .build()
        .map_err(network)?;
    let url = format!(
        "{STORE_INFO_URL}{}?fields=confinement,snap-yaml&architecture={}",
        http::encode_query(name),
        snap_arch()
    );
    let response = client
        .get(url)
        .header("Snap-Device-Series", "16")
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(network)?;
    let body = crate::net::read_body(response, STORE_MAX_SIZE).await?;
    let info: Info = serde_json::from_slice(&body)
        .map_err(|e| AtlasError::Network(format!("Snap Store: unexpected answer: {e}")))?;
    let pick = |release: &&Release| release.channel.name == "stable";
    let release = info
        .channel_map
        .iter()
        .filter(pick)
        .find(|r| r.channel.track == "latest")
        .or_else(|| info.channel_map.iter().find(pick))
        .or_else(|| info.channel_map.first())
        .ok_or_else(|| not_found(name))?;
    Ok((release.confinement.clone(), release.snap_yaml.clone()))
}

/// The Snap Store's name for this computer's architecture.
fn snap_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "arm" => "armhf",
        "x86" => "i386",
        "powerpc64" => "ppc64el",
        other => other,
    }
}

async fn get(socket: &std::path::Path, path: &str) -> Result<Envelope> {
    let response = http::request(socket, "GET", path, None, false).await?;
    Envelope::parse(&response.body)
}

async fn get_snaps(socket: &std::path::Path, path: &str) -> Result<Vec<SnapInfo>> {
    get(socket, path).await?.result()
}

/// `usual` unless only `other` exists.
fn snap_dir(usual: &Path, other: &Path) -> PathBuf {
    if !usual.is_dir() && other.is_dir() {
        other.to_owned()
    } else {
        usual.to_owned()
    }
}

/// Icon of an installed snap from its own files: the desktop entry's `Icon=`
/// (snapd rewrites it to an absolute path), else `meta/gui/icon.{svg,png}`.
fn local_icon(snap_dir: &Path, name: &str, desktop: Option<&Path>) -> Option<Icon> {
    desktop
        .and_then(|path| LocalApp::from_desktop(path, Path::new("/")))
        .and_then(|app| app.icon)
        .or_else(|| {
            let gui = snap_dir.join(name).join("current/meta/gui");
            ["icon.svg", "icon.png"]
                .iter()
                .map(|file| gui.join(file))
                .find(|path| path.is_file())
                .map(Icon::Local)
        })
}

/// Keeps applications only, first occurrence of each name wins.
fn to_packages(snaps: impl IntoIterator<Item = SnapInfo>) -> Vec<Package> {
    let mut seen = HashSet::new();
    snaps
        .into_iter()
        .filter(|s| s.is_app() && seen.insert(s.name.clone()))
        .map(SnapInfo::into_package)
        .collect()
}

fn not_found(name: &str) -> AtlasError {
    AtlasError::NotFound {
        format: PackageFormat::Snap,
        id: name.to_owned(),
    }
}

/// Fills in the id when snapd's not-found error does not name the snap.
fn with_id(err: AtlasError, name: &str) -> AtlasError {
    match err {
        AtlasError::NotFound { id, .. } if id.is_empty() => not_found(name),
        other => other,
    }
}

/// Snap names are lowercase letters, digits and dashes; anything else cannot
/// exist and must not reach the request path.
fn validate_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.len() <= 40
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if valid { Ok(()) } else { Err(not_found(name)) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::ProgressStage;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    #[test]
    fn name_validation() {
        assert!(validate_name("signal-desktop").is_ok());
        assert!(validate_name("firefox2").is_ok());
        assert!(validate_name("").is_err());
        assert!(validate_name("../v2/logout").is_err());
        assert!(validate_name("Firefox").is_err());
    }

    #[test]
    fn duplicates_and_non_apps_are_dropped() {
        let info = |name: &str, kind: &str| SnapInfo {
            name: name.into(),
            snap_type: kind.into(),
            ..SnapInfo::default()
        };
        let packages = to_packages([info("a", "app"), info("core", "base"), info("a", "app")]);
        assert_eq!(packages.len(), 1);
    }

    /// Serves canned responses, one per connection, keyed by request path.
    async fn fake_snapd(
        dir: &std::path::Path,
        routes: Vec<(&'static str, &'static str)>,
    ) -> PathBuf {
        let socket = dir.join("snapd.socket");
        let listener = UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap();
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let path = request
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_owned();
                let body = routes
                    .iter()
                    .find(|(route, _)| path == *route)
                    .map(|(_, body)| *body)
                    .unwrap_or(r#"{"type":"error","result":{"message":"no route"}}"#);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        socket
    }

    #[tokio::test(flavor = "current_thread")]
    async fn catalog_merges_sections() {
        let dir = tempfile::tempdir().unwrap();
        let socket = fake_snapd(
            dir.path(),
            vec![
                ("/v2/sections", r#"{"type":"sync","result":["games","utilities","broken"]}"#),
                (
                    "/v2/find?section=games",
                    r#"{"type":"sync","result":[{"name":"chess","type":"app"},{"name":"tool","type":"app"}]}"#,
                ),
                (
                    "/v2/find?section=utilities",
                    r#"{"type":"sync","result":[{"name":"tool","type":"app"},{"name":"core22","type":"base"}]}"#,
                ),
            ],
        )
        .await;
        let backend = SnapBackend::with_socket(SnapConfig::default(), socket);
        let ids: Vec<_> = backend
            .catalog()
            .await
            .unwrap()
            .into_iter()
            .map(|p| p.id)
            .collect();
        assert_eq!(ids, ["chess", "tool"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn catalog_marks_featured_snaps() {
        let dir = tempfile::tempdir().unwrap();
        let socket = fake_snapd(
            dir.path(),
            vec![
                ("/v2/sections", r#"{"type":"sync","result":["featured","games"]}"#),
                (
                    "/v2/find?section=featured",
                    r#"{"type":"sync","result":[{"name":"tool","type":"app"}]}"#,
                ),
                (
                    "/v2/find?section=games",
                    r#"{"type":"sync","result":[{"name":"chess","type":"app"},{"name":"tool","type":"app"}]}"#,
                ),
            ],
        )
        .await;
        let backend = SnapBackend::with_socket(SnapConfig::default(), socket);
        let featured: Vec<_> = backend
            .catalog()
            .await
            .unwrap()
            .into_iter()
            .map(|p| (p.id, p.featured, p.store_rank))
            .collect();
        // The featured section gives no rank.
        assert_eq!(
            featured,
            [
                ("tool".to_owned(), true, Some(1)),
                ("chess".to_owned(), false, Some(0))
            ]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn inventory_keeps_snap_bases_out_of_the_app_list() {
        let dir = tempfile::tempdir().unwrap();
        let socket = fake_snapd(
            dir.path(),
            vec![
                (
                    "/v2/snaps",
                    r#"{"type":"sync","result":[
                        {"name":"zed","type":"app","version":"1.0","apps":[{"desktop-file":"/x/zed.desktop"}]},
                        {"name":"spotify","type":"app","version":"2.0","apps":[{"desktop-file":"/x/spotify.desktop"}]},
                        {"name":"mesa-2404","type":"app","version":"25","apps":[{"name":"x"}]},
                        {"name":"core24","type":"base","version":"1"}]}"#,
                ),
                (
                    "/v2/find?select=refresh",
                    r#"{"type":"sync","result":[{"name":"zed","type":"app","version":"1.1"},{"name":"core24","type":"base","version":"2"}]}"#,
                ),
            ],
        )
        .await;
        let backend = SnapBackend::with_socket(SnapConfig::default(), socket);
        let scan = backend.inventory().await.unwrap();
        let components = scan.system.unwrap();
        assert_eq!(components.len(), 1);
        assert_eq!(components[0].update_id, "core24");
        let installed = scan.packages;
        assert_eq!(installed.len(), 2);
        assert_eq!(
            installed[0].state,
            InstallState::UpdateAvailable {
                installed: Some("1.0".into()),
                available: Some("1.1".into())
            }
        );
        assert_eq!(
            installed[1].state,
            InstallState::Installed {
                version: Some("2.0".into())
            }
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sideloaded_snaps_take_icons_from_their_files() {
        let dir = tempfile::tempdir().unwrap();
        let icon = dir.path().join("wardix-icon.svg");
        std::fs::write(&icon, "<svg/>").unwrap();
        let desktop = dir.path().join("wardix.desktop");
        std::fs::write(
            &desktop,
            format!("[Desktop Entry]\nName=Wardix\nIcon={}\n", icon.display()),
        )
        .unwrap();
        let bare = dir.path().join("bare.desktop");
        std::fs::write(&bare, "[Desktop Entry]\nName=Bare\n").unwrap();
        let gui = dir.path().join("snap/bare/current/meta/gui");
        std::fs::create_dir_all(&gui).unwrap();
        std::fs::write(gui.join("icon.png"), "").unwrap();

        let snaps = format!(
            r#"{{"type":"sync","result":[
                {{"name":"wardix","type":"app","icon":"/v2/icons/wardix/icon",
                  "apps":[{{"name":"daemon"}},{{"desktop-file":"{}"}}]}},
                {{"name":"bare","type":"app","apps":[{{"desktop-file":"{}"}}]}}]}}"#,
            desktop.display(),
            bare.display()
        );
        let snaps: &'static str = Box::leak(snaps.into_boxed_str());
        let socket = fake_snapd(dir.path(), vec![("/v2/snaps", snaps)]).await;
        let backend = SnapBackend::with_socket(SnapConfig::default(), socket)
            .with_snap_dir(dir.path().join("snap"));
        let scan = backend.inventory().await.unwrap();
        assert!(
            scan.system.is_err(),
            "missing refresh route must be reported"
        );
        let installed = scan.packages;
        assert_eq!(installed[0].icon, Some(Icon::Local(icon)));
        assert_eq!(installed[1].icon, Some(Icon::Local(gui.join("icon.png"))));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn launcher_skips_hidden_app_entries() {
        let dir = tempfile::tempdir().unwrap();
        let hidden = dir.path().join("fw_helper.desktop");
        let shown = dir.path().join("fw_fw.desktop");
        std::fs::write(
            &hidden,
            "[Desktop Entry]\nName=Fw\nExec=false\nNoDisplay=true\n",
        )
        .unwrap();
        std::fs::write(&shown, "[Desktop Entry]\nName=Fw\nExec=/snap/bin/fw\n").unwrap();
        let snap = format!(
            r#"{{"type":"sync","result":{{"name":"fw","type":"app",
              "apps":[{{"name":"notifier"}},{{"desktop-file":"{}"}},{{"desktop-file":"{}"}}]}}}}"#,
            hidden.display(),
            shown.display()
        );
        let snap: &'static str = Box::leak(snap.into_boxed_str());
        let socket = fake_snapd(dir.path(), vec![("/v2/snaps/fw", snap)]).await;
        let backend = SnapBackend::with_socket(SnapConfig::default(), socket);
        assert_eq!(backend.launcher("fw").await, Some(shown));
        assert_eq!(backend.launcher("other").await, None);
        assert_eq!(backend.launcher("../v2/logout").await, None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn install_waits_for_change() {
        let dir = tempfile::tempdir().unwrap();
        let socket = fake_snapd(
            dir.path(),
            vec![
                (
                    "/v2/find?name=hello",
                    r#"{"type":"sync","result":[{"name":"hello","type":"app","confinement":"classic"}]}"#,
                ),
                ("/v2/changes?select=in-progress", r#"{"type":"sync","result":[]}"#),
                ("/v2/snaps/hello", r#"{"type":"async","result":null,"change":"7"}"#),
                (
                    "/v2/changes/7",
                    r#"{"type":"sync","result":{"id":"7","status":"Done","ready":true,
                        "tasks":[{"kind":"download-snap","status":"Done","progress":{"done":10,"total":10}}]}}"#,
                ),
            ],
        )
        .await;
        let backend = SnapBackend::with_socket(SnapConfig::default(), socket);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        backend.install("hello", tx).await.unwrap();
        let last = rx.recv().await.unwrap();
        assert_eq!(last.fraction, Some(1.0));
        assert_eq!(last.stage, ProgressStage::Finishing);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn install_attaches_to_running_change() {
        let dir = tempfile::tempdir().unwrap();
        // No `/v2/snaps/hello` route: posting a new change would fail.
        let socket = fake_snapd(
            dir.path(),
            vec![
                (
                    "/v2/find?name=hello",
                    r#"{"type":"sync","result":[{"name":"hello","type":"app","confinement":"strict"}]}"#,
                ),
                (
                    "/v2/changes?select=in-progress",
                    r#"{"type":"sync","result":[
                        {"id":"8","kind":"install-snap","ready":false,"data":{"snap-names":["hello"]}},
                        {"id":"9","kind":"remove-snap","ready":false,"data":{"snap-names":["other","more"]}}]}"#,
                ),
                (
                    "/v2/changes/8",
                    r#"{"type":"sync","result":{"id":"8","kind":"install-snap","status":"Done","ready":true}}"#,
                ),
            ],
        )
        .await;
        let backend = SnapBackend::with_socket(SnapConfig::default(), socket);
        assert_eq!(
            backend.pending().await.unwrap(),
            [("hello".to_owned(), Operation::Install)]
        );
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        backend.install("hello", tx).await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancel_aborts_the_running_change() {
        let dir = tempfile::tempdir().unwrap();
        let socket = fake_snapd(
            dir.path(),
            vec![
                (
                    "/v2/changes?select=in-progress",
                    r#"{"type":"sync","result":[
                        {"id":"8","kind":"install-snap","ready":false,"data":{"snap-names":["hello"]}}]}"#,
                ),
                (
                    "/v2/changes/8",
                    r#"{"type":"sync","result":{"id":"8","kind":"install-snap","status":"Doing","ready":false}}"#,
                ),
            ],
        )
        .await;
        let backend = SnapBackend::with_socket(SnapConfig::default(), socket);
        assert!(
            backend.cancel("hello").await.unwrap(),
            "abort sent, keep waiting"
        );
        // No change for this snap yet: dropping the operation stops it.
        assert!(!backend.cancel("other").await.unwrap());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn missing_socket_means_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let backend = SnapBackend::with_socket(SnapConfig::default(), dir.path().join("none"));
        assert!(!backend.is_available().await);
        assert!(matches!(
            backend.installed().await,
            Err(AtlasError::BackendUnavailable(PackageFormat::Snap))
        ));
    }

    /// Talks to the real snapd. Run with
    /// `cargo test -p atlas-core -- --ignored --nocapture`.
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "needs snapd and network access"]
    async fn live_snapd() {
        let backend = SnapBackend::new(SnapConfig::default());
        assert!(backend.is_available().await);
        let start = std::time::Instant::now();
        let catalog = backend.catalog().await.unwrap();
        println!(
            "snap catalog: {} apps in {:?}",
            catalog.len(),
            start.elapsed()
        );
        assert!(catalog.len() > 500);
        let found = backend.search("obsidian").await.unwrap();
        println!(
            "search 'obsidian': {:?}",
            found.iter().map(|p| &p.id).take(5).collect::<Vec<_>>()
        );
        assert!(
            backend
                .search("zzzqqqxxx-nothing")
                .await
                .unwrap()
                .is_empty()
        );
        for p in backend.installed().await.unwrap() {
            println!("{} {:?} {:?}", p.id, p.state, p.icon);
        }
    }

    /// Permissions of every installed app snap and of a store snap:
    /// `cargo test -p atlas-core live_snap_permissions -- --ignored --nocapture`.
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "needs snapd and network access"]
    async fn live_snap_permissions() {
        let backend = SnapBackend::new(SnapConfig::default());
        for snap in backend.installed().await.unwrap() {
            let p = backend.permissions(&snap.id, true).await.unwrap();
            println!("{}: {:?} {:?}", snap.id, p.sandbox, p.items);
        }
        for name in ["code", "signal-desktop", "vlc", "thunderbird"] {
            let store = backend.permissions(name, false).await.unwrap();
            println!("{name} (store): {:?} {:?}", store.sandbox, store.groups());
        }
    }

    #[test]
    fn snap_directory_without_the_usual_one() {
        let dir = tempfile::tempdir().unwrap();
        let (usual, other) = (dir.path().join("snap"), dir.path().join("var"));
        assert_eq!(snap_dir(&usual, &other), usual);
        std::fs::create_dir(&other).unwrap();
        assert_eq!(snap_dir(&usual, &other), other);
        std::fs::create_dir(&usual).unwrap();
        assert_eq!(snap_dir(&usual, &other), usual);
    }
}
