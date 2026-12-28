use super::*;

const RELEASE_UBUNTU: &str = "-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA512\n\n\
Origin: Ubuntu\nLabel: Ubuntu\nSuite: resolute\n\n-----BEGIN PGP SIGNATURE-----\nx\n-----END PGP SIGNATURE-----\n";
const RELEASE_BACKPORTS: &str =
    "Origin: Ubuntu\nLabel: Ubuntu\nSuite: resolute-backports\nNotAutomatic: yes\n";
const RELEASE_THIRD: &str = "Origin: Tailscale\nLabel: Tailscale\n";

const PACKAGES_MAIN: &str = "\
Package: fastfetch
Priority: optional
Section: universe/utils
Architecture: amd64
Version: 2.57.1-1
Size: 559750
Homepage: https://github.com/fastfetch-cli/fastfetch
Description: neofetch-like tool for fetching system information
Description-md5: 535ca25cd6dd329a741773478b16d25e

Package: libyyjson0
Section: universe/libs
Architecture: amd64
Version: 0.12.0-1
Description: fast JSON library

Package: gimp
Section: graphics
Architecture: amd64
Version: 3.0.4-1
Description: GNU Image Manipulation Program
 GIMP is an advanced picture editor.

Package: coreutils
Essential: yes
Priority: required
Section: utils
Architecture: amd64
Version: 9.5-1
Description: GNU core utilities

Package: i386-only
Section: utils
Architecture: i386
Version: 1.0
Description: not for this machine
";

const PACKAGES_UPDATES: &str = "\
Package: fastfetch
Section: universe/utils
Architecture: amd64
Version: 2.57.1-1ubuntu0.1
Description: neofetch-like tool for fetching system information
Description-md5: 535ca25cd6dd329a741773478b16d25e
";

const PACKAGES_BACKPORTS: &str = "\
Package: fastfetch
Section: universe/utils
Architecture: amd64
Version: 2.60-1~bpo
Description: neofetch-like tool for fetching system information
";

const PACKAGES_THIRD: &str = "\
Package: tailscale
Section: net
Architecture: amd64
Version: 1.90.0
Description: The easiest, most secure, cross platform way to use WireGuard
";

const TRANSLATION: &str = "\
Package: fastfetch
Description-md5: 535ca25cd6dd329a741773478b16d25e
Description-en: neofetch-like tool for fetching system information
 Fastfetch is a neofetch-like tool.
";

const DEP11: &str = "---
File: DEP-11
Origin: ubuntu-resolute-main
---
Type: desktop-application
ID: org.gimp.GIMP
Package: gimp
Name:
  C: GNU Image Manipulation Program
Summary:
  C: Create images and edit photographs
Icon:
  stock: gimp
";

fn fixture() -> (tempfile::TempDir, AptBackend) {
    let dir = tempfile::tempdir().unwrap();
    let lists = dir.path().join("lists");
    std::fs::create_dir(&lists).unwrap();
    let write = |name: &str, text: &str| std::fs::write(lists.join(name), text).unwrap();
    let main = "archive.ubuntu.com_ubuntu_dists_resolute";
    write(&format!("{main}_InRelease"), RELEASE_UBUNTU);
    write(&format!("{main}_main_binary-amd64_Packages"), PACKAGES_MAIN);
    write(&format!("{main}_main_i18n_Translation-en"), TRANSLATION);
    write(&format!("{main}_main_dep11_Components-amd64.yml"), DEP11);
    let updates = "archive.ubuntu.com_ubuntu_dists_resolute-updates";
    write(&format!("{updates}_InRelease"), RELEASE_UBUNTU);
    write(
        &format!("{updates}_main_binary-amd64_Packages"),
        PACKAGES_UPDATES,
    );
    let backports = "archive.ubuntu.com_ubuntu_dists_resolute-backports";
    write(&format!("{backports}_InRelease"), RELEASE_BACKPORTS);
    write(
        &format!("{backports}_main_binary-amd64_Packages"),
        PACKAGES_BACKPORTS,
    );
    let third = "pkgs.tailscale.com_stable_ubuntu_dists_resolute";
    write(&format!("{third}_InRelease"), RELEASE_THIRD);
    write(
        &format!("{third}_main_binary-amd64_Packages"),
        PACKAGES_THIRD,
    );
    let status = dir.path().join("status");
    let backend = AptBackend::with_paths(
        &lists,
        &status,
        dir.path().join("extended_states"),
        dir.path().join("icons"),
        "amd64",
    );
    (dir, backend)
}

