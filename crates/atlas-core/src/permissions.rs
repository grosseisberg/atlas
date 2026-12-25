//! What an app may access: whether it runs in a sandbox and, for sandboxed
//! formats, the permissions it was granted (ADR-040).
//!
//! Permissions are sorted into a few groups the way phones present them
//! (files, camera, microphone, location, network, devices, passwords,
//! system); what every desktop app needs (windowing, graphics, playing
//! sound, desktop settings, …) is [`Category::Basic`] and not shown.
//!
//! Flatpak permissions come from the app's metadata keyfile (`[Context]` and
//! the bus policies), snap permissions from its plugs: the connected ones
//! when installed, the declared ones (`snap.yaml` from the store) otherwise.
//! APT packages and AppImages run without a sandbox.

use crate::i18n::{gettext, tr};
use std::collections::BTreeMap;

/// How an app is confined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sandbox {
    /// Runs in a sandbox and only reaches what its permissions allow
    /// (Flatpak, strictly confined snaps).
    Sandboxed,
    /// A snap with classic confinement: runs like a regular program.
    Classic,
    /// A snap in developer mode: confinement is not enforced.
    Devmode,
    /// Not sandboxed at all (APT packages, AppImages).
    None,
}

impl Sandbox {
    /// Sandbox state of a snap from its `confinement` value.
    pub fn from_snap_confinement(confinement: &str) -> Self {
        match confinement {
            "classic" => Self::Classic,
            "devmode" => Self::Devmode,
            _ => Self::Sandboxed,
        }
    }

    pub fn is_sandboxed(self) -> bool {
        self == Self::Sandboxed
    }
}

/// Group of a permission, in display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Category {
    Files,
    Camera,
    Microphone,
    Location,
    Network,
    Devices,
    /// Passwords, keys and the like.
    Personal,
    /// Access beyond the app itself: other programs, system settings.
    System,
    /// What practically every desktop app has; nothing to weigh.
    Basic,
}

/// One permission, in words for the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Permission {
    pub category: Category,
    pub label: String,
}

impl Permission {
    fn new(category: Category, label: impl Into<String>) -> Self {
        Self {
            category,
            label: label.into(),
        }
    }
}

/// Sandbox state and permissions of one package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Permissions {
    pub sandbox: Sandbox,
    /// Granted permissions, ordered by category. Empty when not sandboxed.
    pub items: Vec<Permission>,
    /// Whether `items` is known (`false`: only the sandbox state could be
    /// read, e.g. a store snap while offline).
    pub listed: bool,
}

impl Permissions {
    /// Not sandboxed: nothing to list.
    pub fn unsandboxed() -> Self {
        Self {
            sandbox: Sandbox::None,
            items: Vec::new(),
            listed: true,
        }
    }

    fn sandboxed(mut items: Vec<Permission>) -> Self {
        items.sort_by(|a, b| a.category.cmp(&b.category).then(a.label.cmp(&b.label)));
        items.dedup();
        Self {
            sandbox: Sandbox::Sandboxed,
            items,
            listed: true,
        }
    }

    /// Labels per category, in display order.
    pub fn groups(&self) -> Vec<(Category, Vec<&str>)> {
        let mut groups: Vec<(Category, Vec<&str>)> = Vec::new();
        for item in &self.items {
            match groups.last_mut() {
                Some((category, labels)) if *category == item.category => {
                    labels.push(&item.label);
                }
                _ => groups.push((item.category, vec![&item.label])),
            }
        }
        groups
    }
}

// ---------------------------------------------------------------- Flatpak

