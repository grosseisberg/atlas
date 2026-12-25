//! AppImage update information (the `.upd_info` ELF section).
//!
//! Supported transports, from the AppImage specification:
//! - `zsync|<url of .zsync file>`
//! - `gh-releases-zsync|<owner>|<repo>|<tag or "latest">|<.zsync file name pattern>`
//!
//! An update is available when the SHA-1 published in the `.zsync` file differs
//! from the SHA-1 of the local file (see `zsync` for the delta download).
//!
//! For AppImages without (usable) update information the user can set a
//! source by hand ([`UpdateInfo::from_user_input`]): a GitHub repository, a
//! `.zsync` address or one of the strings above. A repository without `.zsync`
//! files is stored as the Atlas-only `gh-releases-appimage|<owner>|<repo>`.

use serde::Deserialize;

use crate::appimage::invalid;
use crate::error::Result;

/// Parsed update information.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateInfo {
    Zsync {
        url: String,
    },
    GitHub {
        owner: String,
        repo: String,
        tag: String,
        pattern: String,
    },
    /// The newest GitHub release's `.AppImage` for this machine, downloaded
    /// whole; newer when its release differs from the installed one.
    GitHubAppImage {
        owner: String,
        repo: String,
    },
}

impl UpdateInfo {
    /// Parses the `.upd_info` string; `None` for unknown or malformed transports.
    pub fn parse(text: &str) -> Option<Self> {
        let parts: Vec<&str> = text.trim().split('|').collect();
        match parts.as_slice() {
            ["zsync", url] if !url.is_empty() => Some(Self::Zsync {
                url: (*url).to_owned(),
            }),
            ["gh-releases-zsync", owner, repo, tag, pattern]
                if [owner, repo, tag, pattern].iter().all(|p| !p.is_empty()) =>
            {
                Some(Self::GitHub {
                    owner: (*owner).to_owned(),
                    repo: (*repo).to_owned(),
                    tag: (*tag).to_owned(),
                    pattern: (*pattern).to_owned(),
                })
            }
            ["gh-releases-appimage", owner, repo] if !owner.is_empty() && !repo.is_empty() => {
                Some(Self::GitHubAppImage {
                    owner: (*owner).to_owned(),
                    repo: (*repo).to_owned(),
                })
            }
            _ => None,
        }
    }

    /// Whether updates would come over HTTPS. The checksum of an update is
    /// published beside it, so only the connection vouches for both (ADR-058).
    pub fn is_secure(&self) -> bool {
        match self {
            Self::Zsync { url } => {
                reqwest::Url::parse(url).is_ok_and(|url| url.scheme() == "https")
            }
            Self::GitHub { .. } | Self::GitHubAppImage { .. } => true,
        }
    }

    /// Turns what the user typed as update source into the stored update
    /// information string: a GitHub repository address, an address of a
    /// `.zsync` file, or update information as above. `None` when it is none
    /// of these or not an HTTPS address.
    pub fn from_user_input(input: &str) -> Option<String> {
        let input = input.trim();
        if let Some(repo) = github_address(input) {
            return repo.map(|(owner, repo)| format!("gh-releases-appimage|{owner}|{repo}"));
        }
        zsync_address(input).or_else(|| {
            Self::parse(input)
                .filter(Self::is_secure)
                .map(|_| input.to_owned())
        })
    }

    /// GitHub API path of the release to look at (relative to the API base).
    pub fn release_path(&self) -> Option<String> {
        match self {
            Self::Zsync { .. } => None,
            Self::GitHubAppImage { owner, repo } => {
                Some(format!("/repos/{owner}/{repo}/releases/latest"))
            }
            Self::GitHub {
                owner, repo, tag, ..
            } => Some(if tag == "latest" {
                format!("/repos/{owner}/{repo}/releases/latest")
            } else {
                format!("/repos/{owner}/{repo}/releases/tags/{tag}")
            }),
        }
    }
}

/// Owner and repository of a GitHub address (`https://github.com/<owner>/<repo>…`,
/// scheme and `www.` optional). `None` when the input is no GitHub address,
/// `Some(None)` when it is one without a valid repository.
fn github_address(input: &str) -> Option<Option<(&str, &str)>> {
    let rest = ["https://", "http://", ""]
        .iter()
        .find_map(|scheme| input.strip_prefix(scheme))
        .and_then(|r| r.strip_prefix("www.").or(Some(r)))
        .and_then(|r| r.strip_prefix("github.com/"))?;
    let mut parts = rest.split(['/', '?', '#']).filter(|p| !p.is_empty());
    Some(
        parts
            .next()
            .zip(parts.next())
            .and_then(|(o, r)| repo_parts(o, r)),
    )
}

