//! Flathub statistics for the discover page and search ranking (ADR-027).
//!
//! Flatpak's local AppStream data has no install counts or editor picks, so
//! they come from Flathub's public API: monthly installs of the most popular
//! apps, the trending list and the apps of the week / day. They are saved to
//! `$XDG_CACHE_HOME/atlas/stats-flathub.json` and fetched again once a day.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::error::{AtlasError, Result};
use crate::model::{App, PackageFormat};

/// Base URL of Flathub's API.
pub const API: &str = "https://flathub.org/api/v2";
/// Statistics older than this are fetched again.
pub const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// Bumped when the file layout changes; other versions are ignored.
const SCHEMA: u32 = 1;
/// Popular apps fetched; the rest of Flathub counts as not popular.
const POPULAR_COUNT: usize = 1000;
/// Trending apps fetched.
const TRENDING_COUNT: usize = 60;
/// Time limit for one request.
const TIMEOUT: Duration = Duration::from_secs(30);

/// What Flathub reports about its apps.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FlathubStats {
    schema: u32,
    /// Seconds since the Unix epoch when the statistics were fetched.
    pub saved_at: u64,
    /// Installs in the last month, by app id, for the most popular apps.
    pub installs: HashMap<String, u64>,
    /// App ids trending now, most trending first.
    pub trending: Vec<String>,
    /// App ids picked by Flathub's editors (app of the day, apps of the week).
    pub picks: Vec<String>,
}

impl FlathubStats {
    pub fn new(installs: HashMap<String, u64>, trending: Vec<String>, picks: Vec<String>) -> Self {
        let saved_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        Self {
            schema: SCHEMA,
            saved_at,
            installs,
            trending,
            picks,
        }
    }

    /// Whether the statistics are younger than [`MAX_AGE`] at `now`.
    pub fn is_fresh(&self, now: SystemTime) -> bool {
        let saved = UNIX_EPOCH + Duration::from_secs(self.saved_at);
        now.duration_since(saved).is_ok_and(|age| age < MAX_AGE)
    }

    /// Popularity of an app in `0.0..=1.0`: its monthly installs on a log
    /// scale, relative to the most installed app. `None` when the app is not
    /// among the popular ones.
    pub fn popularity(&self, id: &str) -> Option<f32> {
        let installs = *self.installs.get(id)?;
        let max = self.installs.values().copied().max().unwrap_or(0);
        if max == 0 {
            return Some(0.0);
        }
        let scale = |n: u64| (n as f64 + 1.0).ln();
        Some((scale(installs) / scale(max)).clamp(0.0, 1.0) as f32)
    }

    /// Sets the popularity of Flatpak packages and marks the editor picks
    /// as featured.
    pub fn apply(&self, apps: &mut [App]) {
        for package in apps.iter_mut().flat_map(|a| &mut a.packages) {
            if package.format != PackageFormat::Flatpak {
                continue;
            }
            package.popularity = self.popularity(&package.id);
            package.installs = self.installs.get(&package.id).copied();
            if self.picks.contains(&package.id) {
                package.featured = true;
            }
        }
    }

    /// File holding the statistics in the cache directory `dir`.
    pub fn path(dir: &Path) -> PathBuf {
        dir.join("stats-flathub.json")
    }

    /// The statistics saved in `dir`; `None` when missing, unreadable or of
    /// another schema version.
    pub fn load(dir: &Path) -> Option<Self> {
        let path = Self::path(dir);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => {
                eprintln!("atlas: reading {}: {e}", path.display());
                return None;
            }
        };
        match serde_json::from_slice::<Self>(&bytes) {
            Ok(stats) if stats.schema == SCHEMA => Some(stats),
            Ok(_) => None,
            Err(e) => {
                eprintln!("atlas: ignoring {}: {e}", path.display());
                None
            }
        }
    }

    /// Saves the statistics in `dir`, replacing the previous file atomically.
    pub fn store(&self, dir: &Path) -> Result<()> {
        std::fs::create_dir_all(dir).map_err(|e| AtlasError::io(dir, e))?;
        let path = Self::path(dir);
        let tmp = path.with_extension("json.tmp");
        let bytes = serde_json::to_vec(self)
            .map_err(|e| AtlasError::Metadata(format!("cannot serialize statistics: {e}")))?;
        let write = || -> std::io::Result<()> {
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()
        };
        if let Err(e) = write() {
            let _ = std::fs::remove_file(&tmp);
            return Err(AtlasError::io(&tmp, e));
        }
        std::fs::rename(&tmp, &path).map_err(|e| AtlasError::io(&path, e))
    }
}

