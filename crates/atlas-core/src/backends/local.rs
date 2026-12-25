//! Metadata of installed apps from the files they ship.
//!
//! Some installed packages have no store or repository entry to describe
//! them: a `.deb` installed from a file, a snap installed with `--dangerous`,
//! a Flatpak from a bundle or a single-app remote. Their desktop entry and
//! AppStream metainfo give the name, summary and icon instead. Every backend
//! finds those files its own way and reads them here.

use std::io::BufReader;
use std::path::{Path, PathBuf};

use crate::appimage::desktop::DesktopFile;
use crate::backends::flatpak::appstream;
use crate::model::{Icon, Package, Screenshot};

/// Icon theme size directories searched by [`LocalApp::resolve_icon`], best first.
const ICON_SIZES: [&str; 7] = [
    "scalable", "512x512", "256x256", "128x128", "96x96", "64x64", "48x48",
];

/// Directory of the desktop entries distribution packages install.
const DESKTOP_DIR: &str = "/usr/share/applications/";
/// Directories holding AppStream metainfo (`appdata` is the legacy name).
const METAINFO_DIRS: [&str; 2] = ["/usr/share/metainfo/", "/usr/share/appdata/"];

/// What an installed package's own files say about it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalApp {
    pub name: String,
    pub summary: String,
    pub description: String,
    pub icon: Option<Icon>,
    pub developer: Option<String>,
    pub license: Option<String>,
    pub homepage: Option<String>,
    pub categories: Vec<String>,
    pub keywords: Vec<String>,
    pub screenshots: Vec<Screenshot>,
}

impl LocalApp {
    /// Reads the desktop entry at `path`; `None` when it is unreadable or not
    /// an application shown in app menus. An absolute `Icon=` path is
    /// resolved below `root` (`/` outside tests). Blocking.
    pub fn from_desktop(path: &Path, root: &Path) -> Option<Self> {
        let entry = visible_entry(&std::fs::read_to_string(path).ok()?)?;
        let icon =
            entry
                .get_string("Icon")
                .filter(|i| !i.is_empty())
                .map(|i| match i.strip_prefix('/') {
                    Some(_) => Icon::Local(below(root, &i)),
                    None => Icon::Themed(i),
                });
        Some(Self {
            name: entry.get_string("Name").unwrap_or_default(),
            summary: entry.get_string("Comment").unwrap_or_default(),
            icon,
            categories: entry.get_list("Categories"),
            keywords: entry.get_list("Keywords"),
            ..Self::default()
        })
    }

    /// Adds the AppStream metainfo at `path`, which describes the app better
    /// than its desktop entry. Returns whether the file could be read. Blocking.
    pub fn add_metainfo(&mut self, path: &Path) -> bool {
        let Some(meta) = read_metainfo(path) else {
            return false;
        };
        if !meta.name.is_empty() {
            self.name = meta.name;
        }
        if !meta.summary.is_empty() {
            self.summary = meta.summary;
        }
        self.description = meta.description;
        self.developer = meta.developer;
        self.license = meta.license;
        self.homepage = meta.homepage;
        if !meta.categories.is_empty() {
            self.categories = meta.categories;
        }
        if !meta.keywords.is_empty() {
            self.keywords = meta.keywords;
        }
        if self.icon.is_none() {
            self.icon = meta.icon;
        }
        self.screenshots = meta.screenshots;
        true
    }

    /// Replaces an icon theme name with the image file it names in one of the
    /// `hicolor` themes below `icon_dirs`, for icons Atlas' own icon theme
    /// may not see (e.g. Flatpak exports outside `XDG_DATA_DIRS`). Blocking.
    pub fn resolve_icon(&mut self, icon_dirs: &[PathBuf]) {
        let Some(Icon::Themed(name)) = &self.icon else {
            return;
        };
        let found = icon_dirs.iter().find_map(|dir| {
            ICON_SIZES.iter().find_map(|size| {
                let apps = dir.join("hicolor").join(size).join("apps");
                ["svg", "png"]
                    .iter()
                    .map(|ext| apps.join(format!("{name}.{ext}")))
                    .find(|path| path.is_file())
            })
        });
        if let Some(path) = found {
            self.icon = Some(Icon::Local(path));
        }
    }

