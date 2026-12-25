//! Disk cache for remote app images: icons and screenshots.
//!
//! Remote icons (Snap Store, some Flathub entries) are downloaded once into
//! `$XDG_CACHE_HOME/atlas/icons` and served from disk afterwards; screenshots
//! go to `$XDG_CACHE_HOME/atlas/screenshots`. Both are pruned.
//! The UI only receives file paths, so this module stays toolkit-agnostic.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;

use crate::error::{AtlasError, Result};

/// Icons larger than this are rejected.
const MAX_ICON_BYTES: usize = 4 * 1024 * 1024;
/// Concurrent icon downloads, so scrolling a long list does not flood the network.
const MAX_CONCURRENT: usize = 8;
/// Screenshots larger than this are rejected (some stores link 4K PNGs).
const MAX_SCREENSHOT_BYTES: usize = 16 * 1024 * 1024;
/// Concurrent screenshot downloads; the first screenshot should not wait
/// behind the rest.
const MAX_CONCURRENT_SCREENSHOTS: usize = 3;
/// Cached screenshots older than this are deleted by [`IconCache::prune`].
pub const SCREENSHOT_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// Cached icons not used for this long are deleted by [`IconCache::prune`].
pub const ICON_MAX_AGE: Duration = Duration::from_secs(90 * 24 * 60 * 60);
/// Total size [`IconCache::prune`] leaves of the cached icons.
pub const ICON_MAX_TOTAL: u64 = 50 * 1024 * 1024;
/// A used icon is marked as such at most this often.
const MARK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Icons are small: a whole request may take this long.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// Screenshots may take long on a slow link; a download is only given up
/// when no data arrived for this long.
const READ_TIMEOUT: Duration = Duration::from_secs(20);

/// Downloads remote images and keeps them on disk.
#[derive(Debug)]
pub struct IconCache {
    client: reqwest::Client,
    dir: PathBuf,
    permits: Semaphore,
    max_bytes: usize,
    /// Using a file renews its time, so [`Self::prune`] drops what was not
    /// used for longest. Screenshots instead expire by their download.
    mark_used: bool,
}

impl IconCache {
    /// Creates a cache in the standard location
    /// (`$XDG_CACHE_HOME/atlas/icons`, falling back to `~/.cache/atlas/icons`).
    pub fn new() -> Result<Self> {
        Ok(Self::with(
            client(crate::net::client_builder(), Limit::Total(REQUEST_TIMEOUT))?,
            crate::cache::root()?.join("icons"),
        ))
    }

    /// Creates a screenshot cache in the standard location
    /// (`$XDG_CACHE_HOME/atlas/screenshots`), with a larger size limit.
    pub fn screenshots() -> Result<Self> {
        Ok(Self::with_screenshot_limits(
            client(crate::net::client_builder(), Limit::Idle(READ_TIMEOUT))?,
            crate::cache::root()?.join("screenshots"),
        ))
    }

    /// Creates an icon cache with an explicit client and directory.
    pub fn with(client: reqwest::Client, dir: PathBuf) -> Self {
        Self {
            client,
            dir,
            permits: Semaphore::new(MAX_CONCURRENT),
            max_bytes: MAX_ICON_BYTES,
            mark_used: true,
        }
    }

    /// Creates a screenshot cache with an explicit client and directory.
    pub fn with_screenshot_limits(client: reqwest::Client, dir: PathBuf) -> Self {
        Self {
            client,
            dir,
            permits: Semaphore::new(MAX_CONCURRENT_SCREENSHOTS),
            max_bytes: MAX_SCREENSHOT_BYTES,
            mark_used: false,
        }
    }

    /// Deletes images last written (icons: used) more than `max_age` ago, then the oldest
    /// ones until at most `max_total` bytes are left. An image goes together
    /// with its scaled copies and leftover partial downloads, which are
    /// useless without it. Returns how many files were removed. Blocking.
    pub fn prune(&self, max_age: Duration, max_total: u64) -> usize {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return 0;
        };
        #[derive(Default)]
        struct Image {
            written: Option<SystemTime>,
            bytes: u64,
            files: Vec<PathBuf>,
        }
        let mut images: HashMap<String, Image> = HashMap::new();
        for entry in entries.flatten() {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            // `<hash>.png`, `<hash>.png.96x96.scaled`, `<hash>.part123`
            let name = entry.file_name().to_string_lossy().into_owned();
            let hash = name.split('.').next().unwrap_or_default().to_owned();
            let image = images.entry(hash).or_default();
            image.written = image.written.max(metadata.modified().ok());
            image.bytes += metadata.len();
            image.files.push(entry.path());
        }
        let mut images: Vec<Image> = images.into_values().collect();
        images.sort_by_key(|image| std::cmp::Reverse(image.written));