/// The statistics to use: the saved ones while fresh, else fetched from
/// Flathub and saved; when fetching fails, the saved ones however old.
/// `None` when neither is available. `dir` is the cache directory.
pub async fn load_or_fetch(dir: Option<PathBuf>) -> Option<FlathubStats> {
    let saved = match dir.clone() {
        Some(dir) => tokio::task::spawn_blocking(move || FlathubStats::load(&dir))
            .await
            .ok()
            .flatten(),
        None => None,
    };
    if let Some(stats) = saved.as_ref().filter(|s| s.is_fresh(SystemTime::now())) {
        return Some(stats.clone());
    }
    let fetched = match client() {
        Ok(client) => fetch(&client, API, SystemTime::now()).await,
        Err(e) => Err(e),
    };
    match fetched {
        Ok(stats) => {
            if let Some(dir) = dir {
                let copy = stats.clone();
                let stored = tokio::task::spawn_blocking(move || copy.store(&dir)).await;
                match stored {
                    Ok(Err(e)) => eprintln!("atlas: saving Flathub statistics: {e}"),
                    Err(e) => eprintln!("atlas: saving Flathub statistics: {e}"),
                    Ok(Ok(())) => {}
                }
            }
            Some(stats)
        }
        Err(e) => {
            eprintln!("atlas: Flathub statistics: {e}");
            saved
        }
    }
}

fn client() -> Result<reqwest::Client> {
    crate::net::client_builder()
        .timeout(TIMEOUT)
        .build()
        .map_err(|e| AtlasError::Network(format!("cannot create HTTP client: {e}")))
}

/// Larger answers are refused (the real ones are well below 1 MB).
const MAX_SIZE: u64 = 16 * 1024 * 1024;

#[derive(Deserialize)]
struct Hits {
    hits: Vec<Hit>,
}

#[derive(Deserialize)]
struct Hit {
    app_id: String,
    #[serde(default)]
    installs_last_month: Option<u64>,
}

#[derive(Deserialize)]
struct WeekPicks {
    apps: Vec<WeekPick>,
}

#[derive(Deserialize)]
struct WeekPick {
    app_id: String,
    #[serde(default)]
    position: u32,
}

#[derive(Deserialize)]
struct DayPick {
    app_id: String,
}

/// Fetches the statistics from the API at `base`. The popular list is
/// required; trending apps and editor picks are left empty when they fail.
pub async fn fetch(client: &reqwest::Client, base: &str, now: SystemTime) -> Result<FlathubStats> {
    let date = iso_date(now);
    let popular = format!("{base}/collection/popular?page=1&per_page={POPULAR_COUNT}");
    let trending = format!("{base}/collection/trending?page=1&per_page={TRENDING_COUNT}");
    let day = format!("{base}/app-picks/app-of-the-day/{date}");
    let week = format!("{base}/app-picks/apps-of-the-week/{date}");
    let (popular, trending, day, week) = tokio::join!(
        get_json::<Hits>(client, &popular),
        get_json::<Hits>(client, &trending),
        get_json::<DayPick>(client, &day),
        get_json::<WeekPicks>(client, &week),
    );
    let installs = popular?
        .hits
        .into_iter()
        .filter_map(|hit| Some((hit.app_id, hit.installs_last_month?)))
        .collect();
    let optional = |what: &str, e: &AtlasError| eprintln!("atlas: Flathub {what}: {e}");
    let trending = trending
        .inspect_err(|e| optional("trending apps", e))
        .map(|t| t.hits.into_iter().map(|h| h.app_id).collect())
        .unwrap_or_default();
    let mut picks: Vec<String> = Vec::new();
    match day {
        Ok(pick) => picks.push(pick.app_id),
        Err(e) => optional("app of the day", &e),
    }
    match week {
        Ok(mut week) => {
            week.apps.sort_by_key(|p| p.position);
            for pick in week.apps {
                if !picks.contains(&pick.app_id) {
                    picks.push(pick.app_id);
                }
            }
        }
        Err(e) => optional("apps of the week", &e),
    }
    Ok(FlathubStats::new(installs, trending, picks))
}

async fn get_json<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
) -> Result<T> {
    let network = |e: reqwest::Error| AtlasError::Network(format!("{url}: {e}"));
    let response = client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(network)?;
    let bytes = crate::net::read_body(response, MAX_SIZE).await?;
    serde_json::from_slice(&bytes).map_err(|e| AtlasError::Metadata(format!("{url}: {e}")))
}

