//! Comparing versions of the same app across package formats (ADR-030).
//!
//! Skip ambiguous versions rather than suggesting a different installer
//! based on a build number or an unrelated release scheme.

use std::cmp::Ordering;

use crate::model::{Package, PackageFormat};

/// Numeric upstream version: `1:115.0.2+build1-0ubuntu1` → `[115, 0, 2]`.
/// Accept a Debian epoch, a leading `v` and common packaging suffixes.
pub fn upstream(version: &str) -> Option<Vec<u64>> {
    let version = version.trim();
    let version = match version.split_once(':') {
        Some((epoch, rest)) if !epoch.is_empty() && epoch.bytes().all(|b| b.is_ascii_digit()) => {
            rest
        }
        _ => version,
    };
    let version = version.strip_prefix(['v', 'V']).unwrap_or(version);
    let end = version
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(version.len());
    let (number, suffix) = version.split_at(end);
    if !packaging_suffix(suffix) {
        return None;
    }
    number.split('.').map(|part| part.parse().ok()).collect()
}

/// Only discard known packaging markers. In particular, keep snapshots,
/// prereleases and Debian's `+really` overrides out of the comparison.
fn packaging_suffix(suffix: &str) -> bool {
    let metadata = if let Some((metadata, revision)) = suffix.split_once('-') {
        if !revision.starts_with(|c: char| c.is_ascii_digit()) {
            return false;
        }
        for word in revision.split(|c: char| c.is_ascii_digit() || matches!(c, '.' | '+' | '~')) {
            if !matches!(word, "" | "ubuntu" | "build" | "deb" | "u" | "b" | "esm") {
                return false;
            }
        }
        metadata
    } else {
        suffix
    };
    if metadata.is_empty() {
        return true;
    }
    let Some(tag) = metadata.strip_prefix(['+', '~']) else {
        return false;
    };
    ["dfsg", "ds", "build"].iter().any(|prefix| {
        tag.strip_prefix(prefix)
            .is_some_and(|rest| rest.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
    })
}

/// Compares numeric releases, padding missing trailing parts with zero.
/// Large gaps often mean different schemes (e.g. Kompare 4.2.26120 vs
/// KDE Gear 25.12.3), or a build/date field present in only one store.
/// These limits deliberately trade some missed hints for fewer false ones.
pub fn compare(a: &str, b: &str) -> Option<Ordering> {
    let (a, b) = (upstream(a)?, upstream(b)?);
    const MAX_MAJOR_GAP: u64 = 3;
    const MAX_COMPONENT_GAP: u64 = 999;
    if a.first()?.abs_diff(*b.first()?) > MAX_MAJOR_GAP {
        return None;
    }
    let mut order = Ordering::Equal;
    for i in 0..a.len().max(b.len()) {
        let left = a.get(i).copied().unwrap_or(0);
        let right = b.get(i).copied().unwrap_or(0);
        if left.abs_diff(right) > MAX_COMPONENT_GAP {
            return None;
        }
        order = order.then(left.cmp(&right));
    }
    Some(order)
}

/// The package among `packages` with the newest version that is strictly
/// newer than the one of `selected`, e.g. to warn before installing an
/// outdated format. `None` when the selected package is the newest, or its
/// version is unknown or not comparable.
pub fn newer_alternative(packages: &[Package], selected: PackageFormat) -> Option<&Package> {
    let current = packages
        .iter()
        .find(|p| p.format == selected)?
        .version
        .as_deref()?;
    packages
        .iter()
        .filter(|p| p.format != selected)
        .filter_map(|p| Some((p, p.version.as_deref()?)))
        .filter(|(_, v)| compare(v, current) == Some(Ordering::Greater))
        .max_by(|(_, a), (_, b)| compare(a, b).unwrap_or(Ordering::Equal))
        .map(|(p, _)| p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(format: PackageFormat, version: Option<&str>) -> Package {
        let mut p = Package::new(format, "id", "Name");
        p.version = version.map(Into::into);
        p
    }

    #[test]
    fn upstream_strips_store_specific_parts() {
        for (input, expected) in [
            ("7.0", Some(vec![7, 0])),
            ("10.0.1", Some(vec![10, 0, 1])),
            ("1:115.0.2+build1-0ubuntu1", Some(vec![115, 0, 2])),
            ("2.4~rc1-1", None),
            ("v3.2", Some(vec![3, 2])),
            ("2024.10", Some(vec![2024, 10])),
            ("1.2.", None),
            ("git-a1b2c3", None),
            ("vlc", None),
            ("", None),
        ] {
            assert_eq!(upstream(input), expected, "{input}");
        }
    }

    #[test]
    fn compare_is_numeric() {
        assert_eq!(compare("10.0", "7.0"), Some(Ordering::Greater));
        assert_eq!(compare("1.10", "1.9"), Some(Ordering::Greater));
        assert_eq!(compare("10", "10.0"), Some(Ordering::Equal));
        assert_eq!(compare("1:115.0-1", "115.0"), Some(Ordering::Equal));
        assert_eq!(compare("git-abc", "1.0"), None);
    }

    #[test]
    fn ambiguous_versions_do_not_suggest_switching_formats() {
        for (flatpak, apt) in [
            ("4.2.26120", "4:25.12.3-0ubuntu1"),
            ("6.8.3", "4:25.12.3-0ubuntu1"),
            ("3.2.4", "2025.2.0"),
            ("6.0.60000", "6.0"),
            ("1.5.1", "45dbe5b"),
            ("162.0.2", "1:1snap1-0ubuntu9.1"),
            ("3.7.2", "5:3.7.3+really3.6.2-0ubuntu2"),
            ("1.0", "2.0~rc1-1"),
            ("1.0", "2.0+git20251204-1"),
            ("1.0", "2..1"),
            ("1.0", "2.18446744073709551616"),
        ] {
            assert_eq!(compare(flatpak, apt), None, "{flatpak} vs {apt}");
            assert_eq!(compare(apt, flatpak), None, "{apt} vs {flatpak}");
        }
    }

    #[test]
    fn ignores_incompatible_store_but_keeps_comparable_alternative() {
        let packages = [
            package(PackageFormat::Snap, Some("4.2.26043")),
            package(PackageFormat::Flatpak, Some("4.2.26120")),
            package(PackageFormat::Apt, Some("4:25.12.3-0ubuntu1")),
        ];
        assert_eq!(
            newer_alternative(&packages, PackageFormat::Snap).map(|p| p.format),
            Some(PackageFormat::Flatpak)
        );
        assert!(newer_alternative(&packages, PackageFormat::Flatpak).is_none());
        assert!(newer_alternative(&packages, PackageFormat::Apt).is_none());
        assert_eq!(compare("2026.1", "2025.1-5"), Some(Ordering::Greater));
        assert_eq!(
            compare("1:3.2.0+dfsg-1ubuntu1.1", "v3.2"),
            Some(Ordering::Equal)
        );
    }

    #[test]
    fn newer_alternative_finds_newest_other_format() {
        let packages = vec![
            package(PackageFormat::Snap, Some("7.0")),
            package(PackageFormat::Flatpak, Some("10.0")),
            package(PackageFormat::Apt, Some("1:8.0-1")),
        ];
        let newer = newer_alternative(&packages, PackageFormat::Snap);
        assert_eq!(newer.map(|p| p.format), Some(PackageFormat::Flatpak));
        assert!(newer_alternative(&packages, PackageFormat::Flatpak).is_none());
    }

    #[test]
    fn newer_alternative_ignores_equal_and_unknown_versions() {
        let packages = vec![
            package(PackageFormat::Snap, Some("10.0")),
            package(PackageFormat::Flatpak, Some("10")),
            package(PackageFormat::Apt, None),
        ];
        assert!(newer_alternative(&packages, PackageFormat::Snap).is_none());
        assert!(newer_alternative(&packages, PackageFormat::Apt).is_none());

        let packages = vec![
            package(PackageFormat::Snap, Some("git-abc")),
            package(PackageFormat::Flatpak, Some("10.0")),
        ];
        assert!(newer_alternative(&packages, PackageFormat::Snap).is_none());
    }
}
