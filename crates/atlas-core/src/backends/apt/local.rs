//! Metadata of installed packages from the files they ship.
//!
//! Packages without repository AppStream data (a `.deb` installed from a file,
//! repositories that publish no DEP-11) would otherwise look like command line
//! tools. Their dpkg file list (`/var/lib/dpkg/info/<package>.list`) shows the
//! desktop entries and AppStream metainfo they installed; those give the name,
//! summary and icon.

use std::path::{Path, PathBuf};

use crate::backends::local::{self, LocalApp};

/// Metadata of the installed package `name`, if it ships a visible desktop
/// entry. `info_dir` is dpkg's `info` directory; installed paths are resolved
/// below `root` (`/` outside tests). Blocking.
pub fn lookup(info_dir: &Path, root: &Path, name: &str, arch: &str) -> Option<LocalApp> {
    let list = file_list(info_dir, name, arch)?;
    local::from_files(&list.lines().collect::<Vec<_>>(), root)
}

/// The first desktop entry of the installed package `name` that starts an
/// app shown in menus, resolved below `root`; `None` for command line tools.
/// Blocking.
pub fn launcher(info_dir: &Path, root: &Path, name: &str, arch: &str) -> Option<PathBuf> {
    let list = file_list(info_dir, name, arch)?;
    local::launcher_in(&list.lines().collect::<Vec<_>>(), root)
}