    /// Replaces the package's metadata (a bare APT package, whose repository
    /// knows nothing but its name); it no longer counts as bare.
    pub fn apply(self, package: &mut Package) {
        package.name = self.name;
        if !self.summary.is_empty() {
            package.summary = self.summary;
        }
        if !self.description.is_empty() {
            package.description = self.description;
        }
        if self.icon.is_some() {
            package.icon = self.icon;
        }
        if package.developer.is_none() {
            package.developer = self.developer;
        }
        if package.license.is_none() {
            package.license = self.license;
        }
        if package.homepage.is_none() {
            package.homepage = self.homepage;
        }
        package.categories = self.categories;
        package.keywords = self.keywords;
        if !self.screenshots.is_empty() {
            package.screenshots = self.screenshots;
        }
        package.bare = false;
    }

    /// Fills in only what the package lacks; what the backend reported wins.
    pub fn fill(self, package: &mut Package) {
        if (package.name.is_empty() || package.name == package.id) && !self.name.is_empty() {
            package.name = self.name;
        }
        if package.summary.is_empty() {
            package.summary = self.summary;
        }
        if package.description.is_empty() {
            package.description = self.description;
        }
        if package.icon.is_none() {
            package.icon = self.icon;
        }
        if package.developer.is_none() {
            package.developer = self.developer;
        }
        if package.license.is_none() {
            package.license = self.license;
        }
        if package.homepage.is_none() {
            package.homepage = self.homepage;
        }
        if package.categories.is_empty() {
            package.categories = self.categories;
        }
        if package.keywords.is_empty() {
            package.keywords = self.keywords;
        }
        if package.screenshots.is_empty() {
            package.screenshots = self.screenshots;
        }
    }
}

/// Whether the desktop entry at `path` starts an application shown in app
/// menus: visible, with a command or D-Bus activation. Blocking.
pub fn is_launchable(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| visible_entry(&text))
        .is_some_and(|entry| {
            let exec = entry.get("Exec").is_some_and(|e| !e.trim().is_empty());
            let dbus = entry
                .get("DBusActivatable")
                .is_some_and(|v| v.trim() == "true");
            exec || dbus
        })
}

/// The entry, if it is an application shown in app menus.
pub(super) fn visible_entry(text: &str) -> Option<DesktopFile> {
    let entry = DesktopFile::parse(text);
    let yes = |key: &str| entry.get(key).is_some_and(|v| v.trim() == "true");
    let app = entry.get("Type").is_none_or(|t| t.trim() == "Application");
    let named = entry.get("Name").is_some_and(|n| !n.trim().is_empty());
    (app && named && !yes("NoDisplay") && !yes("Hidden")).then_some(entry)
}

fn read_metainfo(path: &Path) -> Option<Package> {
    let file = std::fs::File::open(path).ok()?;
    appstream::parse(BufReader::new(file), None)
        .ok()?
        .into_iter()
        .next()
}

/// Whether an installed `path` is a desktop entry or a metainfo file.
pub(crate) fn is_app_file(path: &str) -> bool {
    is_desktop_entry(path) || is_metainfo(path)
}

fn is_desktop_entry(path: &str) -> bool {
    path.starts_with(DESKTOP_DIR) && path.ends_with(".desktop")
}

fn is_metainfo(path: &str) -> bool {
    path.ends_with(".xml") && METAINFO_DIRS.iter().any(|d| path.starts_with(d))
}

/// Metadata of a distribution package from the `files` it installed (paths
/// resolved below `root`); `None` without a visible desktop entry. Blocking.
pub(crate) fn from_files<S: AsRef<str>>(files: &[S], root: &Path) -> Option<LocalApp> {
    let mut app = sorted(files, is_desktop_entry)
        .into_iter()
        .find_map(|path| LocalApp::from_desktop(&below(root, path), root))?;
    for path in sorted(files, is_metainfo) {
        if app.add_metainfo(&below(root, path)) {
            break;
        }
    }
    Some(app)
}

/// The first desktop entry in `files` that starts an app shown in menus,
/// resolved below `root`; `None` for command line tools. Blocking.
pub(crate) fn launcher_in<S: AsRef<str>>(files: &[S], root: &Path) -> Option<PathBuf> {
    sorted(files, is_desktop_entry)
        .into_iter()
        .map(|path| below(root, path))
        .find(|path| is_launchable(path))
}

fn sorted<S: AsRef<str>>(files: &[S], wanted: fn(&str) -> bool) -> Vec<&str> {
    let mut found: Vec<&str> = files
        .iter()
        .map(AsRef::as_ref)
        .filter(|path| wanted(path))
        .collect();
    found.sort_unstable();
    found
}

