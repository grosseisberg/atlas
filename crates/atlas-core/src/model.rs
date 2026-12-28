//! Common data model shared by all backends.

use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// A supported package format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PackageFormat {
    Flatpak,
    Snap,
    /// Debian packages from the system's APT repositories.
    Apt,
    /// RPM packages from Fedora's repositories.
    Rpm,
}

impl PackageFormat {
    /// Every supported format, in the default priority order.
    pub const ALL: [PackageFormat; 4] = [Self::Flatpak, Self::Snap, Self::Apt, Self::Rpm];

    /// Lowercase identifier used in the config file.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Flatpak => "flatpak",
            Self::Snap => "snap",
            Self::Apt => "apt",
            Self::Rpm => "rpm",
        }
    }

    /// Human-readable name for the UI.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Flatpak => "Flatpak",
            Self::Snap => "Snap",
            Self::Apt => "APT",
            Self::Rpm => "RPM",
        }
    }

    /// Whether these are the distribution's own packages, which exist only on
    /// some systems and are managed through PackageKit.
    pub fn is_native(self) -> bool {
        matches!(self, Self::Apt | Self::Rpm)
    }
}

impl fmt::Display for PackageFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.display_name())
    }
}

/// Where an icon can be loaded from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Icon {
    /// Remote image URL.
    Remote(String),
    /// Image file on disk.
    Local(PathBuf),
    /// Name in the current icon theme.
    Themed(String),
}

/// Screenshots kept per package; stores rarely ship more and the detail page
/// should not download dozens of images.
pub const MAX_SCREENSHOTS: usize = 10;
/// Image width Atlas prefers for screenshots: the detail page shows them at
/// about 670 logical pixels, which needs twice that on HiDPI screens.
pub const SCREENSHOT_WIDTH: u32 = 1248;

/// A screenshot of an app, as published by its store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Screenshot {
    /// Remote image URL, sized for the detail page.
    pub url: String,
    pub caption: Option<String>,
    /// The original, full-size image for the screenshot viewer; only set
    /// when it differs from `url`.
    #[serde(default)]
    pub source: Option<String>,
}

impl Screenshot {
    /// Image to show when the screenshot is viewed full size.
    pub fn full_url(&self) -> &str {
        self.source.as_deref().unwrap_or(&self.url)
    }
}

/// Picks the image to show from the sizes a store offers, given as
/// `(width, url)` (`0` when unknown): the smallest one at least
/// [`SCREENSHOT_WIDTH`] wide, else the widest. Images of unknown width are
/// only used when nothing else is offered.
pub fn best_screenshot_image<'a>(
    images: impl IntoIterator<Item = (u32, &'a str)>,
) -> Option<&'a str> {
    let images: Vec<(u32, &str)> = images.into_iter().filter(|(_, u)| !u.is_empty()).collect();
    images
        .iter()
        .filter(|(w, _)| *w >= SCREENSHOT_WIDTH)
        .min_by_key(|(w, _)| *w)
        .or_else(|| images.iter().max_by_key(|(w, _)| *w))
        .map(|(_, url)| *url)
}

/// Installation state of a package.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum InstallState {
    #[default]
    NotInstalled,
    Installed {
        version: Option<String>,
    },
    UpdateAvailable {
        installed: Option<String>,
        available: Option<String>,
    },
}

impl InstallState {
    pub fn is_installed(&self) -> bool {
        !matches!(self, Self::NotInstalled)
    }
}

/// One member of a grouped Debian update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageChange {
    pub name: String,
    pub arch: String,
    pub installed: Option<String>,
    pub available: String,
}

/// A pending update of something that is not an app of its own, e.g. a
/// Flatpak runtime that apps run on (see ADR-029).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemUpdate {
    /// Id to pass to `Backend::update`, e.g. the full Flatpak ref
    /// `runtime/org.gnome.Platform/x86_64/50`.
    pub update_id: String,
    /// Members of a grouped update, empty for an individual component.
    pub packages: Vec<PackageChange>,
    /// Name shown, e.g. `org.gnome.Platform`.
    pub id: String,
    /// Branch or channel, e.g. `50`; may be empty.
    pub branch: String,
    /// Version offered, when the backend knows it.
    pub version: Option<String>,
}

/// An installed component nothing uses any more, e.g. a Flatpak runtime
/// left behind by a removed app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnusedComponent {
    /// Name shown, e.g. `org.gnome.Platform`.
    pub id: String,
    /// Branch, e.g. `49`; may be empty.
    pub branch: String,
    /// Installed size in bytes, when known.
    pub size: Option<u64>,
}

