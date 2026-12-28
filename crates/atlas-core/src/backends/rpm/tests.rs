use super::*;

const APPSTREAM: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<components origin="fedora" version="0.8">
<component type="desktop">
<id>org.gnome.Chess.desktop</id>
<pkgname>gnome-chess</pkgname>
<name>GNOME Chess</name>
<name xml:lang="de">GNOME Schach</name>
<summary>Play chess</summary>
<icon type="cached" height="128" width="128">org.gnome.Chess.png</icon>
<url type="homepage">https://wiki.gnome.org/Apps/Chess</url>
<releases><release version="99"/></releases>
</component>
<component type="font"><id>x</id><pkgname>x-fonts</pkgname><name>X</name></component>
<component type="desktop"><id>web.desktop</id><name>No package</name></component>
</components>
"#;

fn fixture() -> (tempfile::TempDir, RpmBackend) {
    let dir = tempfile::tempdir().unwrap();
    let write = |path: &str, text: &str| {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write("usr/share/swcatalog/xml/fedora.xml", APPSTREAM);
    write("usr/bin/rpm", "");
    write("etc/os-release", "NAME=\"Fedora Linux\"\nID=fedora\n");
    write("etc/dnf/protected.d/sudo.conf", "sudo\n");
    write(
        "usr/lib/sysimage/libdnf5/packages.toml",
        "version = \"1.0\"\n[packages]\n\"htop.x86_64\" = {reason = \"User\"}\n\
         \"code.x86_64\" = {reason = \"User\"}\n\"jq.x86_64\" = {reason = \"Dependency\"}\n",
    );
    write(
        "usr/share/applications/code.desktop",
        "[Desktop Entry]\nType=Application\nName=Code\nExec=code\nIcon=code\n",
    );
    let backend = RpmBackend::with_root(dir.path());
    (dir, backend)
}

fn pk(id: &str, summary: &str) -> PkPackage {
    PkPackage {
        info: 2,
        id: id.into(),
        summary: summary.into(),
    }
}

fn records() -> Vec<Record> {
    let arch = std::env::consts::ARCH;
    query::parse_records(&format!(
        "htop\t3.5-1.fc45\t{arch}\tFedora Project\thttps://htop.dev\tGPL-2.0\tProcess viewer\n\
         code\t1:1.107-1\t{arch}\tMicrosoft\t(none)\t(none)\tCode editing\n\
         jq\t1.8-1.fc45\t{arch}\tFedora Project\t(none)\tMIT\tCommand-line JSON processor\n\
         zlib-ng\t2-1\ti686\tFedora Project\t(none)\tZlib\tZlib replacement\n\
         gpg-pubkey\t1-2\t(none)\t(none)\t(none)\tpubkey\tkey\n"
    ))
}

#[test]
fn only_mutable_fedora_systems() {
    let (dir, backend) = fixture();
    assert!(backend.is_present());
    std::fs::create_dir_all(dir.path().join("run")).unwrap();
    std::fs::write(dir.path().join("run/ostree-booted"), "").unwrap();
    assert!(!backend.is_present());
    assert!(is_fedora_like("ID=\"nobara\"\nID_LIKE=\"rhel fedora\"\n"));
    assert!(!is_fedora_like("ID=ubuntu\nID_LIKE=debian\n"));
    assert!(!is_fedora_like(
        "ID=opensuse-tumbleweed\nID_LIKE=\"opensuse suse\"\n"
    ));
}

#[test]
fn catalog_joins_appstream_and_package_list() {
    let (dir, backend) = fixture();
    let list = [
        pk("gnome-chess;50-1.fc45;x86_64;fedora", "Chess"),
        pk("htop;3.5-1.fc45;x86_64;installed:0123", "Process viewer"),
        pk("libfoo;1-1;x86_64;fedora", "Foo parser"),
        pk("google-chrome-stable;150-1;x86_64;google-chrome", "Browser"),
        pk("sudo;1.9-1;x86_64;fedora", "Allows restricted root access"),
    ];
    let packages = backend.build_catalog(&list, &records());
    let ids: Vec<&str> = packages.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, ["gnome-chess", "google-chrome-stable", "htop", "sudo"]);

    let chess = &packages[0];
    assert_eq!(chess.name, "GNOME Chess");
    assert_eq!(chess.format, PackageFormat::Rpm);
    assert_eq!(chess.version.as_deref(), Some("50-1.fc45"));
    assert_eq!(
        chess.icon,
        Some(Icon::Local(dir.path().join(
            "usr/share/swcatalog/icons/fedora/128x128/org.gnome.Chess.png"
        )))
    );
    assert!(chess.verified && !chess.bare);

    assert!(!packages[1].verified);
    assert_eq!(packages[1].developer.as_deref(), Some("google-chrome"));
    assert!(packages[2].verified && packages[2].bare);
    assert_eq!(packages[2].homepage.as_deref(), Some("https://htop.dev"));
    assert!(packages[3].system);
}

