//! snapd REST API types and their mapping to the Atlas model.

use serde::Deserialize;
use serde_json::Value;

use crate::backends::{Progress, ProgressStage};
use crate::error::{AtlasError, Result};
use crate::model::{self, Icon, Package, PackageFormat, Screenshot};
use crate::operation::Operation;
use crate::permissions::SnapPlug;

/// Envelope around every snapd response.
#[derive(Debug, Deserialize)]
pub struct Envelope {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub result: Value,
    /// Change id of an asynchronous operation.
    #[serde(default)]
    pub change: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ApiError {
    message: String,
    kind: String,
    value: Value,
}

impl Envelope {
    /// Parses a response body; snapd error envelopes become errors.
    pub fn parse(body: &[u8]) -> Result<Self> {
        let envelope: Self = serde_json::from_slice(body).map_err(|e| AtlasError::Backend {
            format: PackageFormat::Snap,
            message: format!("invalid JSON from snapd: {e}"),
        })?;
        if envelope.kind != "error" {
            return Ok(envelope);
        }
        let err: ApiError = serde_json::from_value(envelope.result).unwrap_or_default();
        Err(if err.kind == "snap-not-found" {
            AtlasError::NotFound {
                format: PackageFormat::Snap,
                id: err.value.as_str().unwrap_or_default().to_owned(),
            }
        } else {
            let message = if err.message.is_empty() {
                "unknown snapd error".to_owned()
            } else {
                err.message
            };
            AtlasError::Backend {
                format: PackageFormat::Snap,
                message,
            }
        })
    }

