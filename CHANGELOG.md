# Changelog

All notable changes to this project are documented here.
Format: [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
versioning: [Semantic Versioning](https://semver.org/).

## [Unreleased]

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