/// `YYYY-MM-DD` of `time` in UTC.
fn iso_date(time: SystemTime) -> String {
    let secs = time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (y, m, d) = civil_from_days((secs / 86_400) as i64);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Calendar date of a day count since 1970-01-01 (H. Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Package;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn stats() -> FlathubStats {
        let installs = [("big".to_owned(), 99_999), ("small".to_owned(), 99)]
            .into_iter()
            .collect();
        FlathubStats::new(installs, vec!["small".into()], vec!["pick".into()])
    }

    #[test]
    fn popularity_is_log_scaled() {
        let stats = stats();
        assert_eq!(stats.popularity("big"), Some(1.0));
        let small = stats.popularity("small").unwrap();
        assert!((small - 0.4).abs() < 0.01, "{small}");
        assert_eq!(stats.popularity("other"), None);
    }

    #[test]
    fn apply_sets_flatpak_popularity_and_picks() {
        let mut flatpak = App::from_package(Package::new(PackageFormat::Flatpak, "big", "Big"));
        flatpak
            .packages
            .push(Package::new(PackageFormat::Snap, "big", "Big"));
        let pick = App::from_package(Package::new(PackageFormat::Flatpak, "pick", "Pick"));
        let mut apps = vec![flatpak, pick];
        stats().apply(&mut apps);
        assert_eq!(apps[0].packages[0].popularity, Some(1.0));
        assert_eq!(apps[0].packages[0].installs, Some(99_999));
        assert_eq!(apps[0].packages[1].popularity, None);
        assert!(!apps[0].packages[0].featured);
        assert!(apps[1].packages[0].featured);
        assert_eq!(apps[1].packages[0].popularity, None);
    }

    #[test]
    fn freshness() {
        let mut stats = stats();
        stats.saved_at = 1_000_000;
        let saved = UNIX_EPOCH + Duration::from_secs(1_000_000);
        assert!(stats.is_fresh(saved + Duration::from_secs(60)));
        assert!(!stats.is_fresh(saved + MAX_AGE));
    }

    #[test]
    fn store_and_load() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(FlathubStats::load(dir.path()), None);
        let stats = stats();
        stats.store(dir.path()).unwrap();
        assert_eq!(FlathubStats::load(dir.path()), Some(stats));
        std::fs::write(FlathubStats::path(dir.path()), b"{\"schema\":99}").unwrap();
        assert_eq!(FlathubStats::load(dir.path()), None);
    }

    #[test]
    fn dates() {
        assert_eq!(iso_date(UNIX_EPOCH), "1970-01-01");
        let day = |d: u64| iso_date(UNIX_EPOCH + Duration::from_secs(d * 86_400 + 3600));
        assert_eq!(day(11_016), "2000-02-29");
        assert_eq!(day(20_807), "2026-12-20");
    }

    /// Serves `routes` (path → JSON body; others 404) on a local port.
    async fn fake_api(routes: Vec<(&'static str, &'static str)>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = vec![0; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = request.split_whitespace().nth(1).unwrap_or_default();
                let found = routes.iter().find(|(p, _)| path.starts_with(p));
                let (status, body) = match found {
                    Some((_, body)) => ("200 OK", *body),
                    None => ("404 Not Found", "{}"),
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        base
    }

    #[tokio::test(flavor = "current_thread")]
    async fn fetch_reads_every_list() {
        let base = fake_api(vec![
            (
                "/collection/popular",
                r#"{"hits":[{"app_id":"a","installs_last_month":10},{"app_id":"b"}]}"#,
            ),
            ("/collection/trending", r#"{"hits":[{"app_id":"t"}]}"#),
            ("/app-picks/app-of-the-day/", r#"{"app_id":"d","day":"x"}"#),
            (
                "/app-picks/apps-of-the-week/",
                r#"{"apps":[{"app_id":"w2","position":2},{"app_id":"d","position":3},{"app_id":"w1","position":1}]}"#,
            ),
        ])
        .await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let stats = fetch(&client, &base, SystemTime::now()).await.unwrap();
        assert_eq!(stats.installs, [("a".to_owned(), 10)].into_iter().collect());
        assert_eq!(stats.trending, ["t"]);
        assert_eq!(stats.picks, ["d", "w1", "w2"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn fetch_needs_only_the_popular_list() {
        let base = fake_api(vec![(
            "/collection/popular",
            r#"{"hits":[{"app_id":"a","installs_last_month":1}]}"#,
        )])
        .await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let stats = fetch(&client, &base, SystemTime::now()).await.unwrap();
        assert!(stats.trending.is_empty() && stats.picks.is_empty());

        let base = fake_api(Vec::new()).await;
        assert!(fetch(&client, &base, SystemTime::now()).await.is_err());
    }
}