/// One application as offered by a single backend.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Package {
    pub format: PackageFormat,
    /// Backend-specific id (e.g. `org.mozilla.firefox`, `firefox`).
    pub id: String,
    pub name: String,
    pub summary: String,
    pub description: String,
    pub icon: Option<Icon>,
    pub version: Option<String>,
    pub developer: Option<String>,
    /// Publisher identity is verified by the store (Flathub / Snap Store).
    pub verified: bool,
    pub license: Option<String>,
    pub homepage: Option<String>,
    /// Download size in bytes.
    pub download_size: Option<u64>,
    pub categories: Vec<String>,
    pub keywords: Vec<String>,
    /// Store screenshots, default first.
    #[serde(default)]
    pub screenshots: Vec<Screenshot>,
    /// Popularity normalized to `0.0..=1.0`, if the backend provides it.
    pub popularity: Option<f32>,
    /// Picked by the store's editors (Snap Store "featured" section, Flathub
    /// apps of the week), for the discover page.
    #[serde(default)]
    pub featured: bool,
    /// Users of the package: monthly installs on Flathub, regular users in
    /// Debian's popularity contest for APT. Ranks the discover page.
    #[serde(default)]
    pub installs: Option<u64>,
    /// Position in the store's own order, `0` first: the best position of a
    /// snap in the Snap Store sections, which list popular snaps first.
    #[serde(default)]
    pub store_rank: Option<u32>,
    pub state: InstallState,
    /// Part of the base system (e.g. an essential Debian package): Atlas
    /// does not offer to remove it.
    #[serde(default)]
    pub system: bool,
    /// No store metadata (an APT package without AppStream data, e.g. a
    /// library or a command line tool): search only matches its name.
    #[serde(default)]
    pub bare: bool,
    /// Left out of the catalog, e.g. a library: only its full name finds it
    /// (`Backend::find`).
    #[serde(default)]
    pub hidden: bool,
    /// Installed on the user's request: for APT, neither pulled in as a
    /// dependency nor part of the base system. Lets the installed page list
    /// bare programs the user chose (e.g. `fastfetch`) but not the rest.
    #[serde(default)]
    pub manual: bool,
}

impl Package {
    /// Creates a package with only the required fields set.
    pub fn new(format: PackageFormat, id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            format,
            id: id.into(),
            name: name.into(),
            summary: String::new(),
            description: String::new(),
            icon: None,
            version: None,
            developer: None,
            verified: false,
            license: None,
            homepage: None,
            download_size: None,
            categories: Vec::new(),
            keywords: Vec::new(),
            screenshots: Vec::new(),
            popularity: None,
            featured: false,
            installs: None,
            store_rank: None,
            state: InstallState::NotInstalled,
            system: false,
            bare: false,
            hidden: false,
            manual: false,
        }
    }
}

/// An application merged across formats: one card in the UI.
#[derive(Debug, Clone, PartialEq)]
pub struct App {
    /// Stable identifier: `<format>:<id>` of the first (most preferred) package.
    pub key: String,
    pub name: String,
    pub summary: String,
    /// Available packages, at most one per format.
    pub packages: Vec<Package>,
}

impl App {
    /// Creates an app from its first known package.
    pub fn from_package(package: Package) -> Self {
        Self {
            key: format!("{}:{}", package.format.as_str(), package.id),
            name: package.name.clone(),
            summary: package.summary.clone(),
            packages: vec![package],
        }
    }

    /// Formats this app is available in.
    pub fn formats(&self) -> impl Iterator<Item = PackageFormat> + '_ {
        self.packages.iter().map(|p| p.format)
    }

    /// Package for a specific format, if available.
    pub fn package(&self, format: PackageFormat) -> Option<&Package> {
        self.packages.iter().find(|p| p.format == format)
    }

    /// Whether the app is installed in any format.
    pub fn is_installed(&self) -> bool {
        self.packages.iter().any(|p| p.state.is_installed())
    }

    /// The package to offer first, following the given format priority.
    /// Formats missing from `priority` are considered last.
    pub fn preferred<'a>(&'a self, priority: &[PackageFormat]) -> Option<&'a Package> {
        self.packages.iter().min_by_key(|p| {
            priority
                .iter()
                .position(|f| *f == p.format)
                .unwrap_or(usize::MAX)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app_with(formats: &[PackageFormat]) -> App {
        let mut iter = formats.iter().map(|f| Package::new(*f, "id", "Name"));
        let mut app = App::from_package(iter.next().expect("at least one format"));
        app.packages.extend(iter);
        app
    }

    #[test]
    fn preferred_follows_priority() {
        let app = app_with(&[PackageFormat::Flatpak, PackageFormat::Snap]);
        let pick = app.preferred(&[PackageFormat::Snap, PackageFormat::Flatpak]);
        assert_eq!(pick.map(|p| p.format), Some(PackageFormat::Snap));
    }

    #[test]
    fn preferred_falls_back_to_unlisted_format() {
        let app = app_with(&[PackageFormat::Flatpak]);
        let pick = app.preferred(&[PackageFormat::Snap]);
        assert_eq!(pick.map(|p| p.format), Some(PackageFormat::Flatpak));
    }

    #[test]
    fn key_comes_from_first_package() {
        let app = App::from_package(Package::new(PackageFormat::Snap, "firefox", "Firefox"));
        assert_eq!(app.key, "snap:firefox");
    }

    #[test]
    fn install_state() {
        let mut app = app_with(&[PackageFormat::Flatpak, PackageFormat::Snap]);
        assert!(!app.is_installed());
        app.packages[1].state = InstallState::Installed { version: None };
        assert!(app.is_installed());
    }

    #[test]
    fn screenshot_image_choice() {
        let pick = |images: &[(u32, &'static str)]| best_screenshot_image(images.iter().copied());
        assert_eq!(
            pick(&[(624, "s"), (2000, "xl"), (1248, "l"), (0, "u")]),
            Some("l")
        );
        assert_eq!(pick(&[(624, "s"), (752, "m"), (0, "u")]), Some("m"));
        assert_eq!(pick(&[(0, "u")]), Some("u"));
        assert_eq!(pick(&[(0, "")]), None);
        assert_eq!(pick(&[]), None);
    }

    #[test]
    fn old_snapshots_without_screenshots_load() {
        let mut value = serde_json::to_value(Package::new(PackageFormat::Snap, "a", "A")).unwrap();
        value.as_object_mut().unwrap().remove("screenshots");
        let package: Package = serde_json::from_value(value).unwrap();
        assert!(package.screenshots.is_empty());
    }
}
