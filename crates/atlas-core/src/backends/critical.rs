//! Distribution packages the system or the desktop cannot do without.
//!
//! Distributions mark only the very core as essential. Boot loader, network
//! or the desktop's own settings look like any other package, so they are
//! named here, with their Debian and Fedora names. They stay updatable; only
//! Remove is not offered (`Package::system`, ADR-056).

use std::collections::HashSet;

/// The core of the system. Not listed among the installed apps either.
const CORE: &[&str] = &[
    "bash",
    "coreutils",
    "dbus-broker",
    "filesystem",
    "firewalld",
    "glibc",
    "polkit",
    "polkitd",
    "setup",
    "shadow-utils",
    "sudo",
    "sudo-rs",
    "systemd",
    "util-linux",
];

/// Boot loader, kernel tools and disks.
const BOOT: &[&str] = &[
    "dracut",
    "efibootmgr",
    "grub-common",
    "grub2-common",
    "grubby",
    "initramfs-tools",
    "mokutil",
    "shim-signed",
    "systemd-boot",
    "btrfs-progs",
    "cryptsetup",
    "cryptsetup-initramfs",
    "lvm2",
    "mdadm",
];

/// Beginnings of the names of boot packages that carry a version or a
/// platform.
const BOOT_PREFIXES: &[&str] = &[
    "grub-efi",
    "grub-pc",
    "grub2-efi",
    "grub2-pc",
    "grub2-tools",
    "kernel-core",
    "linux-generic",
    "linux-image-",
    "linux-modules-",
    "shim-x64",
];

const NETWORK: &[&str] = &[
    "NetworkManager",
    "netplan.io",
    "network-manager",
    "wpa_supplicant",
    "wpasupplicant",
];

/// What installs and updates packages.
const PACKAGES: &[&str] = &["PackageKit", "dnf5", "packagekit", "rpm", "snapd"];

const LOGIN_SCREENS: &[&str] = &["gdm", "gdm3", "lightdm", "plasma-login-manager", "sddm"];

/// Parts of a desktop, critical while its first package is installed: Files
/// of GNOME can be removed from a Plasma system.
const DESKTOPS: &[&[&str]] = &[
    &[
        "gnome-shell",
        "gnome-control-center",
        "gnome-session",
        "nautilus",
        "ubuntu-session",
    ],
    &[
        "plasma-workspace",
        "dolphin",
        "kwin",
        "kwin-wayland",
        "kwin-x11",
        "plasma-desktop",
        "plasma-systemsettings",
        "systemsettings",
    ],
    &[
        "cinnamon",
        "cinnamon-control-center",
        "cinnamon-session",
        "nemo",
    ],
    &[
        "xfce4-session",
        "Thunar",
        "thunar",
        "xfce4-panel",
        "xfce4-settings",
        "xfdesktop",
        "xfdesktop4",
        "xfwm4",
    ],
    &[
        "mate-session-manager",
        "caja",
        "marco",
        "mate-control-center",
        "mate-panel",
    ],
    &["lxqt-session", "lxqt-config", "lxqt-panel", "pcmanfm-qt"],
];

/// Whether `name` belongs to the core of the system.
pub fn is_core(name: &str) -> bool {
    CORE.contains(&name)
}

/// Whether `name` is critical wherever it is installed.
pub fn is_critical(name: &str) -> bool {
    is_core(name)
        || is_boot(name)
        || [NETWORK, PACKAGES, LOGIN_SCREENS]
            .iter()
            .any(|names| names.contains(&name))
}

fn is_boot(name: &str) -> bool {
    BOOT.contains(&name) || BOOT_PREFIXES.iter().any(|p| name.starts_with(p))
}

/// Whether `name` is critical on a system with the packages `installed`.
pub fn is_critical_with(name: &str, installed: &HashSet<&str>) -> bool {
    is_critical(name)
        || DESKTOPS
            .iter()
            .any(|parts| installed.contains(parts[0]) && parts.contains(&name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_network_and_package_management() {
        for name in [
            "efibootmgr",
            "grub-efi-amd64-signed",
            "linux-image-7.0.0-27-generic",
            "network-manager",
            "NetworkManager",
            "snapd",
        ] {
            assert!(is_critical(name), "{name}");
        }
        for name in ["fastfetch", "git", "grub-customizer", "gnome-text-editor"] {
            assert!(!is_critical(name), "{name}");
        }
    }

    #[test]
    fn desktop_parts_only_on_their_desktop() {
        let gnome = HashSet::from(["gnome-shell", "nautilus", "dolphin"]);
        assert!(is_critical_with("nautilus", &gnome));
        assert!(is_critical_with("gnome-shell", &gnome));
        assert!(!is_critical_with("dolphin", &gnome));
        assert!(!is_critical_with("gnome-text-editor", &gnome));
    }
}