/// Reads the permissions from a Flatpak metadata keyfile, as printed by
/// `flatpak info --show-permissions` or `flatpak remote-info --show-metadata`.
pub fn from_flatpak_metadata(text: &str) -> Permissions {
    let sections = parse_keyfile(text);
    let mut items = Vec::new();
    if let Some(context) = sections.get("Context") {
        let list = |key: &str| -> Vec<&str> {
            context
                .get(key)
                .map(|v| {
                    v.split(';')
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && !s.starts_with('!'))
                        .collect()
                })
                .unwrap_or_default()
        };
        if list("shared").contains(&"network") {
            items.push(Permission::new(
                Category::Network,
                gettext("Internet access"),
            ));
        }
        items.extend(flatpak_sockets(&list("sockets")));
        items.extend(list("devices").into_iter().map(flatpak_device));
        items.extend(list("features").into_iter().filter_map(flatpak_feature));
        items.extend(list("filesystems").into_iter().map(flatpak_filesystem));
    }
    for (section, bus) in [
        ("Session Bus Policy", Bus::Session),
        ("System Bus Policy", Bus::System),
    ] {
        if let Some(policy) = sections.get(section) {
            items.extend(bus_names(policy, bus));
        }
    }
    Permissions::sandboxed(items)
}

/// Sections of a GLib keyfile, by name; later keys win.
fn parse_keyfile(text: &str) -> BTreeMap<&str, BTreeMap<&str, &str>> {
    let mut sections: BTreeMap<&str, BTreeMap<&str, &str>> = BTreeMap::new();
    let mut current: Option<&str> = None;
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            current = Some(name);
            sections.entry(name).or_default();
        } else if let (Some(section), Some((key, value))) = (current, line.split_once('=')) {
            sections
                .entry(section)
                .or_default()
                .insert(key.trim(), value.trim());
        }
    }
    sections
}

fn flatpak_sockets(sockets: &[&str]) -> Vec<Permission> {
    use Category::*;
    let wayland = sockets.contains(&"wayland");
    sockets
        .iter()
        .filter_map(|&socket| {
            Some(match socket {
                "wayland" => Permission::new(Basic, gettext("Wayland windowing system")),
                "x11" => Permission::new(Basic, gettext("X11 windowing system")),
                // Only used when Wayland is not available.
                "fallback-x11" if !wayland => {
                    Permission::new(Basic, gettext("X11 windowing system"))
                }
                "pulseaudio" => {
                    Permission::new(Microphone, gettext("Sound recording and playback"))
                }
                "pcsc" => Permission::new(Devices, gettext("Smart cards")),
                "cups" => Permission::new(Basic, gettext("Printing")),
                "ssh-auth" => Permission::new(Personal, gettext("SSH keys")),
                "gpg-agent" => Permission::new(Personal, gettext("GPG keys")),
                "session-bus" => Permission::new(System, gettext("All services of your session")),
                "system-bus" => Permission::new(System, gettext("All system services")),
                _ => return None,
            })
        })
        .collect()
}

fn flatpak_device(device: &str) -> Permission {
    use Category::*;
    match device {
        "dri" => Permission::new(Basic, gettext("Graphics acceleration")),
        "all" => Permission::new(Devices, gettext("All devices, including webcams")),
        "input" => Permission::new(Devices, gettext("Input devices")),
        "usb" => Permission::new(Devices, gettext("USB devices")),
        "kvm" => Permission::new(Devices, gettext("Virtualization")),
        "shm" => Permission::new(Basic, gettext("Shared memory")),
        other => Permission::new(Devices, tr!("Device {0}", other)),
    }
}

fn flatpak_feature(feature: &str) -> Option<Permission> {
    Some(match feature {
        "bluetooth" => Permission::new(Category::Devices, "Bluetooth"),
        "devel" => Permission::new(Category::System, gettext("Debugging tools")),
        "canbus" => Permission::new(Category::Devices, "CAN bus"),
        // `multiarch` (32-bit libraries) and `per-app-dev-shm` open nothing
        // the user would care about.
        _ => return None,
    })
}