fn find<'a>(packages: &'a [Package], id: &str) -> &'a Package {
    packages
        .iter()
        .find(|p| p.id == id)
        .unwrap_or_else(|| panic!("{id} missing"))
}

#[test]
fn catalog_filters_and_picks_candidates() {
    let (_dir, backend) = fixture();
    let packages = backend.load_catalog().unwrap();
    let ids: Vec<&str> = packages.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, ["coreutils", "fastfetch", "gimp", "tailscale"]);

    let fastfetch = find(&packages, "fastfetch");
    // -updates wins over the release; backports are not automatic.
    assert_eq!(fastfetch.version.as_deref(), Some("2.57.1-1ubuntu0.1"));
    assert_eq!(fastfetch.name, "fastfetch");
    assert_eq!(
        fastfetch.summary,
        "neofetch-like tool for fetching system information"
    );
    assert_eq!(fastfetch.description, "Fastfetch is a neofetch-like tool.");
    assert!(fastfetch.verified);
    assert_eq!(fastfetch.developer.as_deref(), Some("Ubuntu"));
    assert_eq!(fastfetch.icon, Some(Icon::Themed(TERMINAL_ICON.into())));
    assert!(!fastfetch.system);
    assert!(
        fastfetch.bare,
        "no AppStream data: search matches the name only"
    );
}

#[test]
fn appstream_metadata_and_publishers() {
    let (_dir, backend) = fixture();
    let packages = backend.load_catalog().unwrap();
    let gimp = find(&packages, "gimp");
    assert_eq!(gimp.name, "GNU Image Manipulation Program");
    assert_eq!(gimp.summary, "Create images and edit photographs");
    assert_eq!(gimp.description, "GIMP is an advanced picture editor.");
    assert_eq!(gimp.icon, Some(Icon::Themed("gimp".into())));
    assert!(!gimp.bare);

    let tailscale = find(&packages, "tailscale");
    assert!(
        !tailscale.verified,
        "third-party repositories are not verified"
    );
    assert_eq!(tailscale.developer.as_deref(), Some("Tailscale"));

    assert!(find(&packages, "coreutils").system);
}

#[test]
fn installed_packages_from_dpkg_status() {
    let status = "\
Package: fastfetch
Status: install ok installed
Section: universe/utils
Architecture: amd64
Version: 2.57.1-1
Description: neofetch-like tool

Package: libc6
Status: install ok installed
Section: libs
Architecture: amd64
Version: 2.40
Description: GNU C Library

Package: jq
Status: install ok installed
Section: utils
Architecture: amd64
Version: 1.7
Description: JSON processor

Package: tree
Status: install ok installed
Priority: standard
Section: utils
Architecture: amd64
Version: 2.1
Description: directory listing

Package: removed-tool
Status: deinstall ok config-files
Section: utils
Architecture: amd64
Version: 1.0
Description: gone
";
    let auto = parse_auto_installed(
        "Package: jq\nArchitecture: amd64\nAuto-Installed: 1\n\n\
         Package: fastfetch\nArchitecture: amd64\nAuto-Installed: 0\n",
    );
    assert_eq!(auto.len(), 1);
    let packages = parse_status(status, "amd64", &auto);
    let ids: Vec<_> = packages.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, ["fastfetch", "jq", "tree"]);
    assert!(packages[0].manual, "installed on request");
    assert!(!packages[1].manual, "pulled in as a dependency");
    assert!(!packages[2].manual, "part of the base system");
    assert_eq!(
        packages[0].state,
        InstallState::Installed {
            version: Some("2.57.1-1".into())
        }
    );
}

#[test]
fn critical_packages_stay_listed_but_are_part_of_the_system() {
    let status: String = ["efibootmgr", "gnome-shell", "nautilus", "dolphin", "git"]
        .map(|name| {
            format!(
                "Package: {name}\nStatus: install ok installed\nPriority: optional\n\
                 Section: admin\nArchitecture: amd64\nVersion: 1\nDescription: x\n\n"
            )
        })
        .concat();
    let packages = parse_status(&status, "amd64", &HashSet::new());
    for (name, system) in [
        ("efibootmgr", true),
        ("nautilus", true),
        ("dolphin", false),
        ("git", false),
    ] {
        let package = find(&packages, name);
        assert_eq!(package.system, system, "{name}");
        assert!(package.manual, "{name} stays on the installed tab");
    }
}

