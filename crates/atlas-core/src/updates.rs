//! The shared manual and scheduled update check. No catalog or search index needed.
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::task::JoinSet;

use crate::appimage::{AppImageManager, AvailableUpdate};
use crate::backends::Backend;
use crate::config::FormatsConfig;
use crate::model::{InstallState, Package, PackageFormat, SystemUpdate};
use crate::{Result, timing};

#[derive(Debug)]
pub enum Checked {
    Store {
        format: PackageFormat,
        refreshed: Result<()>,
        installed: Result<Vec<Package>>,
        system: Result<Vec<SystemUpdate>>,
    },
    AppImages(Result<Vec<AvailableUpdate>>),
}

/// Stable per-version identities for notification suppression across runs.
pub type Identities = BTreeMap<String, String>;

impl Checked {
    fn collect(&self, ids: &mut Identities) {
        match self {
            Self::Store {
                format,
                installed,
                system,
                ..
            } => {
                if let Ok(packages) = installed {
                    for p in packages {
                        if let InstallState::UpdateAvailable { available, .. } = &p.state {
                            ids.insert(
                                format!("{format}:app:{:?}", p.id),
                                format!("{available:?}"),
                            );
                        }
                    }
                }
                if let Ok(components) = system {
                    for u in components {
                        ids.insert(
                            format!("{format}:system:{:?}", u.update_id),
                            format!("{:?}", u.version),
                        );
                    }
                }
            }
            Self::AppImages(Ok(updates)) => {
                for u in updates {
                    ids.insert(format!("appimage:{:?}", u.id), format!("{:?}", u.version));
                }
            }
            Self::AppImages(Err(_)) => {}
        }
    }
}

/// Report stores as they finish. Only metadata required to find updates
/// belongs on the critical path. The UI can also refresh descriptions.
pub async fn check(
    backends: Vec<Arc<dyn Backend>>,
    formats: &FormatsConfig,
    manager: Option<Arc<AppImageManager>>,
    interactive: bool,
    mut report: impl FnMut(Checked),
) -> Identities {
    let mut tasks = JoinSet::new();
    for backend in backends {
        let format = backend.format();
        if !formats.is_enabled(format) {
            continue;
        }
        tasks.spawn(async move {
            timing::timed(format!("{format} update check"), async {
                let refreshed = if backend.refresh_finds_updates() {
                    backend.refresh_metadata(interactive).await
                } else {
                    Ok(())
                };
                let (installed, system) = match backend.inventory().await {
                    Ok(scan) => (Ok(scan.packages), scan.system),
                    Err(error) => (Err(error), Ok(Vec::new())),
                };
                Checked::Store {
                    format,
                    refreshed,
                    installed,
                    system,
                }
            })
            .await
        });
    }
    if let Some(manager) = manager {
        tasks.spawn(async move { Checked::AppImages(manager.check_updates().await) });
    }
    let mut ids = Identities::new();
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok(checked) => {
                checked.collect(&mut ids);
                report(checked);
            }
            Err(error) => eprintln!("atlas: update task: {error}"),
        }
    }
    ids
}