        let now = SystemTime::now();
        let mut kept = 0;
        let mut removed = 0;
        for image in images {
            let old = image
                .written
                .is_some_and(|w| now.duration_since(w).is_ok_and(|age| age > max_age));
            kept += image.bytes;
            if old || kept > max_total {
                removed += image
                    .files
                    .iter()
                    .filter(|path| std::fs::remove_file(path).is_ok())
                    .count();
            }
        }
        removed
    }

    /// Directory holding the cached files.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Path where the icon for `url` is (or will be) stored.
    pub fn path_for(&self, url: &str) -> PathBuf {
        self.dir
            .join(format!("{:016x}.{}", fnv1a(url.as_bytes()), extension(url)))
    }

    /// Returns the cached file for `url`, downloading it first if needed.
    pub async fn fetch(&self, url: &str) -> Result<PathBuf> {
        let path = self.path_for(url);
        if let Ok(metadata) = tokio::fs::metadata(&path).await {
            if self.mark_used {
                mark_used(&path, &metadata).await;
            }
            return Ok(path);
        }
        let _permit = self
            .permits
            .acquire()
            .await
            .map_err(|_| AtlasError::Network("image cache is shutting down".into()))?;
        // Another task may have finished the same download while we waited.
        if tokio::fs::try_exists(&path).await.unwrap_or(false) {
            return Ok(path);
        }

        let body = self.download(url).await?;
        tokio::fs::create_dir_all(&self.dir)
            .await
            .map_err(|e| AtlasError::io(&self.dir, e))?;
        // Write to a unique temporary file, then rename atomically.
        let tmp = path.with_extension(format!("part{}", std::process::id()));
        let mut file = tokio::fs::File::create(&tmp)
            .await
            .map_err(|e| AtlasError::io(&tmp, e))?;
        file.write_all(&body)
            .await
            .map_err(|e| AtlasError::io(&tmp, e))?;
        file.flush().await.map_err(|e| AtlasError::io(&tmp, e))?;
        drop(file);
        if let Err(e) = tokio::fs::rename(&tmp, &path).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(AtlasError::io(&path, e));
        }
        Ok(path)
    }

    async fn download(&self, url: &str) -> Result<Vec<u8>> {
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return Err(AtlasError::Network(format!("unsupported image URL: {url}")));
        }
        let network = |e: reqwest::Error| AtlasError::Network(format!("image {url}: {e}"));
        let mut response = self
            .client
            .get(url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(network)?;
        if response
            .content_length()
            .is_some_and(|len| len > self.max_bytes as u64)
        {
            return Err(AtlasError::Network(format!("image {url} is too large")));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(network)? {
            if body.len() + chunk.len() > self.max_bytes {
                return Err(AtlasError::Network(format!("image {url} is too large")));
            }
            body.extend_from_slice(&chunk);
        }
        if body.is_empty() {
            return Err(AtlasError::Network(format!("image {url} is empty")));
        }
        Ok(body)
    }
}

/// Renews the time of a cached file that was not marked for a while. Failing
/// is harmless: the file may be downloaded again some day.
async fn mark_used(path: &Path, metadata: &std::fs::Metadata) {
    let now = SystemTime::now();
    let marked = metadata.modified().is_ok_and(|time| {
        now.duration_since(time)
            .is_ok_and(|age| age < MARK_INTERVAL)
    });
    if marked {
        return;
    }
    if let Ok(file) = tokio::fs::File::options().write(true).open(path).await {
        let file = file.into_std().await;
        let _ = tokio::task::spawn_blocking(move || file.set_modified(now)).await;
    }
}

/// How long a download may take.
#[derive(Debug, Clone, Copy)]
enum Limit {
    /// The whole request.
    Total(Duration),
    /// Each wait for more data.
    Idle(Duration),
}

