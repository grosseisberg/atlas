# Changelog

All notable changes to this project are documented here.
Format: [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
versioning: [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.63.0] - 2026-12-28
### Added
- Libraries and similar packages of the distribution can be found by their full name, in the
  window and on the command line, for example `fuse-libs` on Fedora or `libfuse2t64` on Ubuntu.
  Other searches stay free of them.
- Atlas reopens by itself after it was updated from its window, once nothing else is running.

### Changed
- The command line marks verified publishers with ✓ instead of the word "verified".
- The Fedora package file is named like the Debian one, `atlas_0.63.0-1_x86_64.rpm`. The
  installed package is still called `atlas-store`.
- The Updates page only says that everything is up to date, without a second line.
- Checking for updates waits less for the release server of Atlas. On Fedora the check still
  takes longer when the package lists are out of date and have to be downloaded.

### Fixed
- The mark of verified publishers was missing on Fedora and other systems with the Adwaita icons.
- Command line tools have the same icon on every system.

## [0.62.0] - 2026-12-26
### Added
- "Install Updates Automatically" in the preferences, off by default. Atlas then updates apps,
  the system and itself once a day in the background, and sends one notification when it is
  done. It waits while the computer runs on battery or the connection is metered.

### Changed
- Only Atlas installs updates now. The packages turn off the automatic updates of APT
  (`unattended-upgrades`), DNF and GNOME Software, as they already did for snaps, so nothing
  changes on your computer without you knowing. **This includes security updates:** install
  them from the Updates page, or let Atlas do it automatically. Removing Atlas turns the
  system's own automatic updates back on.
- On Ubuntu and Debian, Atlas removes old kernels that are no longer needed, which
  `unattended-upgrades` did before.

## [0.61.2] - 2026-12-25
Welcome to the first public beta of Atlas, one app store for all your Linux apps:

- Flatpak, Snap, APT and RPM apps in one list, in the format you prefer.
- Search that finds the right app, even with typos.
- Updates for your apps, your system and Atlas itself on one page.
- AppImages in your app menu, updated and removed like any other app.

Found a problem? Please [tell us](https://github.com/grosseisberg/atlas/issues).

### Changed
- "What's New" introduces Atlas to new users.

## [0.61.1] - 2026-12-25
### Added
- "About Atlas" names the developer and the copyright holders. The packages contain the
  licenses of the open source libraries Atlas is built with, linked under "Legal".

## [0.61.0] - 2026-12-25
The first public version of Atlas. It is a beta: it has been tried on few computers so far,
so please [report](https://github.com/grosseisberg/atlas/issues) what does not work for you.

### Added
- Flatpak, Snap, APT (Ubuntu, Debian) and RPM (Fedora) apps in one list, with one entry per
  app and a choice of format. The preferred order of the formats can be changed.
- Search that tolerates typos, categories and app pages with screenshots.
- Updates for apps, the system and Atlas itself on one page. New versions of Atlas are only
  installed if they carry the signature of the release key.
- AppImages: add downloaded files to the app menu, update and remove them.
- The same features on the command line, for example `atlas install gimp`.
- English, French, German, Italian, Portuguese and Spanish.