#[test]
fn installed_local_deb_uses_its_desktop_entry() {
    let (dir, backend) = fixture();
    let backend = backend.with_root(dir.path().join("root"));
    std::fs::write(
        dir.path().join("status"),
        "Package: atlas\nStatus: install ok installed\nSection: admin\n\
         Architecture: amd64\nVersion: 0.21.0-1\nDescription: Minimalist app store\n\n\
         Package: jq\nStatus: install ok installed\nSection: utils\n\
         Architecture: amd64\nVersion: 1.7\nDescription: JSON processor\n",
    )
    .unwrap();
    let info = dir.path().join("info");
    std::fs::create_dir(&info).unwrap();
    std::fs::write(
        info.join("atlas.list"),
        "/usr/bin/atlas\n/usr/share/applications/io.github.grosseisberg.Atlas.desktop\n",
    )
    .unwrap();
    std::fs::write(info.join("jq.list"), "/usr/bin/jq\n").unwrap();
    let apps = dir.path().join("root/usr/share/applications");
    std::fs::create_dir_all(&apps).unwrap();
    std::fs::write(
        apps.join("io.github.grosseisberg.Atlas.desktop"),
        "[Desktop Entry]\nType=Application\nName=Atlas\nIcon=io.github.grosseisberg.Atlas\n",
    )
    .unwrap();

    let installed = backend.load_installed().unwrap();
    let atlas = find(&installed, "atlas");
    assert_eq!(atlas.name, "Atlas");
    assert!(!atlas.bare);
    assert_eq!(
        atlas.icon,
        Some(Icon::Themed("io.github.grosseisberg.Atlas".into()))
    );
    let jq = find(&installed, "jq");
    assert!(jq.bare);
    assert_eq!(jq.icon, Some(Icon::Themed(TERMINAL_ICON.into())));
}

#[test]
fn package_names_are_validated() {
    assert!(validate_name("fastfetch").is_ok());
    assert!(validate_name("g++").is_ok());
    assert!(validate_name("lib.so-1.0").is_ok());
    assert!(validate_name("-rf").is_err());
    assert!(validate_name("Foo").is_err());
    assert!(validate_name("a b").is_err());
}

/// Reads the real system catalog: `cargo test -p atlas-core live_apt -- --ignored --nocapture`.
#[test]
#[ignore = "reads the system's APT lists"]
fn live_apt() {
    let backend = AptBackend::new();
    let start = std::time::Instant::now();
    let packages = backend.load_catalog().unwrap();
    let elapsed = start.elapsed();
    let verified = packages.iter().filter(|p| p.verified).count();
    let with_appstream = packages
        .iter()
        .filter(|p| !matches!(&p.icon, Some(Icon::Themed(n)) if n == TERMINAL_ICON))
        .count();
    println!(
        "{} packages ({verified} verified, {with_appstream} with AppStream) in {elapsed:?}",
        packages.len()
    );
    for id in ["fastfetch", "htop", "gimp", "vlc", "tailscale"] {
        if let Some(p) = packages.iter().find(|p| p.id == id) {
            println!(
                "{id}: {:?} {:?} verified={} {:?}",
                p.name, p.version, p.verified, p.icon
            );
        }
    }
    let installed = backend.load_installed().unwrap();
    let manual: Vec<_> = installed
        .iter()
        .filter(|p| p.manual)
        .map(|p| p.id.as_str())
        .collect();
    println!("{} installed, manual: {manual:?}", installed.len());
    assert!(packages.iter().any(|p| p.id == "fastfetch"));
}

/// Talks to the real PackageKit daemon without changing anything (resolve and
/// a simulated removal): `cargo test -p atlas-core live_packagekit -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "needs the PackageKit daemon"]
async fn live_packagekit() {
    let pk = PackageKit::connect(PackageFormat::Apt).await.unwrap();
    let id = resolve(&pk, "fastfetch", FILTER_INSTALLED).await.unwrap();
    println!("installed id: {id}");
    let name = std::env::var("ATLAS_PK_REMOVE").unwrap_or_else(|_| "fastfetch".into());
    let impact = removal_impact(&name).await.unwrap();
    println!("removing {name} also removes: {impact:?}");
    let available = resolve(
        &pk,
        "hyfetch",
        FILTER_NOT_INSTALLED | FILTER_ARCH | FILTER_NEWEST,
    )
    .await
    .unwrap();
    println!("installable id: {available}");
}