/// Checks a GitHub owner and repository name (a `.git` suffix is dropped).
fn repo_parts<'a>(owner: &'a str, repo: &'a str) -> Option<(&'a str, &'a str)> {
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    let valid = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    (valid(owner) && valid(repo)).then_some((owner, repo))
}

/// Stored form of an HTTPS address of a `.zsync` file.
fn zsync_address(input: &str) -> Option<String> {
    let url = reqwest::Url::parse(input).ok()?;
    (url.scheme() == "https" && url.path().ends_with(".zsync")).then(|| format!("zsync|{input}"))
}

/// Where the user wants updates of an AppImage to come from, as offered on
/// its detail page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    /// The update information the developer put into the file.
    Builtin,
    /// The newest release of a GitHub repository.
    GitHub,
    /// The address of a `.zsync` file (or update information typed as is).
    Address,
}

impl SourceKind {
    /// Kind of a stored user source (`None`: the file's own information) and
    /// the text for its field.
    pub fn of_stored(stored: Option<&str>) -> (Self, String) {
        let Some(stored) = stored else {
            return (Self::Builtin, String::new());
        };
        let parts: Vec<&str> = stored.split('|').collect();
        match parts.as_slice() {
            ["gh-releases-appimage", owner, repo] => (Self::GitHub, format!("{owner}/{repo}")),
            ["zsync", url] => (Self::Address, (*url).to_owned()),
            _ => (Self::Address, stored.to_owned()),
        }
    }

    /// Stored form of what the user typed for this kind; `None` when the text
    /// does not fit it. Always the empty string for [`SourceKind::Builtin`].
    pub fn stored(self, input: &str) -> Option<String> {
        let input = input.trim();
        match self {
            Self::Builtin => Some(String::new()),
            Self::GitHub => {
                let repo = github_address(input).unwrap_or_else(|| {
                    let mut parts = input.split('/');
                    match (parts.next(), parts.next(), parts.next()) {
                        (Some(owner), Some(repo), None) => repo_parts(owner, repo),
                        _ => None,
                    }
                })?;
                Some(format!("gh-releases-appimage|{}|{}", repo.0, repo.1))
            }
            Self::Address => zsync_address(input).or_else(|| {
                UpdateInfo::parse(input)
                    .filter(|info| {
                        info.is_secure() && !matches!(info, UpdateInfo::GitHubAppImage { .. })
                    })
                    .map(|_| input.to_owned())
            }),
        }
    }
}

/// A GitHub release (only the fields Atlas uses).
#[derive(Debug, Clone, Deserialize)]
pub struct Release {
    #[serde(default)]
    pub tag_name: Option<String>,
    #[serde(default)]
    pub assets: Vec<Asset>,
}

/// A file attached to a release.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Asset {
    pub name: String,
    pub browser_download_url: String,
}

pub fn parse_release(json: &[u8]) -> Result<Release> {
    serde_json::from_slice(json).map_err(|e| invalid(format!("invalid GitHub release: {e}")))
}

/// URL of the first asset whose name matches `pattern` (`*` and `?` wildcards).
pub fn find_asset<'a>(release: &'a Release, pattern: &str) -> Option<&'a str> {
    release
        .assets
        .iter()
        .find(|a| glob_match(pattern, &a.name))
        .map(|a| a.browser_download_url.as_str())
}

/// Names of each architecture in release file names.
const ARCH_NAMES: [(&str, &[&str]); 4] = [
    ("x86_64", &["x86_64", "x86-64", "amd64", "x64"]),
    ("aarch64", &["aarch64", "arm64"]),
    ("arm", &["armhf", "armv7", "armv7l"]),
    ("x86", &["i386", "i686"]),
];