/// `path` (absolute) below `root`.
pub(crate) fn below(root: &Path, path: &str) -> PathBuf {
    root.join(path.trim_start_matches('/'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::PackageFormat;

    fn write(dir: &Path, path: &str, text: &str) -> PathBuf {
        let full = below(dir, path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(&full, text).unwrap();
        full
    }

    #[test]
    fn desktop_entry_and_metainfo() {
        let dir = tempfile::tempdir().unwrap();
        let desktop = write(
            dir.path(),
            "a.desktop",
            "[Desktop Entry]\nName=Satchel\nComment=Bag\nIcon=io.x.Satchel\n",
        );
        let meta = write(
            dir.path(),
            "a.metainfo.xml",
            r#"<component type="desktop-application"><id>io.x.Satchel</id>
            <name>Satchel</name><summary>Keeps things</summary>
            <description><p>Long text.</p></description>
            <project_license>MIT</project_license>
            <screenshots><screenshot type="default">
            <image>https://x.io/shot.png</image></screenshot></screenshots></component>"#,
        );
        let mut app = LocalApp::from_desktop(&desktop, Path::new("/")).unwrap();
        assert_eq!(app.summary, "Bag");
        assert!(app.add_metainfo(&meta));
        assert!(!app.add_metainfo(&dir.path().join("missing.xml")));
        assert_eq!(app.summary, "Keeps things");
        assert_eq!(app.description, "Long text.");
        assert_eq!(app.license.as_deref(), Some("MIT"));
        assert_eq!(app.icon, Some(Icon::Themed("io.x.Satchel".into())));
        assert_eq!(app.screenshots.len(), 1);
        assert_eq!(app.screenshots[0].url, "https://x.io/shot.png");
    }

    #[test]
    fn launchable_entries() {
        let dir = tempfile::tempdir().unwrap();
        let entry = |name: &str, text: &str| write(dir.path(), name, text);
        let app = entry("app.desktop", "[Desktop Entry]\nName=A\nExec=a %U\n");
        let dbus = entry(
            "dbus.desktop",
            "[Desktop Entry]\nName=A\nDBusActivatable=true\n",
        );
        let hidden = entry(
            "hidden.desktop",
            "[Desktop Entry]\nName=A\nExec=a\nNoDisplay=true\n",
        );
        let no_exec = entry("no-exec.desktop", "[Desktop Entry]\nName=A\n");
        let link = entry(
            "link.desktop",
            "[Desktop Entry]\nType=Link\nName=A\nExec=a\n",
        );
        assert!(is_launchable(&app) && is_launchable(&dbus));
        assert!(!is_launchable(&hidden) && !is_launchable(&no_exec) && !is_launchable(&link));
        assert!(!is_launchable(&dir.path().join("missing.desktop")));
    }

    #[test]
    fn themed_icon_resolves_to_file() {
        let dir = tempfile::tempdir().unwrap();
        let png = write(dir.path(), "icons/hicolor/128x128/apps/io.x.A.png", "");
        let svg = write(dir.path(), "icons/hicolor/scalable/apps/io.x.B.svg", "");
        let dirs = [dir.path().join("none"), dir.path().join("icons")];
        let resolve = |name: &str| {
            let mut app = LocalApp {
                icon: Some(Icon::Themed(name.into())),
                ..LocalApp::default()
            };
            app.resolve_icon(&dirs);
            app.icon
        };
        assert_eq!(resolve("io.x.A"), Some(Icon::Local(png)));
        assert_eq!(resolve("io.x.B"), Some(Icon::Local(svg)));
        assert_eq!(resolve("io.x.C"), Some(Icon::Themed("io.x.C".into())));
    }

    #[test]
    fn fill_keeps_what_the_backend_reported() {
        let mut package = Package::new(PackageFormat::Snap, "wardix", "Wardix");
        package.summary = "From snapd".into();
        LocalApp {
            name: "Other".into(),
            summary: "From desktop".into(),
            icon: Some(Icon::Local("/snap/wardix/current/meta/gui/icon.svg".into())),
            categories: vec!["Security".into()],
            ..LocalApp::default()
        }
        .fill(&mut package);
        assert_eq!(package.name, "Wardix");
        assert_eq!(package.summary, "From snapd");
        assert_eq!(
            package.icon,
            Some(Icon::Local("/snap/wardix/current/meta/gui/icon.svg".into()))
        );
        assert_eq!(package.categories, ["Security"]);

        let mut unnamed = Package::new(PackageFormat::Flatpak, "io.x.A", "io.x.A");
        LocalApp {
            name: "A".into(),
            ..LocalApp::default()
        }
        .fill(&mut unnamed);
        assert_eq!(unnamed.name, "A");
    }
}