/// Asks the real PackageKit daemon (simulation only) whether updating a
/// package needs `InstallPackages`:
/// `ATLAS_PK_UPDATE=<name> cargo test -p atlas-core live_blocked_update -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "needs the PackageKit daemon and a pending update"]
async fn live_blocked_update() {
    let Ok(name) = std::env::var("ATLAS_PK_UPDATE") else {
        return;
    };
    let pk = PackageKit::connect(PackageFormat::Apt).await.unwrap();
    let id = resolve(
        &pk,
        &name,
        FILTER_NOT_INSTALLED | FILTER_ARCH | FILTER_NEWEST,
    )
    .await
    .unwrap();
    let needs_install = pk.update_needs_install(&id).await.unwrap();
    println!("{id}: needs InstallPackages = {needs_install}");
}

#[tokio::test]
#[ignore = "reads the system PackageKit update list"]
async fn live_update_inventory() {
    let scan = AptBackend::new().inventory().await.unwrap();
    for group in scan.system.unwrap() {
        let batch = group
            .update_id
            .strip_prefix(system_updates::PREFIX)
            .unwrap();
        let ids: Vec<_> = batch.lines().collect();
        let pk = PackageKit::connect(PackageFormat::Apt).await.unwrap();
        let method = pk.plan_batch(&ids).await.unwrap();
        println!("{} packages in simulated {method}", group.packages.len());
    }
}

#[test]
fn list_files_are_read_part_by_part() {
    let dir = tempfile::tempdir().unwrap();
    let text = "Package: a\nVersion: 1\n\n \nPackage: b\nDescription: x\n y\n\nPackage: c";
    let plain = dir.path().join("Packages");
    std::fs::write(&plain, text).unwrap();
    let packed = dir.path().join("Packages.gz");
    let mut encoder = flate2::write::GzEncoder::new(
        std::fs::File::create(&packed).unwrap(),
        flate2::Compression::fast(),
    );
    std::io::Write::write_all(&mut encoder, text.as_bytes()).unwrap();
    encoder.finish().unwrap();
    for path in [&plain, &packed] {
        let mut found = Vec::new();
        for_each_paragraph(path, |p| found.push(p.get("Package").unwrap().to_owned()));
        assert_eq!(found, ["a", "b", "c"]);
        let whole: Vec<_> = paragraphs(text);
        let mut parts = Vec::new();
        for_each_paragraph(path, |p| {
            parts.push(p.get("Description").map(str::to_owned));
        });
        let expected: Vec<_> = whole
            .iter()
            .map(|p| p.get("Description").map(str::to_owned))
            .collect();
        assert_eq!(parts, expected);
    }
    for_each_paragraph(&dir.path().join("missing"), |_| panic!("no file"));
}

#[test]
fn only_versioned_kernels_are_cleaned_up() {
    let simulation = "\
Reading package lists...
The following packages will be REMOVED:
  grim linux-image-7.0.0-42-generic
Remv grim [1.4.0]
Remv linux-headers-7.0.0-42 [7.0.0-42.42]
Remv linux-image-6.12.9+deb13-amd64 [6.12.9-1]
Remv linux-image-7.0.0-42-generic [7.0.0-42.42] [linux-base:amd64 ]
Remv linux-firmware-extra [1.0]
";
    assert_eq!(
        old_kernels(simulation),
        [
            "linux-headers-7.0.0-42",
            "linux-image-6.12.9+deb13-amd64",
            "linux-image-7.0.0-42-generic"
        ]
    );
}

#[test]
fn full_names_find_hidden_packages() {
    let (dir, backend) = fixture();
    let packages = "\
Package: libfuse2t64
Architecture: amd64
Version: 2.9.9-8
Section: libs
Description: Filesystem in Userspace (library)
";
    let list = "lists/archive.ubuntu.com_ubuntu_dists_resolute_universe_binary-amd64_Packages";
    std::fs::write(dir.path().join(list), packages).unwrap();
    std::fs::write(dir.path().join("status"), "").unwrap();
    let catalog = backend.load_catalog().unwrap();
    assert!(!catalog.iter().any(|p| p.id == "libfuse2t64"));
    let found = backend.find_package("libfuse2t64").unwrap().unwrap();
    assert!(found.hidden && found.verified && !found.state.is_installed());
    assert!(backend.find_package("libfuse2").unwrap().is_none());

    let status = packages.replace("Section", "Status: install ok installed\nSection");
    std::fs::write(dir.path().join("status"), status).unwrap();
    let found = backend.find_package("libfuse2t64").unwrap().unwrap();
    assert!(found.state.is_installed());
}
