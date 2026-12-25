//! Grouped system updates of the distribution's packages (APT and RPM).
//!
//! Keep full PackageKit IDs in the queued operation so a later check cannot
//! silently expand an update the user already reviewed.
use super::packagekit::{PackageKit, PkPackage};
use crate::backends::ProgressTx;
use crate::model::{InstallState, Package, PackageChange, SystemUpdate};
use crate::{AtlasError, Result};
use std::collections::{HashMap, HashSet};

pub(super) const PREFIX: &str = "system:";

/// Moves updates of the apps in `apps` into their state and groups the rest.
/// `arches` are the native and the architecture independent one, `versions`
/// the installed versions by name and architecture.
pub(super) fn partition(
    apps: &mut [Package],
    mut candidates: Vec<PkPackage>,
    arches: [&str; 2],
    versions: &HashMap<(&str, &str), &str>,
) -> Result<Vec<SystemUpdate>> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    candidates.sort_by(|a, b| a.id.cmp(&b.id));
    candidates.dedup_by(|a, b| a.id == b.id);
    let mut visible: HashMap<_, _> = apps
        .iter_mut()
        .filter(|p| !p.system && (!p.bare || p.manual))
        .map(|p| (p.id.clone(), p))
        .collect();
    let mut ids = Vec::new();
    let mut packages = Vec::new();
    for candidate in candidates {
        let mut fields = candidate.id.splitn(4, ';');
        let (Some(name), Some(version), Some(cpu), Some(_)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Err(AtlasError::Metadata("Invalid PackageKit update ID".into()));
        };
        if let Some(app) = visible.get_mut(name).filter(|_| arches.contains(&cpu)) {
            app.state = InstallState::UpdateAvailable {
                installed: app.version.clone(),
                available: Some(version.into()),
            };
            continue;
        }
        packages.push(PackageChange {
            name: name.into(),
            arch: cpu.into(),
            installed: None,
            available: version.into(),
        });
        ids.push(candidate.id);
    }
    if ids.is_empty() {
        return Ok(vec![]);
    }
    for change in &mut packages {
        change.installed = versions
            .get(&(change.name.as_str(), change.arch.as_str()))
            .map(|s| s.to_string());
    }
    Ok(vec![SystemUpdate {
        update_id: format!("{PREFIX}{}", ids.join("\n")),
        id: "System Updates".into(),
        packages,
        branch: String::new(),
        version: None,
    }])
}

pub(super) async fn apply(pk: &PackageKit, batch: &str, progress: &ProgressTx) -> Result<()> {
    let offered: HashSet<_> = pk.updates().await?.into_iter().map(|p| p.id).collect();
    let ids: Vec<_> = batch.lines().collect();
    if ids.is_empty() || ids.iter().any(|id| !offered.contains(*id)) {
        return Err(AtlasError::Metadata(
            "System updates changed. Check again.".into(),
        ));
    }
    pk.update_many(&ids, progress).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::PackageFormat;
    #[test]
    fn preserves_multiarch_and_separates_apps() {
        let versions = HashMap::from([(("libfoo", "amd64"), "1"), (("libfoo", "i386"), "2")]);
        let mut apps = [Package::new(PackageFormat::Apt, "editor", "Editor")];
        let candidates = [
            "libfoo;3;i386;ubuntu",
            "editor;4;amd64;ubuntu",
            "libfoo;3;amd64;ubuntu",
        ]
        .map(|id| PkPackage {
            info: 8,
            id: id.into(),
            summary: String::new(),
        });
        let list = partition(&mut apps, candidates.into(), ["amd64", "all"], &versions).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].packages.len(), 2);
        assert_eq!(list[0].packages[0].installed.as_deref(), Some("1"));
        assert_eq!(list[0].packages[1].installed.as_deref(), Some("2"));
        assert!(!list[0].update_id.contains("editor"));
        assert!(matches!(
            apps[0].state,
            InstallState::UpdateAvailable { .. }
        ));
    }
}