    /// Deserializes the `result` field.
    pub fn result<T: for<'de> Deserialize<'de>>(self) -> Result<T> {
        serde_json::from_value(self.result).map_err(|e| AtlasError::Backend {
            format: PackageFormat::Snap,
            message: format!("unexpected snapd response: {e}"),
        })
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct Publisher {
    pub display_name: String,
    pub username: String,
    pub validation: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Media {
    #[serde(rename = "type")]
    pub kind: String,
    pub url: String,
}

impl Media {
    /// Whether this is a real screenshot. The store lists the banners it shows
    /// on snapcraft.io (`banner.png`, `banner-icon.png`) as screenshots too.
    fn is_screenshot(&self) -> bool {
        let file = self.url.rsplit('/').next().unwrap_or_default();
        self.kind == "screenshot"
            && self.url.starts_with("http")
            && !file.to_ascii_lowercase().starts_with("banner")
    }
}

/// `/v2/connections?snap=<name>`: interface connections involving a snap.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Connections {
    pub established: Vec<Connection>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct Connection {
    pub interface: String,
    pub plug: PlugRef,
    pub plug_attrs: PlugAttrs,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct PlugRef {
    pub snap: String,
}

/// Attributes of a plug; only the path lists of `system-files` and
/// `personal-files` are read. Other interfaces use the same keys for other
/// things (e.g. `"read": "all"`), which are ignored.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct PlugAttrs {
    read: Value,
    write: Value,
}

/// Strings of a JSON array; anything else is no path list.
fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

impl Connections {
    /// Connected plugs of `snap`; connections to slots it offers to other
    /// snaps grant it nothing.
    pub fn plugs_of(&self, snap: &str) -> Vec<SnapPlug> {
        self.established
            .iter()
            .filter(|c| c.plug.snap == snap)
            .map(|c| SnapPlug {
                interface: c.interface.clone(),
                read: strings(&c.plug_attrs.read),
                write: strings(&c.plug_attrs.write),
            })
            .collect()
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Category {
    pub name: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct AppInfo {
    pub desktop_file: Option<String>,
}

/// A snap as returned by `/v2/find` (store) or `/v2/snaps` (installed).
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct SnapInfo {
    pub name: String,
    pub title: String,
    pub summary: String,
    pub description: String,
    pub version: String,
    pub license: String,
    pub website: Option<String>,
    pub download_size: Option<u64>,
    #[serde(rename = "type")]
    pub snap_type: String,
    pub confinement: String,
    pub icon: String,
    pub publisher: Option<Publisher>,
    pub media: Vec<Media>,
    pub categories: Vec<Category>,
    pub apps: Vec<AppInfo>,
}

impl SnapInfo {
    /// Whether this is an application (not a base, kernel, gadget or snapd itself).
    pub fn is_app(&self) -> bool {
        self.snap_type == "app"
    }

    /// Whether the snap ships at least one desktop entry.
    pub fn has_desktop_entry(&self) -> bool {
        self.desktop_file().is_some()
    }

    /// Paths of the desktop entries the snap ships, in app order.
    pub fn desktop_files(&self) -> impl Iterator<Item = &str> {
        self.apps
            .iter()
            .filter_map(|app| app.desktop_file.as_deref())
            .filter(|f| !f.is_empty())
    }

    /// Path of the first desktop entry the snap ships.
    pub fn desktop_file(&self) -> Option<&str> {
        self.desktop_files().next()
    }

    pub fn is_classic(&self) -> bool {
        self.confinement == "classic"
    }

    pub fn into_package(self) -> Package {
        let name = if self.title.trim().is_empty() {
            self.name.clone()
        } else {
            self.title.clone()
        };
        // Installed snaps report a snapd-local icon path (`/v2/icons/...`); only URLs are usable.
        let icon = self
            .media
            .iter()
            .find(|m| m.kind == "icon" && !m.url.is_empty())
            .map(|m| m.url.clone())
            .or_else(|| self.icon.starts_with("http").then(|| self.icon.clone()))
            .map(Icon::Remote);

        let screenshots = self
            .media
            .iter()
            .filter(|m| m.is_screenshot())
            .take(model::MAX_SCREENSHOTS)
            .map(|m| Screenshot {
                url: m.url.clone(),
                caption: None,
                source: None,
            })
            .collect();

        let mut package = Package::new(PackageFormat::Snap, self.name, name);
        package.screenshots = screenshots;
        package.summary = self.summary;
        package.description = self.description.trim().to_owned();
        package.icon = icon;
        package.version = non_empty(self.version);
        if let Some(publisher) = self.publisher {
            package.verified = matches!(publisher.validation.as_str(), "verified" | "starred");
            package.developer = non_empty(publisher.display_name).or(non_empty(publisher.username));
        }
        package.license = non_empty(self.license);
        package.homepage = self.website.filter(|w| !w.is_empty());
        package.download_size = self.download_size;
        package.categories = self
            .categories
            .into_iter()
            .map(|c| c.name)
            .filter(|name| !name.is_empty() && name != "featured")
            .collect();
        package
    }
}

fn non_empty(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct TaskProgress {
    pub done: u64,
    pub total: u64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Task {
    pub kind: String,
    pub summary: String,
    pub status: String,
    pub progress: TaskProgress,
}

/// An asynchronous snapd operation (`/v2/changes/<id>`).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Change {
    pub id: String,
    /// e.g. `install-snap`, `refresh-snap`, `remove-snap`.
    pub kind: String,
    pub status: String,
    pub ready: bool,
    pub err: Option<String>,
    pub tasks: Vec<Task>,
    pub data: ChangeData,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ChangeData {
    #[serde(rename = "snap-names")]
    pub snap_names: Vec<String>,
}

impl Change {
    /// Error of a finished change, if it failed.
    pub fn error(&self) -> Option<AtlasError> {
        if !self.ready || self.status == "Done" {
            return None;
        }
        Some(AtlasError::Backend {
            format: PackageFormat::Snap,
            message: self
                .err
                .clone()
                .unwrap_or_else(|| format!("operation ended with status {}", self.status)),
        })
    }

    /// The Atlas operation this change performs, if it is one.
    pub fn operation(&self) -> Option<Operation> {
        match self.kind.as_str() {
            "install-snap" => Some(Operation::Install),
            "refresh-snap" => Some(Operation::Update),
            "remove-snap" => Some(Operation::Remove),
            _ => None,
        }
    }

    /// Whether this unfinished change works on the snap `name`.
    pub fn is_running_for(&self, name: &str) -> bool {
        !self.ready && self.data.snap_names.iter().any(|n| n == name)
    }

    /// Progress of the change. While a snap downloads, the fraction and byte
    /// counts are those of the download (it dominates the time); otherwise the
    /// fraction is the mean of the per-task fractions. The stage and message
    /// follow the running task (`Finishing` once the change is ready).
    pub fn progress(&self) -> Progress {
        let fractions: Vec<f32> = self
            .tasks
            .iter()
            .map(|t| match t.status.as_str() {
                "Done" | "Undone" | "Hold" => 1.0,
                _ if t.progress.total > 0 => {
                    (t.progress.done as f64 / t.progress.total as f64).clamp(0.0, 1.0) as f32
                }
                _ => 0.0,
            })
            .collect();
        let fraction =
            (!fractions.is_empty()).then(|| fractions.iter().sum::<f32>() / fractions.len() as f32);

        // Several tasks can run at once; a download is the one worth showing.
        let doing = || self.tasks.iter().filter(|t| t.status == "Doing");
        let download = doing().find(|t| t.kind == "download-snap");
        let current = download.or_else(|| doing().next());
        let stage = match current {
            _ if self.ready => ProgressStage::Finishing,
            Some(t) if t.kind == "download-snap" => ProgressStage::Downloading,
            Some(_) => ProgressStage::Installing,
            None => ProgressStage::Preparing,
        };
        let (fraction, bytes) = match download.map(|t| &t.progress) {
            Some(p) if !self.ready && p.total > 0 => (
                Some((p.done as f64 / p.total as f64).clamp(0.0, 1.0) as f32),
                Some((p.done.min(p.total), p.total)),
            ),
            _ => (fraction, None),
        };
        Progress {
            stage,
            fraction,
            bytes,
            message: current.map(|t| t.summary.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIND: &str = r#"{"type":"sync","status-code":200,"status":"OK","result":[{
        "id":"XKE","title":"Chromium","summary":"Web browser","description":"An open-source browser.\n",
        "download-size":200024064,"icon":"https://example.org/icon.png","name":"chromium",
        "publisher":{"id":"canonical","username":"canonical","display-name":"Canonical","validation":"verified"},
        "type":"app","version":"159.0","confinement":"strict","license":"Apache-2.0",
        "website":"https://chromium.org",
        "media":[{"type":"screenshot","url":"https://example.org/s.png"},{"type":"screenshot","url":"https://example.org/banner_x1.png"},{"type":"screenshot","url":"https://example.org/Banner-icon.png"},{"type":"icon","url":"https://example.org/256.png","width":256}],
        "categories":[{"name":"productivity","featured":true},{"name":"featured"}]
      },{"name":"core24","type":"base","version":"2026"}]}"#;

    fn find_result() -> Vec<SnapInfo> {
        Envelope::parse(FIND.as_bytes()).unwrap().result().unwrap()
    }

    #[test]
    fn maps_store_snap() {
        let snaps = find_result();
        assert!(snaps[0].is_app());
        assert!(!snaps[1].is_app());
        let package = find_result().into_iter().next().unwrap().into_package();
        assert_eq!(package.format, PackageFormat::Snap);
        assert_eq!(package.id, "chromium");
        assert_eq!(package.name, "Chromium");
        assert_eq!(package.description, "An open-source browser.");
        assert_eq!(
            package.icon,
            Some(Icon::Remote("https://example.org/256.png".into()))
        );
        assert_eq!(package.developer.as_deref(), Some("Canonical"));
        assert!(package.verified);
        assert_eq!(package.download_size, Some(200024064));
        assert_eq!(package.homepage.as_deref(), Some("https://chromium.org"));
        assert_eq!(package.categories, ["productivity"]);
        assert_eq!(
            package.screenshots,
            [Screenshot {
                url: "https://example.org/s.png".into(),
                caption: None,
                source: None,
            }]
        );
    }

    #[test]
    fn installed_snap_without_title_or_icon_url() {
        let info: SnapInfo = serde_json::from_str(
            r#"{"name":"spotify","title":"","icon":"/v2/icons/spotify/icon","type":"app",
                "apps":[{"name":"spotify","desktop-file":"/var/lib/snapd/desktop/applications/spotify_spotify.desktop"}]}"#,
        )
        .unwrap();
        assert!(info.has_desktop_entry());
        let package = info.into_package();
        assert_eq!(package.name, "spotify");
        assert_eq!(package.icon, None);
        assert!(!package.verified);
    }

    #[test]
    fn service_without_desktop_entry() {
        let info: SnapInfo = serde_json::from_str(
            r#"{"name":"tailscale","type":"app","apps":[{"name":"tailscaled"}]}"#,
        )
        .unwrap();
        assert!(!info.has_desktop_entry());
    }

    #[test]
    fn connections_list_own_plugs_only() {
        let body = br#"{"type":"sync","status-code":200,"result":{"established":[
            {"slot":{"snap":"snapd","slot":"home"},"plug":{"snap":"cups","plug":"home"},"interface":"home"},
            {"slot":{"snap":"snapd","slot":"system-files"},"plug":{"snap":"cups","plug":"etc-cups"},
             "interface":"system-files","plug-attrs":{"read":["/etc/cups"]}},
            {"slot":{"snap":"snapd","slot":"x"},"plug":{"snap":"cups","plug":"x"},"interface":"x","plug-attrs":{"read":"all"}},
            {"slot":{"snap":"cups","slot":"cups"},"plug":{"snap":"office","plug":"cups"},"interface":"cups"}
        ]}}"#;
        let connections: Connections = Envelope::parse(body).unwrap().result().unwrap();
        let plugs = connections.plugs_of("cups");
        assert_eq!(plugs.len(), 3);
        assert_eq!(plugs[0].interface, "home");
        assert_eq!(plugs[1].read, ["/etc/cups"]);
        assert!(plugs[2].read.is_empty());
    }

    #[test]
    fn error_envelopes() {
        let not_found = br#"{"type":"error","status-code":404,"result":{"message":"snap not found","kind":"snap-not-found","value":"nope"}}"#;
        assert!(matches!(
            Envelope::parse(not_found),
            Err(AtlasError::NotFound { id, .. }) if id == "nope"
        ));
        let denied = br#"{"type":"error","status-code":401,"result":{"message":"access denied","kind":"login-required"}}"#;
        assert!(matches!(
            Envelope::parse(denied),
            Err(AtlasError::Backend { message, .. }) if message == "access denied"
        ));
        assert!(Envelope::parse(b"not json").is_err());
    }

    #[test]
    fn async_envelope_has_change_id() {
        let body = br#"{"type":"async","status-code":202,"status":"Accepted","result":null,"change":"42"}"#;
        assert_eq!(Envelope::parse(body).unwrap().change.as_deref(), Some("42"));
    }

    #[test]
    fn change_progress() {
        let change: Change = serde_json::from_str(
            r#"{"id":"42","status":"Doing","ready":false,"tasks":[
                {"kind":"prerequisites","summary":"Ensure prerequisites","status":"Done","progress":{"done":1,"total":1}},
                {"kind":"download-snap","summary":"Download snap \"x\"","status":"Doing","progress":{"done":50,"total":100}},
                {"kind":"mount-snap","summary":"Mount snap","status":"Do","progress":{"done":0,"total":1}},
                {"kind":"link-snap","summary":"Make snap available","status":"Do","progress":{"done":0,"total":1}}
            ]}"#,
        )
        .unwrap();
        let p = change.progress();
        assert_eq!(p.stage, ProgressStage::Downloading);
        assert_eq!(p.fraction, Some(0.5));
        assert_eq!(p.bytes, Some((50, 100)));
        assert_eq!(p.message.as_deref(), Some("Download snap \"x\""));
        assert!(change.error().is_none());
    }

    #[test]
    fn change_progress_after_download() {
        let change: Change = serde_json::from_str(
            r#"{"id":"42","kind":"install-snap","status":"Doing","ready":false,
                "data":{"snap-names":["x"]},"tasks":[
                {"kind":"security-backend","summary":"Side effects","status":"Doing"},
                {"kind":"download-snap","summary":"Download","status":"Done","progress":{"done":100,"total":100}},
                {"kind":"mount-snap","summary":"Mount snap","status":"Doing","progress":{"done":0,"total":1}},
                {"kind":"link-snap","summary":"Make snap available","status":"Do"}
            ]}"#,
        )
        .unwrap();
        let p = change.progress();
        assert_eq!(p.stage, ProgressStage::Installing);
        assert_eq!(p.fraction, Some(0.25));
        assert_eq!(p.bytes, None);
        assert_eq!(p.message.as_deref(), Some("Side effects"));
        assert_eq!(change.operation(), Some(Operation::Install));
        assert!(change.is_running_for("x") && !change.is_running_for("y"));
    }

    #[test]
    fn change_errors() {
        let failed: Change = serde_json::from_str(
            r#"{"id":"1","status":"Error","ready":true,"err":"cannot install: no space"}"#,
        )
        .unwrap();
        assert!(matches!(
            failed.error(),
            Some(AtlasError::Backend { message, .. }) if message.contains("no space")
        ));
        let done: Change =
            serde_json::from_str(r#"{"id":"1","status":"Done","ready":true}"#).unwrap();
        assert!(done.error().is_none());
    }
}