fn flatpak_filesystem(entry: &str) -> Permission {
    use Category::*;
    let (path, mode) = match entry.rsplit_once(':') {
        Some((path, mode @ ("ro" | "rw" | "create"))) => (path, mode),
        _ => (entry, "rw"),
    };
    let (root, rest) = match path.split_once('/') {
        Some((root, rest)) if !rest.is_empty() => (root, Some(rest)),
        Some((root, _)) => (root, None),
        None => (path, None),
    };
    let (category, name) = match (root, rest) {
        ("host", None) => (Files, gettext("All files").to_owned()),
        ("host-os", None) => (System, gettext("System programs and libraries").to_owned()),
        ("host-etc", None) => (System, gettext("System configuration").to_owned()),
        ("home" | "~", None) => (Files, gettext("Home folder").to_owned()),
        ("home" | "~", Some(rest)) => (Files, tr!("Folder ~/{0}", rest)),
        // App-specific settings, caches and sockets (`xdg-run/pipewire-0`).
        ("xdg-config" | "xdg-cache" | "xdg-run", _) => (Basic, tr!("Folder {0}", path)),
        (root, rest) => match xdg_folder(root) {
            Some(base) => match rest {
                Some(rest) => (Files, tr!("{0} folder: {1}", base, rest)),
                None => (Files, tr!("{0} folder", base)),
            },
            None => (Files, tr!("Folder {0}", path)),
        },
    };
    let label = if mode == "ro" {
        tr!("{0} (read-only)", name)
    } else {
        name
    };
    Permission::new(category, label)
}