/// The `.AppImage` file of a release for the architecture `arch` (as in
/// `std::env::consts::ARCH`): one naming it, else one naming no architecture.
pub fn find_appimage_asset<'a>(release: &'a Release, arch: &str) -> Option<&'a Asset> {
    let appimages: Vec<&Asset> = release
        .assets
        .iter()
        .filter(|a| a.name.to_ascii_lowercase().ends_with(".appimage"))
        .collect();
    let names = |a: &Asset, wanted: bool| {
        let name = a.name.to_ascii_lowercase();
        ARCH_NAMES
            .iter()
            .filter(|(key, _)| (*key == arch) == wanted)
            .any(|(_, names)| names.iter().any(|n| name.contains(n)))
    };
    appimages
        .iter()
        .find(|a| names(a, true))
        .or_else(|| appimages.iter().find(|a| !names(a, false)))
        .copied()
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pattern.chars().collect(), text.chars().collect());
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

/// The header of a `.zsync` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZsyncHeader {
    /// SHA-1 of the target file, lowercase hex.
    pub sha1: String,
    /// Absolute download URL of the target file.
    pub url: String,
    /// Target file name, if given.
    pub filename: Option<String>,
    /// Block table for delta downloads, if the file has a valid one.
    pub delta: Option<super::zsync::ControlFile>,
}

/// Parses the text header of a `.zsync` file fetched from `zsync_url`.
pub fn parse_zsync(body: &[u8], zsync_url: &str) -> Result<ZsyncHeader> {
    let end = body
        .windows(2)
        .position(|w| w == b"\n\n")
        .unwrap_or(body.len());
    let head = String::from_utf8_lossy(&body[..end]);
    let mut sha1 = None;
    let mut url = None;
    let mut filename = None;
    for line in head.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim().to_owned();
        match key.trim() {
            "SHA-1" => sha1 = Some(value.to_ascii_lowercase()),
            "URL" => url = Some(value),
            "Filename" => filename = Some(value),
            _ => {}
        }
    }
    let sha1 = sha1
        .filter(|s| s.len() == 40 && s.chars().all(|c| c.is_ascii_hexdigit()))
        .ok_or_else(|| invalid("zsync file has no valid SHA-1"))?;
    let base = reqwest::Url::parse(zsync_url)
        .map_err(|e| invalid(format!("invalid zsync URL {zsync_url}: {e}")))?;
    let relative = url
        .or_else(|| filename.clone())
        .ok_or_else(|| invalid("zsync file names no download URL"))?;
    let url = base
        .join(&relative)
        .map_err(|e| invalid(format!("invalid download URL {relative}: {e}")))?;
    // An HTTPS control file must not lead to an unprotected download.
    if url.scheme() != "https" && (url.scheme() != "http" || base.scheme() == "https") {
        return Err(invalid(format!("unsupported download URL {url}")));
    }
    Ok(ZsyncHeader {
        sha1,
        url: url.to_string(),
        filename,
        delta: super::zsync::ControlFile::parse(body),
    })
}

/// Version named by a release tag such as `v1.5.3`; `None` for tags that are
/// not versions (`continuous`, `latest`, `nightly`).
pub fn version_from_tag(tag: &str) -> Option<String> {
    let tag = tag.trim();
    let version = tag.strip_prefix(['v', 'V']).unwrap_or(tag);
    looks_like_version(version).then(|| version.to_owned())
}

/// Version embedded in an AppImage file name, e.g. `Obsidian-1.5.3.AppImage`
/// or `Joplin-3.0.15-x86_64.AppImage`. Architecture names are skipped.
pub fn version_from_filename(name: &str) -> Option<String> {
    const ARCHES: [&str; 8] = [
        "x86_64", "amd64", "aarch64", "arm64", "armhf", "i386", "i686", "x86",
    ];
    let stem = name.trim_end_matches(".zsync");
    let stem = stem
        .strip_suffix(".AppImage")
        .or_else(|| stem.strip_suffix(".appimage"))
        .unwrap_or(stem);
    // Architectures go first: `x86_64` would split into a "64" token.
    let mut stem = stem.to_owned();
    for arch in ARCHES {
        stem = stem.replace(arch, " ");
    }
    stem.split(['-', '_', ' ']).find_map(version_from_tag)
}