/// The dpkg file list of the installed package `name`. Multi-arch packages
/// name it `<package>:<arch>.list`.
fn file_list(info_dir: &Path, name: &str, arch: &str) -> Option<String> {
    if name.is_empty() || name.contains('/') {
        return None;
    }
    std::fs::read_to_string(info_dir.join(format!("{name}.list")))
        .or_else(|_| std::fs::read_to_string(info_dir.join(format!("{name}:{arch}.list"))))
        .ok()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::backends::local::below;
    use crate::model::{Icon, Package};

    const DESKTOP: &str = "\
[Desktop Entry]
Type=Application
Name=Atlas
Comment=App store
Icon=io.github.grosseisberg.Atlas
Categories=System;PackageManager;
Keywords=store;apps;

[Desktop Action New]
Name=Other
";

    const METAINFO: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<component type="desktop-application">
  <id>io.github.grosseisberg.Atlas</id>
  <name>Atlas Store</name>
  <summary>Install apps from one place</summary>
  <developer id="x"><name>Grosseisberg</name></developer>
  <description><p>A minimalist store.</p></description>
  <project_license>GPL-3.0-or-later</project_license>
</component>
"#;

    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join("info")).unwrap();
            Self { dir }
        }

        fn info(&self) -> PathBuf {
            self.dir.path().join("info")
        }

        fn root(&self) -> PathBuf {
            self.dir.path().join("root")
        }

        fn list(&self, file: &str, paths: &[&str]) {
            std::fs::write(self.info().join(file), paths.join("\n")).unwrap();
        }

        fn file(&self, path: &str, text: &str) {
            let full = below(&self.root(), path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, text).unwrap();
        }

        fn lookup(&self, name: &str) -> Option<LocalApp> {
            lookup(&self.info(), &self.root(), name, "amd64")
        }
    }

    #[test]
    fn desktop_entry_gives_name_summary_and_icon() {
        let f = Fixture::new();
        f.list(
            "atlas.list",
            &[
                "/usr/bin/atlas",
                "/usr/share/applications",
                "/usr/share/applications/a.desktop",
            ],
        );
        f.file("/usr/share/applications/a.desktop", DESKTOP);
        let app = f.lookup("atlas").unwrap();
        assert_eq!(app.name, "Atlas");
        assert_eq!(app.summary, "App store");
        assert_eq!(
            app.icon,
            Some(Icon::Themed("io.github.grosseisberg.Atlas".into()))
        );
        assert_eq!(app.categories, ["System", "PackageManager"]);
        assert_eq!(app.keywords, ["store", "apps"]);
    }

    #[test]
    fn metainfo_wins_over_desktop_entry() {
        let f = Fixture::new();
        f.list(
            "atlas.list",
            &[
                "/usr/share/applications/a.desktop",
                "/usr/share/metainfo/a.metainfo.xml",
            ],
        );
        f.file("/usr/share/applications/a.desktop", DESKTOP);
        f.file("/usr/share/metainfo/a.metainfo.xml", METAINFO);
        let app = f.lookup("atlas").unwrap();
        assert_eq!(app.name, "Atlas Store");
        assert_eq!(app.summary, "Install apps from one place");
        assert_eq!(app.description, "A minimalist store.");
        assert_eq!(app.developer.as_deref(), Some("Grosseisberg"));
        assert_eq!(app.license.as_deref(), Some("GPL-3.0-or-later"));
        // The metainfo has no icon; the desktop entry's stays.
        assert_eq!(
            app.icon,
            Some(Icon::Themed("io.github.grosseisberg.Atlas".into()))
        );
    }

    #[test]
    fn multiarch_list_and_absolute_icon() {
        let f = Fixture::new();
        f.list("tool:amd64.list", &["/usr/share/applications/t.desktop"]);
        f.file(
            "/usr/share/applications/t.desktop",
            "[Desktop Entry]\nName=Tool\nIcon=/opt/tool/icon.png\n",
        );
        let app = f.lookup("tool").unwrap();
        assert_eq!(
            app.icon,
            Some(Icon::Local(f.root().join("opt/tool/icon.png")))
        );
    }

    #[test]
    fn launcher_skips_hidden_entries_and_tools() {
        let f = Fixture::new();
        f.list(
            "app.list",
            &[
                "/usr/share/applications/a-helper.desktop",
                "/usr/share/applications/b.desktop",
            ],
        );
        f.file(
            "/usr/share/applications/a-helper.desktop",
            "[Desktop Entry]\nName=Helper\nExec=h\nNoDisplay=true\n",
        );
        f.file(
            "/usr/share/applications/b.desktop",
            "[Desktop Entry]\nName=App\nExec=app\n",
        );
        f.list("tool.list", &["/usr/bin/tool"]);
        let launcher = |name| launcher(&f.info(), &f.root(), name, "amd64");
        assert_eq!(
            launcher("app"),
            Some(f.root().join("usr/share/applications/b.desktop"))
        );
        assert_eq!(launcher("tool"), None);
        assert_eq!(launcher("missing"), None);
        assert_eq!(launcher("../app"), None);
    }

    #[test]
    fn hidden_entries_and_plain_packages_give_nothing() {
        let f = Fixture::new();
        f.list("hidden.list", &["/usr/share/applications/h.desktop"]);
        f.file(
            "/usr/share/applications/h.desktop",
            "[Desktop Entry]\nType=Application\nName=Hidden\nNoDisplay=true\n",
        );
        f.list(
            "cli.list",
            &["/usr/bin/cli", "/usr/share/doc/cli/copyright"],
        );
        assert_eq!(f.lookup("hidden"), None);
        assert_eq!(f.lookup("cli"), None);
        assert_eq!(f.lookup("missing"), None);
    }

    #[test]
    fn apply_fills_bare_package() {
        let mut package = Package::new(crate::model::PackageFormat::Apt, "atlas", "atlas");
        package.bare = true;
        package.icon = Some(Icon::Themed(crate::backends::TERMINAL_ICON.into()));
        LocalApp {
            name: "Atlas".into(),
            icon: Some(Icon::Themed("io.github.grosseisberg.Atlas".into())),
            ..LocalApp::default()
        }
        .apply(&mut package);
        assert!(!package.bare);
        assert_eq!(package.name, "Atlas");
        assert_eq!(
            package.icon,
            Some(Icon::Themed("io.github.grosseisberg.Atlas".into()))
        );
    }
}