/// HTTP client of an image cache.
fn client(builder: reqwest::ClientBuilder, limit: Limit) -> Result<reqwest::Client> {
    let builder = builder.connect_timeout(CONNECT_TIMEOUT);
    let builder = match limit {
        Limit::Total(timeout) => builder.timeout(timeout),
        Limit::Idle(timeout) => builder.read_timeout(timeout),
    };
    builder
        .build()
        .map_err(|e| AtlasError::Network(format!("cannot create HTTP client: {e}")))
}

/// Stable 64-bit FNV-1a hash (std's hasher is not guaranteed stable across releases).
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &b| {
        (hash ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// File extension taken from the URL path if it is a known image type.
fn extension(url: &str) -> &'static str {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let ext = path
        .rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, ext)| ext.to_ascii_lowercase());
    match ext.as_deref() {
        Some("png") => "png",
        Some("svg") => "svg",
        Some("jpg" | "jpeg") => "jpg",
        Some("webp") => "webp",
        Some("gif") => "gif",
        _ => "img",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    type Routes = Arc<Mutex<HashMap<String, (u16, Vec<u8>)>>>;

    /// Minimal HTTP server; counts requests per path.
    async fn fake_server(routes: Routes, hits: Arc<Mutex<HashMap<String, usize>>>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let routes = Arc::clone(&routes);
                let hits = Arc::clone(&hits);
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
                    *hits.lock().unwrap().entry(path.clone()).or_default() += 1;
                    let (status, body) = routes
                        .lock()
                        .unwrap()
                        .get(&path)
                        .cloned()
                        .unwrap_or((404, Vec::new()));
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

    #[test]
    fn extension_from_url() {
        assert_eq!(extension("https://x.org/a/icon.PNG"), "png");
        assert_eq!(extension("https://x.org/icon.svg?v=2#frag"), "svg");
        assert_eq!(extension("https://x.org/icon.jpeg"), "jpg");
        assert_eq!(extension("https://x.org/icon"), "img");
        assert_eq!(extension("https://x.org/icon.exe"), "img");
    }

    #[test]
    fn paths_are_stable_and_inside_dir() {
        let cache = IconCache::with(reqwest::Client::new(), PathBuf::from("/c"));
        let a = cache.path_for("https://x.org/../../etc/passwd.png");
        assert_eq!(a.parent(), Some(Path::new("/c")));
        assert_eq!(a, cache.path_for("https://x.org/../../etc/passwd.png"));
        assert_ne!(a, cache.path_for("https://x.org/other.png"));
        // FNV-1a reference value for "a".
        assert_eq!(fnv1a(b"a"), 0xaf63_dc4c_8601_ec8c);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn downloads_once_then_serves_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let routes: Routes = Arc::default();
        let hits = Arc::default();
        let base = fake_server(Arc::clone(&routes), Arc::clone(&hits)).await;
        routes
            .lock()
            .unwrap()
            .insert("/i.png".into(), (200, b"PNGDATA".to_vec()));
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let cache = IconCache::with(client, dir.path().join("icons"));

        let url = format!("{base}/i.png");
        let path = cache.fetch(&url).await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"PNGDATA");
        assert_eq!(path.extension().unwrap(), "png");
        assert_eq!(cache.fetch(&url).await.unwrap(), path);
        assert_eq!(hits.lock().unwrap()["/i.png"], 1);
        // No temporary files are left behind.
        assert_eq!(std::fs::read_dir(cache.dir()).unwrap().count(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn errors_are_reported_and_not_cached() {
        let dir = tempfile::tempdir().unwrap();
        let routes: Routes = Arc::default();
        let base = fake_server(Arc::clone(&routes), Arc::default()).await;
        routes
            .lock()
            .unwrap()
            .insert("/empty.png".into(), (200, Vec::new()));
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let cache = IconCache::with(client, dir.path().to_path_buf());

        assert!(cache.fetch(&format!("{base}/missing.png")).await.is_err());
        assert!(cache.fetch(&format!("{base}/empty.png")).await.is_err());
        assert!(cache.fetch("file:///etc/passwd").await.is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn prune_removes_only_old_files() {
        let dir = tempfile::tempdir().unwrap();
        let cache = IconCache::with_screenshot_limits(reqwest::Client::new(), dir.path().into());
        let old = dir.path().join("old.png");
        let new = dir.path().join("new.png");
        std::fs::write(&old, b"x").unwrap();
        std::fs::write(&new, b"x").unwrap();
        let past = SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(past)
            .unwrap();
        assert_eq!(cache.prune(Duration::from_secs(60), u64::MAX), 1);
        assert!(!old.exists());
        assert!(new.exists());
        assert_eq!(
            IconCache::with(reqwest::Client::new(), dir.path().join("none"))
                .prune(Duration::ZERO, 0),
            0
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn using_an_icon_renews_it_but_not_a_screenshot() {
        let dir = tempfile::tempdir().unwrap();
        let url = "https://example.org/icon.png";
        let icons = IconCache::with(reqwest::Client::new(), dir.path().into());
        let screenshots =
            IconCache::with_screenshot_limits(reqwest::Client::new(), dir.path().into());
        let path = icons.path_for(url);
        std::fs::write(&path, b"x").unwrap();
        let past = SystemTime::now() - 3 * MARK_INTERVAL;
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(past)
            .unwrap();
        let age = || {
            let written = std::fs::metadata(&path).unwrap().modified().unwrap();
            SystemTime::now()
                .duration_since(written)
                .unwrap_or_default()
        };
        screenshots.fetch(url).await.unwrap();
        assert!(age() > MARK_INTERVAL);
        icons.fetch(url).await.unwrap();
        assert!(age() < MARK_INTERVAL);
    }

    #[test]
    fn prune_keeps_the_newest_images_within_the_size_limit() {
        let dir = tempfile::tempdir().unwrap();
        let cache = IconCache::with(reqwest::Client::new(), dir.path().into());
        let write = |name: &str, bytes: usize, age: u64| {
            let path = dir.path().join(name);
            std::fs::write(&path, vec![0; bytes]).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(age))
                .unwrap();
            path
        };
        let old = write("aa.png", 60, 300);
        let old_copy = write("aa.png.96x96.scaled", 10, 290);
        let middle = write("bb.png", 50, 200);
        let new = write("cc.png", 40, 100);
        assert_eq!(cache.prune(Duration::from_secs(3600), 100), 2);
        assert!(!old.exists() && !old_copy.exists());
        assert!(middle.exists() && new.exists());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn screenshot_limit_is_larger_than_icon_limit() {
        let dir = tempfile::tempdir().unwrap();
        let routes: Routes = Arc::default();
        let base = fake_server(Arc::clone(&routes), Arc::default()).await;
        routes
            .lock()
            .unwrap()
            .insert("/big.png".into(), (200, vec![0; MAX_ICON_BYTES + 1]));
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let url = format!("{base}/big.png");
        let icons = IconCache::with(client.clone(), dir.path().join("icons"));
        assert!(icons.fetch(&url).await.is_err());
        let shots = IconCache::with_screenshot_limits(client, dir.path().join("shots"));
        assert!(shots.fetch(&url).await.is_ok());
    }

    /// Serves `chunks` bytes, one every `gap`, to every connection.
    async fn trickle_server(chunks: usize, gap: Duration) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = socket.read(&mut buf).await;
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {chunks}\r\nConnection: close\r\n\r\n"
                    );
                    if socket.write_all(header.as_bytes()).await.is_err() {
                        return;
                    }
                    for _ in 0..chunks {
                        tokio::time::sleep(gap).await;
                        if socket.write_all(b"x").await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        format!("http://{addr}/slow.png")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn slow_but_steady_screenshots_are_not_cut_off() {
        let url = trickle_server(8, Duration::from_millis(50)).await;
        let limit = Duration::from_millis(200);
        let local = || reqwest::Client::builder().no_proxy();
        let dir = tempfile::tempdir().unwrap();
        let total = IconCache::with(
            client(local(), Limit::Total(limit)).unwrap(),
            dir.path().join("a"),
        );
        assert!(
            total.fetch(&url).await.is_err(),
            "400 ms exceed the total limit"
        );
        let idle = IconCache::with_screenshot_limits(
            client(local(), Limit::Idle(limit)).unwrap(),
            dir.path().join("b"),
        );
        let path = idle.fetch(&url).await.unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"xxxxxxxx");
    }
}
