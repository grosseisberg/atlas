//! New versions of Atlas itself, from its GitHub releases (ADR-064).
//!
//! No repository offers Atlas, so the native backends (APT, RPM) add what
//! this module finds to the installed Atlas package. From there it is an
//! update like any other, in the window and on the command line.
//!
//! A release carries `atlas-release.json`, which names its packages with
//! their SHA-256, and `atlas-release.json.sig`, an Ed25519 signature of that
//! file. Nothing is offered or installed unless both fit the key built into
//! Atlas. The last answer stays in the cache, as PackageKit does with its
//! own lists: an update found by the scheduled check is there at the next start.

use std::path::{Path, PathBuf};

use aws_lc_rs::{digest, signature};
use base64::Engine;
use serde::Deserialize;

use crate::backends::package_file;
use crate::backends::{Progress, ProgressStage, ProgressTx};
use crate::error::{AtlasError, Result};
use crate::model::{InstallState, Package, PackageFormat};
use crate::{cache, net, version};

const RELEASES: &str = "https://github.com/grosseisberg/atlas/releases";
const KEY: &str = include_str!("../data/release-key.pem");
const MANIFEST: &str = "atlas-release.json";
const SIGNATURE: &str = "atlas-release.json.sig";
/// Longest time the update check waits for GitHub; the next one asks again.
const REFRESH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);
const MAX_MANIFEST: u64 = 64 * 1024;
const MAX_PACKAGE: u64 = 200 * 1024 * 1024;

/// Name of Atlas' own package. Fedora's `atlas` is a math library (ADR-053).
pub(crate) fn package_name(format: PackageFormat) -> Option<&'static str> {
    match format {
        PackageFormat::Apt => Some("atlas"),
        PackageFormat::Rpm => Some("atlas-store"),
        PackageFormat::Flatpak | PackageFormat::Snap => None,
    }
}

/// The signed description of a release.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct Manifest {
    version: String,
    packages: Vec<ReleaseFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct ReleaseFile {
    /// File name of the release asset.
    name: String,
    /// As in `std::env::consts::ARCH`.
    arch: String,
    size: u64,
    sha256: String,
}

/// A package of a release that is newer than the installed one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Offer {
    pub(crate) version: String,
    file: ReleaseFile,
}

/// A downloaded and verified package, deleted when dropped.
#[derive(Debug)]
pub(crate) struct Download(PathBuf);

