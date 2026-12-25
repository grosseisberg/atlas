//! Record of AppImages integrated by Atlas
//! (`$XDG_DATA_HOME/atlas/appimage/installed.json`).

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::desktop::LaunchOptions;
use crate::error::{AtlasError, Result};

/// One integrated AppImage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledApp {
    pub name: String,
    /// Summary from the desktop entry.
    #[serde(default)]
    pub summary: String,
    /// `X-AppImage-Version` from the desktop entry, if present.
    #[serde(default)]
    pub version: Option<String>,
    /// Raw `.upd_info` string, if the AppImage carries one.
    #[serde(default)]
    pub update_info: Option<String>,
    /// SHA-1 of the file (lowercase hex), compared against `.zsync` files.
    #[serde(default)]
    pub sha1: String,
    pub file: PathBuf,
    pub desktop_file: PathBuf,
    pub icon_file: Option<PathBuf>,
    /// Revision of the integration logic that wrote the entry; older entries
    /// are rewritten by `AppImageManager::repair`.
    #[serde(default)]
    pub integration: u32,
    /// Update information set by the user, used instead of `update_info`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_source: Option<String>,
    /// Download URL of the release file installed through a
    /// `gh-releases-appimage` source, to tell whether a newer one exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_release: Option<String>,
    /// Arguments and environment the user added to the start of the app.
    #[serde(default, skip_serializing_if = "LaunchOptions::is_empty")]
    pub launch: LaunchOptions,
    /// Size and modification time of the file when it was last read; a
    /// difference means the app replaced its own file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stamp: Option<FileStamp>,
}

/// Size and modification time (seconds since the epoch) of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStamp {
    pub size: u64,
    pub modified: u64,
}

impl FileStamp {
    pub fn of(meta: &std::fs::Metadata) -> Self {
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        Self {
            size: meta.len(),
            modified,
        }
    }
}

impl InstalledApp {
    /// The update information in effect: the user's source, else the file's.
    pub fn effective_update(&self) -> Option<super::update::UpdateInfo> {
        self.update_source
            .as_deref()
            .or(self.update_info.as_deref())
            .and_then(super::update::UpdateInfo::parse)
    }
}

/// All integrated AppImages, keyed by id.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub apps: BTreeMap<String, InstalledApp>,
}

impl State {
    /// Loads the state; a missing file means nothing is installed.
    pub async fn load(path: &Path) -> Result<Self> {
        match tokio::fs::read(path).await {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| AtlasError::Metadata(format!("invalid {}: {e}", path.display()))),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(AtlasError::io(path, err)),
        }
    }

    /// Saves the state atomically (write to a temporary file, then rename).
    pub async fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            tokio::fs::create_dir_all(dir)
                .await
                .map_err(|e| AtlasError::io(dir, e))?;
        }
        let json = serde_json::to_vec_pretty(self)
            .map_err(|e| AtlasError::Metadata(format!("cannot serialize state: {e}")))?;
        let tmp = path.with_extension("json.tmp");
        tokio::fs::write(&tmp, json)
            .await
            .map_err(|e| AtlasError::io(&tmp, e))?;
        tokio::fs::rename(&tmp, path)
            .await
            .map_err(|e| AtlasError::io(path, e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn round_trip_and_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/installed.json");
        assert_eq!(State::load(&path).await.unwrap(), State::default());

        let mut state = State::default();
        state.apps.insert(
            "Cool_App".into(),
            InstalledApp {
                name: "Cool App".into(),
                summary: "A cool app".into(),
                version: Some("1.0".into()),
                update_info: Some("zsync|https://x/y.zsync".into()),
                sha1: "ab".into(),
                file: "/apps/Cool_App.AppImage".into(),
                desktop_file: "/apps/cool.desktop".into(),
                icon_file: None,
                integration: 1,
                update_source: Some("gh-releases-appimage|jane|cool".into()),
                installed_release: None,
                launch: LaunchOptions {
                    args: "--x".into(),
                    env: vec![("A".into(), "b".into())],
                },
                stamp: Some(FileStamp {
                    size: 3,
                    modified: 4,
                }),
            },
        );
        state.save(&path).await.unwrap();
        assert_eq!(State::load(&path).await.unwrap(), state);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn corrupt_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("installed.json");
        std::fs::write(&path, "{oops").unwrap();
        assert!(matches!(
            State::load(&path).await,
            Err(AtlasError::Metadata(_))
        ));
    }
}
