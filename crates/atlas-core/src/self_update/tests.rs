use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc::unbounded_channel;

use super::*;

type Files = Arc<Mutex<HashMap<String, Vec<u8>>>>;

/// A release server and an updater that trusts its key.
struct Fixture {
    files: Files,
    key: Ed25519KeyPair,
    updater: SelfUpdate,
    _dir: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let releases = format!("http://{}", listener.local_addr().unwrap());
        let files = Files::default();
        let served = files.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0u8; 2048];
                let read = socket.read(&mut request).await.unwrap_or(0);
                let text = String::from_utf8_lossy(&request[..read]).into_owned();
                let path = text.split(' ').nth(1).unwrap_or_default().to_owned();
                let body = served.lock().unwrap().get(&path).cloned();
                let status = if body.is_some() {
                    "200 OK"
                } else {
                    "404 Not Found"
                };
                let body = body.unwrap_or_default();
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            }
        });
        let key = Ed25519KeyPair::generate().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let updater = SelfUpdate {
            releases,
            key: key.public_key().as_ref().to_vec(),
            dir: dir.path().join("self-update"),
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
        };
        Self {
            files,
            key,
            updater,
            _dir: dir,
        }
    }

    fn serve(&self, path: &str, body: impl Into<Vec<u8>>) {
        self.files.lock().unwrap().insert(path.into(), body.into());
    }

    /// Publishes `version` with a `.deb` for this machine.
    fn release(&self, version: &str) {
        let body = b"package";
        let sha256: String = digest::digest(&digest::SHA256, body)
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let name = format!("atlas_{version}-1_test.deb");
        let manifest = serde_json::json!({
            "version": version,
            "packages": [
                {"name": "other.deb", "arch": "other", "size": 1, "sha256": ""},
                {"name": name, "arch": std::env::consts::ARCH, "size": body.len(), "sha256": sha256},
            ],
        })
        .to_string();
        let signature = self.key.sign(manifest.as_bytes());
        self.serve(&format!("/latest/download/{SIGNATURE}"), signature.as_ref());
        self.serve(&format!("/latest/download/{MANIFEST}"), manifest);
        self.serve(&format!("/download/v{version}/{name}"), body);
    }

    fn offered(&self, installed: &str) -> Option<String> {
        let offer = self.updater.offer(PackageFormat::Apt, installed)?;
        Some(offer.version)
    }
}

#[tokio::test]
async fn offers_only_newer_versions() {
    let fx = Fixture::new().await;
    fx.release("0.60.0");
    assert_eq!(fx.offered("0.59.0-1"), None, "not asked yet");
    fx.updater.refresh().await.unwrap();
    assert_eq!(fx.offered("0.59.0-1").as_deref(), Some("0.60.0"));
    assert_eq!(fx.offered("0.9.0-1").as_deref(), Some("0.60.0"));
    assert_eq!(fx.offered("0.60.0-1"), None);
    assert_eq!(fx.offered("0.100.0-1"), None);
    // The release has no `.rpm`.
    assert_eq!(fx.updater.offer(PackageFormat::Rpm, "0.59.0-1"), None);
}

#[tokio::test]
async fn no_release_is_not_an_error() {
    let fx = Fixture::new().await;
    fx.updater.refresh().await.unwrap();
    assert_eq!(fx.offered("0.1.0"), None);
}

#[tokio::test]
async fn forged_releases_are_refused() {
    let fx = Fixture::new().await;
    fx.release("0.60.0");
    fx.updater.refresh().await.unwrap();
    let forged = br#"{"version": "9.0.0", "packages": []}"#;
    fx.serve(&format!("/latest/download/{MANIFEST}"), forged);
    assert!(fx.updater.refresh().await.is_err());
    // The last good answer stays, and a changed cache is not trusted either.
    assert_eq!(fx.offered("0.59.0").as_deref(), Some("0.60.0"));
    std::fs::write(fx.updater.dir.join(MANIFEST), forged).unwrap();
    assert_eq!(fx.offered("0.59.0"), None);
}

#[tokio::test]
async fn marks_only_the_atlas_package() {
    let fx = Fixture::new().await;
    fx.release("0.60.0");
    fx.updater.refresh().await.unwrap();
    let mut packages = ["atlas", "editor"].map(|id| {
        let mut package = Package::new(PackageFormat::Apt, id, id);
        package.version = Some("0.59.0-1".into());
        package
    });
    let editor = packages[1].clone();
    fx.updater.mark(PackageFormat::Apt, &mut packages);
    assert_eq!(
        packages[0].state,
        InstallState::UpdateAvailable {
            installed: Some("0.59.0-1".into()),
            available: Some("0.60.0".into()),
        }
    );
    assert_eq!(packages[1], editor);
}

#[tokio::test]
async fn downloads_are_checked_and_cleaned_up() {
    let fx = Fixture::new().await;
    fx.release("0.60.0");
    fx.updater.refresh().await.unwrap();
    let offer = fx.updater.offer(PackageFormat::Apt, "0.59.0").unwrap();
    let (tx, mut rx) = unbounded_channel();
    let download = fx.updater.download(&offer, &tx).await.unwrap();
    let path = download.path().to_owned();
    assert_eq!(std::fs::read(&path).unwrap(), b"package");
    assert!(package_file::is_path(&path.to_string_lossy()));
    assert_eq!(rx.recv().await.unwrap().bytes, Some((7, 7)));
    drop(download);
    assert!(!path.exists());

    for body in ["packagE", "pack", "package and more"] {
        fx.serve("/download/v0.60.0/atlas_0.60.0-1_test.deb", body);
        assert!(fx.updater.download(&offer, &tx).await.is_err(), "{body}");
        assert!(!path.exists());
    }
}

/// Files written by `scripts/create-release-key.sh` and `scripts/sign-release.sh`.
#[test]
fn reads_what_the_release_scripts_write() {
    let key = public_key(include_str!("testdata/key.pem")).unwrap();
    let manifest = include_bytes!("testdata/atlas-release.json");
    let signature = include_bytes!("testdata/atlas-release.json.sig");
    let release = verified(manifest, signature, &key).unwrap();
    let formats: Vec<_> = release
        .packages
        .iter()
        .map(|p| package_file::format_of(Path::new(&p.name)))
        .collect();
    assert_eq!(
        formats,
        [Some(PackageFormat::Apt), Some(PackageFormat::Rpm)]
    );
}

#[test]
fn the_built_in_key_is_readable() {
    assert_eq!(public_key(KEY).is_some(), KEY.contains("BEGIN PUBLIC KEY"));
    assert_eq!(public_key("# no key yet\n"), None);
}