impl Download {
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Download {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Where releases come from, who signs them and where the answer is kept.
pub(crate) struct SelfUpdate {
    releases: String,
    key: Vec<u8>,
    dir: PathBuf,
    client: reqwest::Client,
}

impl SelfUpdate {
    /// `None` while there is no release key, or no place for the cache.
    pub(crate) fn new() -> Option<Self> {
        Some(Self {
            releases: RELEASES.to_owned(),
            key: public_key(KEY)?,
            dir: cache::root().ok()?.join("self-update"),
            client: net::client_builder()
                .connect_timeout(std::time::Duration::from_secs(10))
                .read_timeout(std::time::Duration::from_secs(30))
                .build()
                .ok()?,
        })
    }

    /// Asks for the newest release and keeps the answer.
    pub(crate) async fn refresh(&self) -> Result<()> {
        let latest = format!("{}/latest/download", self.releases);
        let (manifest, signature) = (
            format!("{latest}/{MANIFEST}"),
            format!("{latest}/{SIGNATURE}"),
        );
        let (manifest, signature) =
            tokio::try_join!(self.fetch(&manifest), self.fetch(&signature))?;
        let Some(manifest) = manifest else {
            return Ok(());
        };
        let Some(signature) = signature else {
            return Err(AtlasError::Metadata("the release is not signed".into()));
        };
        verified(&manifest, &signature, &self.key)?;
        let io = |e| AtlasError::io(&self.dir, e);
        tokio::fs::create_dir_all(&self.dir).await.map_err(io)?;
        // A mismatched pair after an interruption fails verification and is
        // replaced by the next check.
        for (name, bytes) in [(MANIFEST, manifest), (SIGNATURE, signature)] {
            tokio::fs::write(self.dir.join(name), bytes)
                .await
                .map_err(io)?;
        }
        Ok(())
    }

    /// The body at `url`; `None` when there is no such file (no release yet).
    async fn fetch(&self, url: &str) -> Result<Option<Vec<u8>>> {
        let response = self.get(url).await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let response = successful(url, response)?;
        net::read_body(response, MAX_MANIFEST).await.map(Some)
    }

    async fn get(&self, url: &str) -> Result<reqwest::Response> {
        let request = self.client.get(url).send();
        request
            .await
            .map_err(|e| AtlasError::Network(format!("{url}: {e}")))
    }

    /// The package for this computer in the last known release, if it is
    /// newer than `installed`. Blocking, but only reads two small files.
    pub(crate) fn offer(&self, format: PackageFormat, installed: &str) -> Option<Offer> {
        let manifest = std::fs::read(self.dir.join(MANIFEST)).ok()?;
        let signature = std::fs::read(self.dir.join(SIGNATURE)).ok()?;
        let manifest = verified(&manifest, &signature, &self.key).ok()?;
        if version::upstream(&manifest.version)? <= version::upstream(installed)? {
            return None;
        }
        let file = manifest.packages.into_iter().find(|file| {
            file.arch == std::env::consts::ARCH
                && !file.name.contains('/')
                && package_file::format_of(Path::new(&file.name)) == Some(format)
        })?;
        Some(Offer {
            version: manifest.version,
            file,
        })
    }

    /// Marks the installed Atlas package among `packages` as updatable.
    pub(crate) fn mark(&self, format: PackageFormat, packages: &mut [Package]) {
        let Some(atlas) = packages
            .iter_mut()
            .find(|p| Some(p.id.as_str()) == package_name(format))
        else {
            return;
        };
        let offer = atlas.version.as_deref().and_then(|v| self.offer(format, v));
        if let Some(offer) = offer {
            atlas.state = InstallState::UpdateAvailable {
                installed: atlas.version.clone(),
                available: Some(offer.version),
            };
        }
    }

    /// Downloads the offered package and checks it against the manifest.
    pub(crate) async fn download(&self, offer: &Offer, progress: &ProgressTx) -> Result<Download> {
        let Offer { version, file } = offer;
        let url = format!("{}/download/v{version}/{}", self.releases, file.name);
        let mismatch = || AtlasError::Metadata(format!("{url} is not the released file"));
        if file.size > MAX_PACKAGE {
            return Err(mismatch());
        }
        let mut response = successful(&url, self.get(&url).await?)?;
        let mut body: Vec<u8> = Vec::new();
        let mut last_percent = None;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| AtlasError::Network(format!("{url}: {e}")))?
        {
            body.extend_from_slice(&chunk);
            let received = body.len() as u64;
            if received > file.size {
                return Err(mismatch());
            }
            let fraction = (received as f64 / file.size as f64) as f32;
            // At most one report per percent keeps the channel quiet.
            let percent = Some((fraction * 100.0) as u32);
            if percent != last_percent {
                last_percent = percent;
                let _ = progress.send(Progress {
                    stage: ProgressStage::Downloading,
                    fraction: Some(fraction),
                    bytes: Some((received, file.size)),
                    message: None,
                });
            }
        }
        let hash: String = digest::digest(&digest::SHA256, &body)
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        if body.len() as u64 != file.size || !hash.eq_ignore_ascii_case(&file.sha256) {
            return Err(mismatch());
        }
        tokio::fs::create_dir_all(&self.dir)
            .await
            .map_err(|e| AtlasError::io(&self.dir, e))?;
        let download = Download(self.dir.join(&file.name));
        tokio::fs::write(download.path(), &body)
            .await
            .map_err(|e| AtlasError::io(download.path(), e))?;
        Ok(download)
    }
}

/// [`SelfUpdate::refresh`] for the backends. A failure is only logged: it
/// says nothing about the distribution's own packages.
pub(crate) async fn refresh() {
    let Some(updater) = SelfUpdate::new() else {
        return;
    };
    match tokio::time::timeout(REFRESH_TIMEOUT, updater.refresh()).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => eprintln!("atlas: looking for a new Atlas version: {e}"),
        Err(_) => eprintln!("atlas: looking for a new Atlas version: no answer in time"),
    }
}

/// [`SelfUpdate::mark`] for the backends. Blocking.
pub(crate) fn mark(format: PackageFormat, packages: &mut [Package]) {
    if let Some(updater) = SelfUpdate::new() {
        updater.mark(format, packages);
    }
}

fn successful(url: &str, response: reqwest::Response) -> Result<reqwest::Response> {
    if response.status().is_success() {
        Ok(response)
    } else {
        Err(AtlasError::Network(format!("{url}: {}", response.status())))
    }
}

/// The manifest, once `signature` proves that it comes from the key's owner.
fn verified(manifest: &[u8], signature: &[u8], key: &[u8]) -> Result<Manifest> {
    signature::UnparsedPublicKey::new(&signature::ED25519, key)
        .verify(manifest, signature)
        .map_err(|_| AtlasError::Metadata("the release has a wrong signature".into()))?;
    serde_json::from_slice(manifest)
        .map_err(|e| AtlasError::Metadata(format!("release description: {e}")))
}

/// The raw Ed25519 key in a PEM file; `None` when it holds none.
fn public_key(pem: &str) -> Option<Vec<u8>> {
    /// What precedes the key in its DER form (RFC 8410).
    const HEADER: [u8; 12] = [
        0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
    ];
    let encoded: String = pem
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with(['-', '#']))
        .collect();
    let der = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    let key = der.strip_prefix(&HEADER)?;
    (key.len() == 32).then(|| key.to_vec())
}

#[cfg(test)]
#[path = "self_update/tests.rs"]
mod tests;
