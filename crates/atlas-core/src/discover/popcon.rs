//! Debian popularity contest (ADR-027): how many people use each Debian
//! package regularly, the popularity signal for APT packages.
//!
//! `https://popcon.debian.org/by_inst.gz` (~3.5 MB) is downloaded at most
//! once a week and kept as is in `$XDG_CACHE_HOME/atlas/popcon-by_inst.gz`;
//! offline the saved copy is used however old. Ubuntu's own contest ended
//! years ago; Debian's numbers are the closest available.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::error::{AtlasError, Result};
use crate::model::{App, PackageFormat};

/// Ranking of all Debian packages by installations.
pub const URL: &str = "https://popcon.debian.org/by_inst.gz";
/// The saved file is downloaded again when older than this.
pub const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Larger downloads are refused (the real file is ~3.5 MB).
const MAX_SIZE: usize = 32 * 1024 * 1024;
/// Time limit for the download.
const TIMEOUT: Duration = Duration::from_secs(90);

/// Regular users per Debian package.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Popcon {
    pub votes: HashMap<String, u64>,
}

impl Popcon {
    /// Parses the `by_inst` list, gzip-compressed or not. The `vote` column
    /// (people using the package regularly) is kept, as installations also
    /// count everything a desktop installs by default.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let mut text = String::new();
        if bytes.starts_with(&[0x1f, 0x8b]) {
            flate2::read::GzDecoder::new(bytes)
                .take(MAX_SIZE as u64 * 4)
                .read_to_string(&mut text)
                .map_err(|e| AtlasError::Metadata(format!("popcon data: {e}")))?;
        } else {
            text = String::from_utf8_lossy(bytes).into_owned();
        }
        let votes = text
            .lines()
            .filter(|line| !line.starts_with('#'))
            .filter_map(|line| {
                // rank name inst vote old recent no-files (maintainer)
                let mut columns = line.split_whitespace();
                let name = columns.nth(1)?;
                let vote: u64 = columns.nth(1)?.parse().ok()?;
                (vote > 0).then(|| (name.to_owned(), vote))
            })
            .collect();
        Ok(Self { votes })
    }

    /// Sets the users of APT packages.
    pub fn apply(&self, apps: &mut [App]) {
        for package in apps.iter_mut().flat_map(|a| &mut a.packages) {
            if package.format == PackageFormat::Apt {
                package.installs = self.votes.get(&package.id).copied();
            }
        }
    }

    /// File holding the downloaded list in the cache directory `dir`.
    pub fn path(dir: &Path) -> PathBuf {
        dir.join("popcon-by_inst.gz")
    }

    /// The list saved in `dir` and when it was saved; `None` when missing
    /// or unreadable. Blocking.
    pub fn load(dir: &Path) -> Option<(Self, SystemTime)> {
        let path = Self::path(dir);
        let read = || -> std::io::Result<(Vec<u8>, SystemTime)> {
            let modified = std::fs::metadata(&path)?.modified()?;
            Ok((std::fs::read(&path)?, modified))
        };
        let (bytes, modified) = match read() {
            Ok(found) => found,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => {
                eprintln!("atlas: reading {}: {e}", path.display());
                return None;
            }
        };
        match Self::parse(&bytes) {
            Ok(popcon) => Some((popcon, modified)),
            Err(e) => {
                eprintln!("atlas: ignoring {}: {e}", path.display());
                None
            }
        }
    }
}

/// The list to use: the saved one while younger than [`MAX_AGE`], else
/// downloaded and saved; when the download fails, the saved one however
/// old. `dir` is the cache directory.
pub async fn load_or_fetch(dir: PathBuf) -> Option<Popcon> {
    let load_dir = dir.clone();
    let saved = tokio::task::spawn_blocking(move || Popcon::load(&load_dir))
        .await
        .ok()
        .flatten();
    let fresh = |time: SystemTime| {
        SystemTime::now()
            .duration_since(time)
            .is_ok_and(|age| age < MAX_AGE)
    };
    match saved {
        Some((popcon, time)) if fresh(time) => return Some(popcon),
        _ => {}
    }
    match fetch(URL).await {
        Ok(bytes) => {
            let parsed = Popcon::parse(&bytes);
            if parsed.as_ref().is_ok_and(|p| !p.votes.is_empty()) {
                let stored = tokio::task::spawn_blocking(move || save(&dir, &bytes)).await;
                match stored {
                    Ok(Err(e)) => eprintln!("atlas: saving popcon data: {e}"),
                    Err(e) => eprintln!("atlas: saving popcon data: {e}"),
                    Ok(Ok(())) => {}
                }
            }
            match parsed {
                Ok(popcon) => Some(popcon),
                Err(e) => {
                    eprintln!("atlas: {e}");
                    saved.map(|(p, _)| p)
                }
            }
        }
        Err(e) => {
            eprintln!("atlas: popcon data: {e}");
            saved.map(|(p, _)| p)
        }
    }
}

async fn fetch(url: &str) -> Result<Vec<u8>> {
    let network = |e: reqwest::Error| AtlasError::Network(format!("{url}: {e}"));
    let client = crate::net::client_builder()
        .timeout(TIMEOUT)
        .build()
        .map_err(network)?;
    let response = client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(network)?;
    crate::net::read_body(response, MAX_SIZE as u64).await
}

/// Writes the downloaded list atomically.
fn save(dir: &Path, bytes: &[u8]) -> Result<()> {
    std::fs::create_dir_all(dir).map_err(|e| AtlasError::io(dir, e))?;
    let path = Popcon::path(dir);
    let tmp = path.with_extension("gz.tmp");
    if let Err(e) = std::fs::write(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(AtlasError::io(&tmp, e));
    }
    std::fs::rename(&tmp, &path).map_err(|e| AtlasError::io(&path, e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Package;
    use std::io::Write;

    const SAMPLE: &str = "\
#Format
#rank name                            inst  vote   old recent no-files (maintainer)
375   git                            190346 133245 49847  7196    58 (Jonathan Nieder)
2775  kate                           35353 11517 20122  3712     2 (Debian Qt/kde Maintainers)
9000  unused                           10     0    10     0     0 (Nobody)
broken line
";

    fn gzip(text: &str) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(text.as_bytes()).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn parses_votes_compressed_or_not() {
        let expected: HashMap<String, u64> =
            [("git".to_owned(), 133_245), ("kate".to_owned(), 11_517)]
                .into_iter()
                .collect();
        assert_eq!(Popcon::parse(SAMPLE.as_bytes()).unwrap().votes, expected);
        assert_eq!(Popcon::parse(&gzip(SAMPLE)).unwrap().votes, expected);
        assert!(Popcon::parse(&[0x1f, 0x8b, 0, 1]).is_err());
    }

    #[test]
    fn apply_sets_apt_users() {
        let popcon = Popcon::parse(SAMPLE.as_bytes()).unwrap();
        let mut app = App::from_package(Package::new(PackageFormat::Apt, "kate", "Kate"));
        app.packages
            .push(Package::new(PackageFormat::Snap, "git", "Git"));
        let mut apps = vec![app];
        popcon.apply(&mut apps);
        assert_eq!(apps[0].packages[0].installs, Some(11_517));
        assert_eq!(apps[0].packages[1].installs, None);
    }

    #[test]
    fn save_and_load() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Popcon::load(dir.path()).is_none());
        save(dir.path(), &gzip(SAMPLE)).unwrap();
        let (popcon, _) = Popcon::load(dir.path()).unwrap();
        assert_eq!(popcon.votes.get("git"), Some(&133_245));
    }
}
