//! Disk cache of the store catalogs (see ADR-019).
//!
//! After every successful load each format's catalog and installed list are
//! saved to `$XDG_CACHE_HOME/atlas/catalog-<format>.json`. The UI starts from
//! these snapshots and refreshes in the background; when a catalog cannot be
//! loaded (e.g. offline) its snapshot stands in.

use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::error::{AtlasError, Result};
use crate::model::{Package, PackageFormat};

/// Bumped whenever the snapshot layout or the meaning of a field changes;
/// snapshots with another version are ignored.
pub const SCHEMA: u32 = 2;

/// Root of Atlas' cache: `$XDG_CACHE_HOME/atlas`, falling back to `~/.cache/atlas`.
pub fn root() -> Result<PathBuf> {
    let env = |key: &str| std::env::var(key).ok().filter(|v| !v.is_empty());
    if let Some(cache) = env("XDG_CACHE_HOME") {
        return Ok(PathBuf::from(cache).join("atlas"));
    }
    env("HOME")
        .map(|home| PathBuf::from(home).join(".cache/atlas"))
        .ok_or_else(|| {
            AtlasError::Config("cannot determine cache directory: HOME is not set".into())
        })
}

/// One format's catalog and installed packages as last loaded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub schema: u32,
    pub format: PackageFormat,
    /// Seconds since the Unix epoch when the catalog was loaded.
    pub saved_at: u64,
    pub catalog: Vec<Package>,
    pub installed: Vec<Package>,
}

impl Snapshot {
    /// A snapshot of `format` taken now.
    pub fn new(format: PackageFormat, catalog: Vec<Package>, installed: Vec<Package>) -> Self {
        let saved_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        Self {
            schema: SCHEMA,
            format,
            saved_at,
            catalog,
            installed,
        }
    }

    /// When the catalog was loaded.
    pub fn saved_time(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(self.saved_at)
    }
}

/// Reads and writes [`Snapshot`]s in one directory.
#[derive(Debug, Clone)]
pub struct CatalogCache {
    dir: PathBuf,
}

impl CatalogCache {
    /// A cache in the standard location ([`root`]).
    pub fn new() -> Result<Self> {
        Ok(Self::with_dir(root()?))
    }

    /// A cache in `dir`.
    pub fn with_dir(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// File holding the snapshot of `format`.
    pub fn path(&self, format: PackageFormat) -> PathBuf {
        self.dir.join(format!("catalog-{}.json", format.as_str()))
    }

    /// The snapshot of `format`; `None` when it is missing, unreadable, from
    /// another schema version or of another format.
    pub fn load(&self, format: PackageFormat) -> Option<Snapshot> {
        let path = self.path(format);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => {
                eprintln!("atlas: reading {}: {e}", path.display());
                return None;
            }
        };
        #[derive(Deserialize)]
        struct Header {
            schema: u32,
        }
        match serde_json::from_slice::<Snapshot>(&bytes) {
            Ok(snapshot) if snapshot.schema == SCHEMA && snapshot.format == format => {
                Some(snapshot)
            }
            Ok(_) => None,
            Err(e) => {
                // A layout change is not corruption.
                let other_schema = serde_json::from_slice::<Header>(&bytes)
                    .is_ok_and(|header| header.schema != SCHEMA);
                if !other_schema {
                    eprintln!("atlas: ignoring {}: {e}", path.display());
                }
                None
            }
        }
    }

    /// Makes [`crate::store::load_quick`] load every catalog again, e.g. after
    /// a store setting changed. The copies stay for starting offline.
    pub fn expire(&self) {
        for format in PackageFormat::ALL {
            if let Some(mut snapshot) = self.load(format) {
                snapshot.saved_at = snapshot.saved_at.saturating_sub(24 * 3600);
                if let Err(e) = self.store(&snapshot) {
                    eprintln!("atlas: saving the {format} catalog: {e}");
                }
            }
        }
    }

    /// Saves `snapshot`, replacing the previous one atomically (written to a
    /// temporary file first, then renamed).
    pub fn store(&self, snapshot: &Snapshot) -> Result<()> {
        std::fs::create_dir_all(&self.dir).map_err(|e| AtlasError::io(&self.dir, e))?;
        let path = self.path(snapshot.format);
        let tmp = path.with_extension("json.tmp");
        // Written piece by piece: the text of a catalog takes many megabytes.
        let write = || -> std::io::Result<()> {
            let mut file = BufWriter::new(std::fs::File::create(&tmp)?);
            serde_json::to_writer(&mut file, snapshot)?;
            file.flush()?;
            file.get_ref().sync_all()
        };
        if let Err(e) = write() {
            let _ = std::fs::remove_file(&tmp);
            return Err(AtlasError::io(&tmp, e));
        }
        std::fs::rename(&tmp, &path).map_err(|e| AtlasError::io(&path, e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Icon, InstallState};

    fn sample() -> Snapshot {
        let mut firefox = Package::new(PackageFormat::Snap, "firefox", "Firefox");
        firefox.icon = Some(Icon::Remote("https://x.org/f.png".into()));
        firefox.popularity = Some(0.5);
        let mut installed = firefox.clone();
        installed.state = InstallState::UpdateAvailable {
            installed: Some("1".into()),
            available: Some("2".into()),
        };
        installed.icon = Some(Icon::Local("/snap/firefox/icon.png".into()));
        Snapshot::new(PackageFormat::Snap, vec![firefox], vec![installed])
    }

    #[test]
    fn round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = CatalogCache::with_dir(dir.path().join("atlas"));
        let snapshot = sample();
        cache.store(&snapshot).expect("store");
        assert_eq!(cache.load(PackageFormat::Snap), Some(snapshot));
        assert_eq!(cache.load(PackageFormat::Flatpak), None);
        // No temporary file is left behind.
        let names: Vec<_> = std::fs::read_dir(cache.dir())
            .expect("read dir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(names, vec!["catalog-snap.json"]);
    }

    #[test]
    fn store_replaces_previous() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = CatalogCache::with_dir(dir.path());
        cache.store(&sample()).expect("store");
        let empty = Snapshot::new(PackageFormat::Snap, Vec::new(), Vec::new());
        cache.store(&empty).expect("store");
        assert_eq!(cache.load(PackageFormat::Snap), Some(empty));
    }

    #[test]
    fn ignores_other_schema_and_corrupt_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = CatalogCache::with_dir(dir.path());
        let mut old = sample();
        old.schema = SCHEMA + 1;
        cache.store(&old).expect("store");
        assert_eq!(cache.load(PackageFormat::Snap), None);

        std::fs::write(cache.path(PackageFormat::Snap), b"{\"schema\":1,\"form").expect("write");
        assert_eq!(cache.load(PackageFormat::Snap), None);
    }

    #[test]
    fn ignores_snapshot_of_another_format() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = CatalogCache::with_dir(dir.path());
        cache.store(&sample()).expect("store");
        std::fs::rename(
            cache.path(PackageFormat::Snap),
            cache.path(PackageFormat::Flatpak),
        )
        .expect("rename");
        assert_eq!(cache.load(PackageFormat::Flatpak), None);
    }

    #[test]
    fn saved_time_matches_seconds() {
        let mut snapshot = sample();
        snapshot.saved_at = 90;
        assert_eq!(snapshot.saved_time(), UNIX_EPOCH + Duration::from_secs(90));
    }
}