#[test]
fn catalog_without_packagekit_has_the_graphical_apps() {
    let (_dir, backend) = fixture();
    let packages = backend.build_catalog(&[], &[]);
    assert_eq!(packages.len(), 1);
    assert_eq!(packages[0].id, "gnome-chess");
    assert_eq!(packages[0].version, None);
    assert_eq!(packages[0].developer.as_deref(), Some("Fedora"));
}

#[test]
fn installed_packages_and_updates() {
    let (_dir, backend) = fixture();
    let files =
        query::parse_app_files("code\t/usr/share/applications/code.desktop\ncode\t/usr/bin/code\n");
    let arch = std::env::consts::ARCH;
    let candidates = vec![
        pk(&format!("htop;3.6-1.fc45;{arch};updates"), ""),
        pk(&format!("glibc;2.44-2;{arch};updates"), ""),
    ];
    let inventory = backend.scan(&records(), &files, Ok(candidates));
    let find = |id: &str| inventory.packages.iter().find(|p| p.id == id).unwrap();
    assert_eq!(inventory.packages.len(), 3);
    assert!(find("htop").manual && !find("jq").manual);
    assert!(matches!(
        find("htop").state,
        InstallState::UpdateAvailable { .. }
    ));
    // Not in any repository: described by its own desktop entry.
    assert_eq!(find("code").name, "Code");
    assert!(!find("code").bare && !find("code").verified);
    let system = inventory.system.unwrap();
    assert_eq!(system.len(), 1);
    assert_eq!(system[0].packages[0].name, "glibc");
}

#[test]
fn failed_update_check_keeps_the_installed_apps() {
    let (_dir, backend) = fixture();
    let failed = Err(AtlasError::Metadata("offline".into()));
    let inventory = backend.scan(&records(), &HashMap::new(), failed);
    assert!(!inventory.packages.is_empty() && inventory.system.is_err());
}

#[test]
fn package_names() {
    for name in ["htop", "NetworkManager", "gtk+", "java-21_x", "0ad"] {
        assert!(validate_name(name).is_ok(), "{name}");
    }
    for name in ["", "-qa", "a b", "a/b", "a;b"] {
        assert!(validate_name(name).is_err(), "{name}");
    }
}

/// Reads the real system without changing it:
/// `cargo test -p atlas-core live_rpm -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "needs Fedora with PackageKit"]
async fn live_rpm() {
    let backend = RpmBackend::new();
    assert!(backend.is_present());
    let started = std::time::Instant::now();
    let catalog = backend.catalog().await.unwrap();
    let bare = catalog.iter().filter(|p| p.bare).count();
    println!(
        "catalog: {} ({bare} bare) {:?}",
        catalog.len(),
        started.elapsed()
    );
    for id in ["fastfetch", "gnome-chess", "firefox"] {
        println!(
            "{:?}",
            catalog.iter().find(|p| p.id == id).map(|p| (
                &p.name,
                &p.version,
                &p.developer,
                p.verified,
                &p.icon
            ))
        );
    }
    let started = std::time::Instant::now();
    let inventory = backend.inventory().await.unwrap();
    let shown: Vec<&str> = inventory
        .packages
        .iter()
        .filter(|p| !p.bare || p.manual)
        .map(|p| p.id.as_str())
        .collect();
    println!(
        "installed: {} shown {} {:?}\n{shown:?}",
        inventory.packages.len(),
        shown.len(),
        started.elapsed()
    );
    println!(
        "system: {:?}",
        inventory
            .system
            .map(|s| s.iter().map(|u| u.packages.len()).collect::<Vec<_>>())
    );
    println!("launcher: {:?}", backend.launcher("firefox").await);
    println!("impact: {:?}", backend.removal_impact("firefox").await);
}

