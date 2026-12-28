# Building Atlas

For developers and packagers. To just use Atlas, see the [README](../README.md).

## Build and run
```sh
sudo apt install libgtk-4-dev libadwaita-1-dev   # Debian, Ubuntu
sudo dnf install gtk4-devel libadwaita-devel     # Fedora
cargo run -p atlas-gtk
```

## Debian package
Needs libadwaita 1.5 or newer (Ubuntu 24.04+, Debian 13+). Build the package on the oldest
system it should run on: one built on Ubuntu 24.04 also installs on newer releases.
```sh
cargo install cargo-deb
scripts/build-release.sh deb
sudo apt install ./target/debian/atlas_*_amd64.deb
```

The script keeps the paths of your computer out of the program and adds the licenses of the
libraries Atlas is built with (needs Python 3).

## Fedora package
Needs libadwaita 1.5 or newer (tested on Fedora 45). The package is called
`atlas-store`, because Fedora's `atlas` is a math library.
```sh
cargo install cargo-generate-rpm
scripts/build-release.sh rpm
sudo dnf install ./target/generate-rpm/atlas_*_x86_64.rpm
```

## Releasing
Installed copies of Atlas update themselves from the GitHub releases (ADR-064).

Once, before the first release:
1. Run `scripts/create-release-key.sh` and commit the public key it writes.
2. Keep a copy of the private key offline. Without it, installed copies can never update.
3. Add the private key as the Actions secret `RELEASE_KEY`, and make the repository public.

For every release, push the version commit with its tag `vX.Y.Z`. GitHub Actions builds the
packages, signs them and publishes the release with the notes from the changelog.

## Command line
`atlas` opens the window; with a command it stays in the terminal.

```sh
atlas search photo editor        # type a number to install
atlas show gimp                  # versions, description, permissions
atlas install gimp --flatpak     # without an option your preferred format
atlas install ./app.deb ./Tool.AppImage
atlas update                     # everything; --check only lists
atlas remove gimp
atlas list
atlas config formats.priority snap,flatpak
```

`atlas help` lists every command, `atlas help <command>` its options. Atlas asks before
it installs or removes; `-y` agrees in advance. An inexact name is never guessed: Atlas
shows what comes close and lets you choose.

## Language
Choose **Preferences → Appearance → Language** and reopen Atlas. The default
follows the desktop language and falls back to English. Atlas supports
English (`en`), French (`fr`), German (`de`), Italian (`it`), Portuguese (`pt`)
and Spanish (`es`). To set the language manually, replace `"system"` in
`language = "system"` under `[appearance]` in `~/.config/atlas/config.toml`
with one of these codes.

Cargo compiles and embeds the [gettext translations](../po/README.md) using Rust.

## Updates
The Updates tab lists applications and components together. Open **System
Updates** to review distribution packages by name, architecture and version.
The row updates them together through PackageKit. For complete Flatpak
checks, install the libflatpak runtime library (`libflatpak0` on Debian, `flatpak-libs` on Fedora).
Without it Atlas checks direct ref changes with the Flatpak CLI.

## Background work
Close the window during an operation and reopen Atlas to see its progress.
The hidden window stays alive until the queue finishes. Force-quitting Atlas
or logging out can interrupt operations and discard queued jobs.

**Preferences → Notifications and Updates** controls desktop notifications
and automatic checks. The packaged builds enable the systemd user timer on
first launch. Source builds and custom `ATLAS_CONFIG` runs leave it alone.
Checks run daily by default, with 6-hour, 12-hour and weekly options.
They use the same update logic as **Check Again** and never install packages; see below for
automatic installation.
Desktop notification actions after exit depend on desktop support.

### Who installs updates
The packages make Atlas the only one to install updates. Source builds change nothing.

| Turned off | How | Turn it back on |
|---|---|---|
| snapd | `refresh.hold=forever` | `sudo snap unset system refresh.hold` |
| APT (`unattended-upgrades`) | `/etc/apt/apt.conf.d/99atlas-store` | delete the file |
| DNF and rpm-ostree timers | `systemctl disable` | `systemctl enable` |
| GNOME Software | default of `download-updates` | `gsettings set org.gnome.software download-updates true` |

Atlas does this once, so what you turn back on stays on. Removing the package undoes all of it.

`atlas-maintenance.timer` starts Atlas as root without a window. Once a day it removes old
kernels (APT only) and, if **Install Updates Automatically** is on, installs all updates. That
choice applies to the whole computer and is stored in `/var/lib/atlas-store`. AppImages and
Flatpak apps installed for one user are updated in that user's session.
`journalctl -u atlas-maintenance` shows what happened.