/// Name of a user folder like `xdg-download`.
fn xdg_folder(root: &str) -> Option<&'static str> {
    Some(match root {
        "xdg-download" => gettext("Downloads"),
        "xdg-documents" => gettext("Documents"),
        "xdg-music" => gettext("Music"),
        "xdg-pictures" => gettext("Pictures"),
        "xdg-videos" => gettext("Videos"),
        "xdg-desktop" => gettext("Desktop"),
        "xdg-templates" => gettext("Templates"),
        "xdg-public-share" => gettext("Public"),
        "xdg-data" => gettext("App data"),
        _ => return None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bus {
    Session,
    System,
}

/// Permissions from a bus policy section (`name=talk`). Well-known services
/// get their own label; the rest are listed together by bus.
fn bus_names(policy: &BTreeMap<&str, &str>, bus: Bus) -> Vec<Permission> {
    let mut items = Vec::new();
    let mut others = Vec::new();
    for (&name, &access) in policy {
        // `own` only lets the app publish its own name (media controls,
        // tray icons); `none` and `see` grant nothing worth listing.
        if access != "talk" {
            continue;
        }
        match known_service(name) {
            Some(Some(item)) => items.push(item),
            Some(None) => {}
            None => others.push(name),
        }
    }
    if !others.is_empty() {
        let names = others.join(", ");
        items.push(match bus {
            // Mostly the app's own helpers or its desktop's settings.
            Bus::Session => Permission::new(Category::Basic, tr!("Services: {0}", names)),
            Bus::System => Permission::new(Category::System, tr!("System services: {0}", names)),
        });
    }
    items
}

/// Label of a well-known D-Bus service: `Some(None)` hides plumbing that
/// grants nothing of note, `None` means unknown.
fn known_service(name: &str) -> Option<Option<Permission>> {
    use Category::*;
    let item = |category, label: &str| Some(Some(Permission::new(category, label)));
    match name {
        "org.freedesktop.Notifications" => item(Basic, gettext("Notifications")),
        "org.freedesktop.secrets" => item(Personal, gettext("Passwords and keys")),
        "org.freedesktop.Flatpak" => item(System, gettext("Run commands outside the sandbox")),
        "org.kde.StatusNotifierWatcher" => item(Basic, gettext("Tray icon")),
        "org.freedesktop.ScreenSaver" | "org.gnome.SessionManager" => {
            item(Basic, gettext("Prevent screen sleep"))
        }
        "org.freedesktop.NetworkManager" => item(Network, gettext("Network settings")),
        "org.freedesktop.UPower" => item(Basic, gettext("Battery status")),
        "org.bluez" => item(Devices, "Bluetooth"),
        "org.freedesktop.GeoClue2" => item(Location, gettext("Location")),
        "org.freedesktop.login1" => item(System, gettext("Session and power management")),
        "org.mpris.MediaPlayer2.*" => item(Basic, gettext("Control media players")),
        "ca.desrt.dconf" => item(Basic, gettext("Desktop settings")),
        "org.freedesktop.portal.*" | "org.freedesktop.portal.Desktop" => Some(None),
        "com.canonical.AppMenu.Registrar" | "com.canonical.indicator.application" => Some(None),
        _ => None,
    }
}

// ---------------------------------------------------------------- Snap

/// A snap plug: its interface and the paths it opens, if any.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapPlug {
    pub interface: String,
    /// `read` and `write` attributes of `system-files` / `personal-files`.
    pub read: Vec<String>,
    pub write: Vec<String>,
}

/// Permissions of a snap from its confinement and its plugs: the connected
/// ones of an installed snap, the declared ones of a store snap. `None`:
/// the plugs are not known.
pub fn from_snap(confinement: &str, plugs: Option<&[SnapPlug]>) -> Permissions {
    let sandbox = Sandbox::from_snap_confinement(confinement);
    match plugs {
        _ if sandbox != Sandbox::Sandboxed => Permissions {
            sandbox,
            items: Vec::new(),
            listed: true,
        },
        None => Permissions {
            sandbox,
            items: Vec::new(),
            listed: false,
        },
        Some(plugs) => Permissions::sandboxed(plugs.iter().filter_map(snap_interface).collect()),
    }
}

fn snap_interface(plug: &SnapPlug) -> Option<Permission> {
    use Category::*;
    let fixed = |category, label: &str| Some(Permission::new(category, label));
    match plug.interface.as_str() {
        "home" => fixed(Files, gettext("Home folder")),
        "removable-media" => fixed(Files, gettext("Removable drives")),
        "personal-files" | "system-files" => {
            let category = if plug.interface == "personal-files" {
                Files
            } else {
                System
            };
            let paths = plug_paths(plug);
            (!paths.is_empty()).then(|| Permission::new(category, paths))
        }
        "camera" => fixed(Camera, gettext("Camera")),
        "audio-record" => fixed(Microphone, gettext("Microphone")),
        "pulseaudio" => fixed(Microphone, gettext("Sound recording and playback")),
        "location-observe" | "location-control" => fixed(Location, gettext("Location")),
        "network" => fixed(Network, gettext("Internet access")),
        "network-bind" => fixed(Network, gettext("Accept incoming connections")),
        "network-manager" => fixed(Network, gettext("Network settings")),
        "network-control" => fixed(Network, gettext("Network control")),
        "firewall-control" => fixed(Network, gettext("Firewall settings")),
        "joystick" => fixed(Devices, gettext("Game controllers")),
        "raw-usb" => fixed(Devices, gettext("USB devices")),
        "bluez" | "bluetooth-control" => fixed(Devices, "Bluetooth"),
        "cups-control" => fixed(Devices, gettext("Printer settings")),
        "u2f-devices" => fixed(Devices, gettext("Security keys")),
        "optical-drive" => fixed(Devices, gettext("Optical drive")),
        "kvm" => fixed(Devices, gettext("Virtualization")),
        "udisks2" => fixed(Devices, gettext("Manage drives")),
        "password-manager-service" => fixed(Personal, gettext("Passwords and keys")),
        "ssh-keys" | "ssh-public-keys" => fixed(Personal, gettext("SSH keys")),
        "gpg-keys" => fixed(Personal, gettext("GPG keys")),
        "kerberos-tickets" => fixed(Personal, gettext("Kerberos tickets")),
        "pcscd" => fixed(Devices, gettext("Smart cards")),
        "dvb" => fixed(Devices, gettext("TV tuners")),
        "media-control" => fixed(Devices, gettext("Media devices")),
        "alsa" => fixed(Basic, gettext("Sound devices")),
        "jack1" => fixed(Basic, gettext("JACK audio")),
        "screencast-legacy" => fixed(System, gettext("Record the screen")),
        "pipewire" => fixed(System, gettext("Sound and screen sharing (PipeWire)")),
        "process-control" => fixed(System, gettext("Control other programs")),
        "shutdown" => fixed(System, gettext("Shut down or restart")),
        "polkit" => fixed(System, gettext("Ask for administrator permission")),
        "fwupd" => fixed(System, gettext("Firmware updates")),
        "snapd-control" => fixed(System, gettext("Manage snaps")),
        "desktop-launch" => fixed(System, gettext("Start other apps")),
        "x11" => fixed(Basic, gettext("X11 windowing system")),
        "wayland" => fixed(Basic, gettext("Wayland windowing system")),
        "opengl" => fixed(Basic, gettext("Graphics acceleration")),
        "audio-playback" => fixed(Basic, gettext("Sound playback")),
        "cups" => fixed(Basic, gettext("Printing")),
        "desktop" | "desktop-legacy" | "unity7" => fixed(Basic, gettext("Desktop integration")),
        "gsettings" => fixed(Basic, gettext("Desktop settings")),
        "screen-inhibit-control" => fixed(Basic, gettext("Prevent screen sleep")),
        "mpris" => fixed(Basic, gettext("Media controls")),
        "network-observe" | "network-manager-observe" | "network-status" => {
            fixed(Basic, gettext("Read network status"))
        }
        "avahi-control" | "avahi-observe" => fixed(Basic, gettext("Local network discovery")),
        "hardware-observe" => fixed(Basic, gettext("Read hardware information")),
        "system-observe" => fixed(Basic, gettext("Read system information")),
        "mount-observe" => fixed(Basic, gettext("Read mounted drives")),
        "login-session-observe" => fixed(Basic, gettext("Read login sessions")),
        "upower-observe" => fixed(Basic, gettext("Battery status")),
        // Plumbing: shared themes and libraries, the app's own bus name.
        "browser-support"
        | "content"
        | "dbus"
        | "gpg-public-keys"
        | "icon-themes"
        | "sound-themes"
        | "gtk-3-themes"
        | "kde-frameworks-5-plug"
        | "snap-refresh-observe" => None,
        other => Some(Permission::new(System, sentence(&other.replace('-', " ")))),
    }
}

/// `text` with its first letter in upper case.
fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

fn plug_paths(plug: &SnapPlug) -> String {
    let mut parts: Vec<String> = plug.write.iter().map(|p| short_path(p)).collect();
    parts.extend(
        plug.read
            .iter()
            .filter(|p| !plug.write.contains(p))
            .map(|p| tr!("{0} (read-only)", short_path(p))),
    );
    parts.join(", ")
}

/// A snap plug path as the user knows it: `$HOME/x` as `~/x`, host files
/// without snapd's `/var/lib/snapd/hostfs` mount point.
fn short_path(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("$HOME") {
        format!("~{rest}")
    } else if let Some(rest) = path.strip_prefix("/var/lib/snapd/hostfs") {
        rest.to_owned()
    } else {
        path.to_owned()
    }
}

/// Where [`snap_yaml_plugs`] is while reading.
#[derive(PartialEq)]
enum YamlAt {
    Other,
    /// Inside the top-level `plugs:` map; the current plug name.
    Plugs(Option<String>),
    /// Inside a plug's `read:` (`false`) or `write:` (`true`) list.
    PlugList(String, bool),
    Apps,
    /// Inside an app's `plugs:` list.
    AppPlugs,
}

/// Plugs a snap declares in its `snap.yaml`: the top-level `plugs` map and
/// the plugs its apps list (a plug named after its interface needs no
/// declaration). Only the shapes `snap.yaml` uses are read: block maps and
/// lists, flow lists of plain names.
pub fn snap_yaml_plugs(yaml: &str) -> Vec<SnapPlug> {
    let mut declared: BTreeMap<String, SnapPlug> = BTreeMap::new();
    let mut used: Vec<String> = Vec::new();
    let mut at = YamlAt::Other;

    for raw in yaml.lines() {
        let line = raw.trim_end();
        let text = line.trim_start();
        if text.is_empty() || text.starts_with('#') {
            continue;
        }
        let indent = line.len() - text.len();
        if indent == 0 {
            at = match text {
                "plugs:" => YamlAt::Plugs(None),
                "apps:" => YamlAt::Apps,
                _ => YamlAt::Other,
            };
            continue;
        }
        // A list item continues the list it belongs to.
        if let Some(item) = text.strip_prefix("- ") {
            let item = unquote(item).to_owned();
            match &at {
                YamlAt::AppPlugs => used.push(item),
                YamlAt::PlugList(name, write) => {
                    let plug = declared.entry(name.clone()).or_default();
                    if *write {
                        plug.write.push(item);
                    } else {
                        plug.read.push(item);
                    }
                }
                _ => {}
            }
            continue;
        }
        let Some((key, value)) = text.split_once(':') else {
            continue;
        };
        let (key, value) = (unquote(key), value.trim());
        at = match at {
            YamlAt::Plugs(_) | YamlAt::PlugList(..) if indent == 2 => {
                let plug = declared.entry(key.to_owned()).or_default();
                // Shorthand `name: interface`.
                if !value.is_empty() && !value.starts_with(['{', '[', '&']) && value != "null" {
                    plug.interface = unquote(value).to_owned();
                }
                YamlAt::Plugs(Some(key.to_owned()))
            }
            YamlAt::Plugs(Some(name)) | YamlAt::PlugList(name, _) => {
                let plug = declared.entry(name.clone()).or_default();
                match key {
                    "interface" => {
                        plug.interface = unquote(value).to_owned();
                        YamlAt::Plugs(Some(name))
                    }
                    "read" | "write" => {
                        let write = key == "write";
                        let list = if write {
                            &mut plug.write
                        } else {
                            &mut plug.read
                        };
                        list.extend(flow_list(value));
                        YamlAt::PlugList(name, write)
                    }
                    _ => YamlAt::Plugs(Some(name)),
                }
            }
            YamlAt::Apps | YamlAt::AppPlugs if indent == 4 && key == "plugs" => {
                used.extend(flow_list(value));
                YamlAt::AppPlugs
            }
            YamlAt::Apps | YamlAt::AppPlugs => YamlAt::Apps,
            other => other,
        };
    }

    for name in used {
        declared.entry(name).or_default();
    }
    declared
        .into_iter()
        .map(|(name, mut plug)| {
            if plug.interface.is_empty() {
                plug.interface = name;
            }
            plug
        })
        .collect()
}

fn unquote(text: &str) -> &str {
    let text = text.trim();
    text.strip_prefix('"')
        .and_then(|t| t.strip_suffix('"'))
        .or_else(|| text.strip_prefix('\'').and_then(|t| t.strip_suffix('\'')))
        .unwrap_or(text)
}

/// Items of a flow list like `[a, b]`; nothing for other values.
fn flow_list(value: &str) -> Vec<String> {
    value
        .strip_prefix('[')
        .and_then(|v| v.strip_suffix(']'))
        .map(|inner| {
            inner
                .split(',')
                .map(unquote)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(p: &Permissions) -> Vec<&str> {
        p.items.iter().map(|i| i.label.as_str()).collect()
    }

    #[test]
    fn flatpak_installed_permissions() {
        let text = "[Context]\nshared=network;ipc;\nsockets=wayland;fallback-x11;pulseaudio;\n\
            devices=dri;\nfilesystems=xdg-config/kdeglobals:ro;xdg-download;!home;\n\n\
            [Session Bus Policy]\ncom.canonical.AppMenu.Registrar=talk\n\
            org.freedesktop.Notifications=talk\norg.razer=talk\norg.mpris.MediaPlayer2.app=own\n\n\
            [Environment]\nFOO=bar\n";
        let p = from_flatpak_metadata(text);
        assert_eq!(p.sandbox, Sandbox::Sandboxed);
        assert!(p.listed);
        assert_eq!(
            labels(&p),
            [
                "Downloads folder",
                "Sound recording and playback",
                "Internet access",
                "Folder xdg-config/kdeglobals (read-only)",
                "Graphics acceleration",
                "Notifications",
                "Services: org.razer",
                "Wayland windowing system",
            ]
        );
        let groups: Vec<Category> = p.groups().into_iter().map(|(c, _)| c).collect();
        assert_eq!(
            groups,
            [
                Category::Files,
                Category::Microphone,
                Category::Network,
                Category::Basic
            ]
        );
    }

    #[test]
    fn flatpak_x11_fallback_only_without_wayland() {
        let p = from_flatpak_metadata("[Context]\nsockets=fallback-x11;\n");
        assert_eq!(labels(&p), ["X11 windowing system"]);
    }

    #[test]
    fn flatpak_host_access() {
        let p = from_flatpak_metadata(
            "[Context]\nfilesystems=host;host-etc:ro;home/.local/share/Steam;xdg-pictures/Shots:ro;\n\
             devices=all;\n\
             [System Bus Policy]\norg.freedesktop.GeoClue2=talk\norg.example.Foo=talk\n",
        );
        assert_eq!(
            labels(&p),
            [
                "All files",
                "Folder ~/.local/share/Steam",
                "Pictures folder: Shots (read-only)",
                "Location",
                "All devices, including webcams",
                "System configuration (read-only)",
                "System services: org.example.Foo",
            ]
        );
    }

    #[test]
    fn flatpak_without_context_grants_nothing() {
        let p = from_flatpak_metadata("[Application]\nname=org.example.App\n");
        assert!(p.sandbox.is_sandboxed());
        assert!(p.items.is_empty());
    }

    #[test]
    fn snap_classic_and_devmode_are_not_sandboxed() {
        assert_eq!(from_snap("classic", None).sandbox, Sandbox::Classic);
        assert_eq!(from_snap("devmode", Some(&[])).sandbox, Sandbox::Devmode);
    }

    #[test]
    fn snap_without_known_plugs_lists_nothing() {
        let p = from_snap("strict", None);
        assert!(p.sandbox.is_sandboxed());
        assert!(!p.listed);
    }

    #[test]
    fn snap_interfaces() {
        let plug = |interface: &str| SnapPlug {
            interface: interface.to_owned(),
            ..SnapPlug::default()
        };
        let files = SnapPlug {
            interface: "system-files".into(),
            read: vec!["/var/lib/snapd/hostfs/etc/cups".into()],
            write: vec!["$HOME/.cups".into()],
        };
        let plugs = [
            plug("network"),
            plug("home"),
            plug("browser-support"),
            plug("camera"),
            plug("opengl"),
            plug("custom-thing"),
            files,
        ];
        let p = from_snap("strict", Some(&plugs));
        assert_eq!(
            labels(&p),
            [
                "Home folder",
                "Camera",
                "Internet access",
                "Custom thing",
                "~/.cups, /etc/cups (read-only)",
                "Graphics acceleration",
            ]
        );
    }

    #[test]
    fn snap_yaml_declared_plugs() {
        let yaml = "name: signal-desktop\nplugs:\n  polkit-org-signalapp:\n    interface: polkit\n    \
            action-prefix: org.signalapp\n  desktop:\n    mount-host-font-cache: false\n  \
            gnome-46-2404:\n    interface: content\n    target: $SNAP/gnome-platform\n  \
            etc-foo:\n    interface: system-files\n    read:\n    - /etc/foo\n    write: [/etc/bar]\n  \
            shortcut: home\nhooks:\n  configure:\n    plugs:\n    - desktop\n\
            apps:\n  signal-desktop:\n    command: usr/bin/signal\n    plugs:\n    - camera\n    \
            - network\n    - polkit-org-signalapp\n    environment:\n      TMPDIR: x\n  \
            helper:\n    plugs: [audio-record, 'opengl']\nconfinement: strict\n";
        let plugs = snap_yaml_plugs(yaml);
        let interfaces: Vec<&str> = plugs.iter().map(|p| p.interface.as_str()).collect();
        assert_eq!(
            interfaces,
            [
                "audio-record",
                "camera",
                "desktop",
                "system-files",
                "content",
                "network",
                "opengl",
                "polkit",
                "home"
            ]
        );
        let files = plugs
            .iter()
            .find(|p| p.interface == "system-files")
            .unwrap();
        assert_eq!(files.read, ["/etc/foo"]);
        assert_eq!(files.write, ["/etc/bar"]);
    }
}