/// Installs and removes a real package (as root, in a throwaway system):
/// `ATLAS_RPM_CHANGES=1 … live_rpm_changes -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "changes the system; only for throwaway Fedora machines"]
async fn live_rpm_changes() {
    if std::env::var_os("ATLAS_RPM_CHANGES").is_none() {
        return;
    }
    let backend = RpmBackend::new();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    backend.install("fastfetch", tx.clone()).await.unwrap();
    let mut reports = 0;
    while rx.try_recv().is_ok() {
        reports += 1;
    }
    println!("installed fastfetch, {reports} progress reports");
    let state = |list: Vec<Package>, id: &str| {
        list.into_iter()
            .find(|p| p.id == id)
            .map(|p| (p.state, p.manual))
    };
    println!(
        "{:?}",
        state(backend.installed().await.unwrap(), "fastfetch")
    );
    backend.remove("fastfetch").await.unwrap();
    assert!(state(backend.installed().await.unwrap(), "fastfetch").is_none());
    backend.update("nano", tx.clone()).await.map_or_else(
        |e| println!("update nano: {e}"),
        |()| println!("updated nano"),
    );
    if let Ok(file) = std::env::var("ATLAS_RPM_FILE") {
        println!(
            "{:?}",
            package_file::inspect(Path::new(&file)).await.map(|i| (
                i.name,
                i.version,
                i.maintainer
            ))
        );
        println!("install file: {:?}", backend.install(&file, tx).await);
    }
}

/// Size and samples of what the name filter keeps of a `name<TAB>summary`
/// list: `ATLAS_RPM_LIST=list.tsv … filter_sample -- --ignored --nocapture`.
#[test]
#[ignore = "needs a package list"]
fn filter_sample() {
    let text = std::fs::read_to_string(std::env::var("ATLAS_RPM_LIST").unwrap()).unwrap();
    let kept: Vec<(&str, &str)> = text
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .filter(|(name, summary)| filter::is_app(name, summary))
        .collect();
    println!("kept {} of {}", kept.len(), text.lines().count());
    for (name, summary) in kept.iter().step_by((kept.len() / 90).max(1)) {
        println!("{name}: {summary}");
    }
    let mut families: HashMap<&str, usize> = HashMap::new();
    for (name, _) in &kept {
        *families.entry(name.split('-').next().unwrap()).or_default() += 1;
    }
    let mut families: Vec<_> = families.into_iter().filter(|(_, n)| *n > 25).collect();
    families.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    println!("{families:?}");
}

#[test]
fn full_names_find_hidden_packages() {
    let (_dir, backend) = fixture();
    let list = [pk("fuse-libs;2.9.9-1;x86_64;fedora", "FUSE v2 libraries")];
    assert!(backend.build_catalog(&list, &[]).is_empty());
    let found = backend.describe("fuse-libs", &list, &[]).unwrap();
    assert!(found.hidden && found.bare && found.verified);
    assert_eq!(found.state, InstallState::NotInstalled);
    assert!(backend.describe("fuse", &list, &[]).is_none());

    let htop = [pk("htop;3.5-1.fc45;x86_64;installed", "Process viewer")];
    let htop = backend.describe("htop", &htop, &records()).unwrap();
    assert!(!htop.hidden && htop.state.is_installed());
}

/// Run on Fedora with `cargo test -p atlas-core -- --ignored --nocapture live_rpm_find`.
#[tokio::test]
#[ignore = "needs Fedora with PackageKit"]
async fn live_rpm_find() {
    let backend = RpmBackend::new();
    let start = std::time::Instant::now();
    let found = backend.find("fuse-libs").await.unwrap().unwrap();
    println!("{found:?} in {:?}", start.elapsed());
    assert!(found.hidden && found.verified);
    assert!(backend.find("no-such-package").await.unwrap().is_none());
}