fn looks_like_version(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_digit())
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '~'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_update_info() {
        assert_eq!(
            UpdateInfo::parse("zsync|https://x.org/a.zsync"),
            Some(UpdateInfo::Zsync {
                url: "https://x.org/a.zsync".into()
            })
        );
        let gh =
            UpdateInfo::parse("gh-releases-zsync|jane|cool|latest|Cool-*x86_64.AppImage.zsync")
                .unwrap();
        assert_eq!(
            gh.release_path().as_deref(),
            Some("/repos/jane/cool/releases/latest")
        );
        let tagged = UpdateInfo::parse("gh-releases-zsync|a|b|continuous|*.zsync").unwrap();
        assert_eq!(
            tagged.release_path().as_deref(),
            Some("/repos/a/b/releases/tags/continuous")
        );
        assert_eq!(UpdateInfo::parse("pling-v1-zsync|123|x"), None);
        assert_eq!(
            UpdateInfo::parse("gh-releases-appimage|jane|cool"),
            Some(UpdateInfo::GitHubAppImage {
                owner: "jane".into(),
                repo: "cool".into()
            })
        );
        assert_eq!(UpdateInfo::parse("zsync|"), None);
        assert_eq!(UpdateInfo::parse(""), None);
    }

    #[test]
    fn globbing() {
        assert!(glob_match(
            "Cool-*x86_64.AppImage.zsync",
            "Cool-1.2-x86_64.AppImage.zsync"
        ));
        assert!(!glob_match(
            "Cool-*x86_64.AppImage.zsync",
            "Cool-1.2-arm64.AppImage.zsync"
        ));
        assert!(glob_match("a?c*", "abc"));
        assert!(!glob_match("abc", "abcd"));
    }

    #[test]
    fn finds_asset() {
        let release = parse_release(
            br#"{"assets":[{"name":"x.AppImage","browser_download_url":"u1"},
                {"name":"x.AppImage.zsync","browser_download_url":"u2"}]}"#,
        )
        .unwrap();
        assert_eq!(find_asset(&release, "*.zsync"), Some("u2"));
        assert_eq!(find_asset(&release, "*.deb"), None);
    }

    #[test]
    fn versions_from_tags_and_file_names() {
        assert_eq!(version_from_tag("v1.5.3").as_deref(), Some("1.5.3"));
        assert_eq!(version_from_tag("2.0").as_deref(), Some("2.0"));
        assert_eq!(version_from_tag("continuous"), None);
        assert_eq!(version_from_tag("latest"), None);
        assert_eq!(
            version_from_filename("Obsidian-1.5.3.AppImage").as_deref(),
            Some("1.5.3")
        );
        assert_eq!(
            version_from_filename("Joplin-3.0.15-x86_64.AppImage.zsync").as_deref(),
            Some("3.0.15")
        );
        assert_eq!(
            version_from_filename("tool_v0.9.1_amd64.AppImage").as_deref(),
            Some("0.9.1")
        );
        assert_eq!(version_from_filename("appimagetool-x86_64.AppImage"), None);
        assert_eq!(
            version_from_filename("Cool-2.AppImage").as_deref(),
            Some("2")
        );
    }

    #[test]
    fn reads_user_input() {
        let input = UpdateInfo::from_user_input;
        for repo in [
            "https://github.com/Heroic-Games-Launcher/HeroicGamesLauncher",
            "github.com/Heroic-Games-Launcher/HeroicGamesLauncher/releases",
            " https://www.github.com/Heroic-Games-Launcher/HeroicGamesLauncher.git ",
        ] {
            assert_eq!(
                input(repo).as_deref(),
                Some("gh-releases-appimage|Heroic-Games-Launcher|HeroicGamesLauncher"),
                "{repo}"
            );
        }
        assert_eq!(
            input("https://dl.example.org/cool/Cool-latest.AppImage.zsync").as_deref(),
            Some("zsync|https://dl.example.org/cool/Cool-latest.AppImage.zsync")
        );
        assert_eq!(
            input("gh-releases-zsync|a|b|latest|*.zsync").as_deref(),
            Some("gh-releases-zsync|a|b|latest|*.zsync")
        );
        for bad in [
            "",
            "https://github.com/onlyowner",
            "https://x.org/Cool.AppImage",
            "http://x.org/Cool.AppImage.zsync",
            "zsync|http://x.org/Cool.AppImage.zsync",
            "hello",
        ] {
            assert_eq!(input(bad), None, "{bad}");
        }
    }

    #[test]
    fn source_kinds() {
        assert_eq!(
            SourceKind::of_stored(None),
            (SourceKind::Builtin, String::new())
        );
        assert_eq!(
            SourceKind::of_stored(Some("gh-releases-appimage|jane|cool")),
            (SourceKind::GitHub, "jane/cool".into())
        );
        assert_eq!(
            SourceKind::of_stored(Some("zsync|https://x.org/a.zsync")),
            (SourceKind::Address, "https://x.org/a.zsync".into())
        );
        assert_eq!(
            SourceKind::of_stored(Some("gh-releases-zsync|a|b|latest|*.zsync")),
            (
                SourceKind::Address,
                "gh-releases-zsync|a|b|latest|*.zsync".into()
            )
        );

        let github = |text| SourceKind::GitHub.stored(text);
        for text in [
            " jane/cool ",
            "https://github.com/jane/cool/releases",
            "github.com/jane/cool.git",
        ] {
            assert_eq!(
                github(text).as_deref(),
                Some("gh-releases-appimage|jane|cool"),
                "{text}"
            );
        }
        for bad in [
            "",
            "jane",
            "jane/cool/x",
            "https://github.com/jane",
            "https://x.org/a.zsync",
            "ja ne/cool",
        ] {
            assert_eq!(github(bad), None, "{bad}");
        }

        let address = |text| SourceKind::Address.stored(text);
        assert_eq!(
            address("https://x.org/a.zsync").as_deref(),
            Some("zsync|https://x.org/a.zsync")
        );
        assert_eq!(
            address("gh-releases-zsync|a|b|latest|*.zsync").as_deref(),
            Some("gh-releases-zsync|a|b|latest|*.zsync")
        );
        for bad in [
            "",
            "jane/cool",
            "https://x.org/a.AppImage",
            "http://x.org/a.zsync",
            "zsync|http://x.org/a.zsync",
            "gh-releases-appimage|a|b",
        ] {
            assert_eq!(address(bad), None, "{bad}");
        }
        assert_eq!(SourceKind::Builtin.stored("x").as_deref(), Some(""));
    }

    #[test]
    fn finds_the_appimage_for_this_machine() {
        let release = |names: &[&str]| Release {
            tag_name: None,
            assets: names
                .iter()
                .map(|n| Asset {
                    name: (*n).into(),
                    browser_download_url: format!("u/{n}"),
                })
                .collect(),
        };
        let heroic = release(&[
            "Heroic-2.22.4-linux-arm64.AppImage",
            "Heroic-2.22.4-linux-amd64.deb",
            "Heroic-2.22.4-linux-x86_64.AppImage",
        ]);
        let name = |r, arch| find_appimage_asset(r, arch).map(|a| a.name.clone());
        assert_eq!(
            name(&heroic, "x86_64").as_deref(),
            Some("Heroic-2.22.4-linux-x86_64.AppImage")
        );
        assert_eq!(
            name(&heroic, "aarch64").as_deref(),
            Some("Heroic-2.22.4-linux-arm64.AppImage")
        );
        // A file without an architecture is taken when none names this one.
        let plain = release(&["Cool-1.0-arm64.AppImage", "Cool-1.0.AppImage"]);
        assert_eq!(name(&plain, "x86_64").as_deref(), Some("Cool-1.0.AppImage"));
        assert_eq!(name(&release(&["Cool-arm64.AppImage"]), "x86_64"), None);
    }

    #[test]
    fn parses_zsync_header() {
        let body = b"zsync: 0.6.2\nFilename: Cool-2.AppImage\nMTime: x\nBlocksize: 2048\n\
            Length: 10\nURL: Cool-2.AppImage\nSHA-1: 0123456789ABCDEF0123456789abcdef01234567\n\n\x00\x01binary";
        let header = parse_zsync(body, "https://dl.example.com/rel/Cool.zsync").unwrap();
        assert_eq!(header.sha1, "0123456789abcdef0123456789abcdef01234567");
        assert_eq!(header.url, "https://dl.example.com/rel/Cool-2.AppImage");
        assert_eq!(header.filename.as_deref(), Some("Cool-2.AppImage"));

        let absolute = b"SHA-1: 0123456789abcdef0123456789abcdef01234567\nURL: https://o.org/f\n\n";
        assert_eq!(
            parse_zsync(absolute, "https://x.org/a.zsync").unwrap().url,
            "https://o.org/f"
        );
        assert!(parse_zsync(b"URL: f\n\n", "https://x.org/a").is_err());
        let file_scheme =
            b"SHA-1: 0123456789abcdef0123456789abcdef01234567\nURL: file:///etc/passwd\n\n";
        assert!(parse_zsync(file_scheme, "https://x.org/a").is_err());
        let downgrade = b"SHA-1: 0123456789abcdef0123456789abcdef01234567\nURL: http://x.org/f\n\n";
        assert!(parse_zsync(downgrade, "https://x.org/a").is_err());
    }
}
