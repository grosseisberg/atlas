//! User-facing sentences shared by the window and the command line: states,
//! progress, results and confirmations (ADR-054). Free of any toolkit.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::appimage::{Preview, UpdateStats};
use crate::backends::package_file::FileInfo;
use crate::backends::{Progress, ProgressStage};
use crate::catalog::{LoadError, LoadStep};
use crate::i18n::{count_text, gettext, tr};
use crate::model::{InstallState, Package, PackageFormat, SystemUpdate, UnusedComponent};
use crate::operation::Operation;
use crate::permissions::{self, Permissions, Sandbox};

/// Status line shown next to the progress bar.
pub fn progress_text(operation: Operation, progress: Option<&Progress>) -> String {
    let stage = match (operation, progress.map(|p| p.stage)) {
        (Operation::Remove, _) => gettext("Removing"),
        (_, None | Some(ProgressStage::Preparing)) => gettext("Preparing"),
        (_, Some(ProgressStage::Downloading)) => gettext("Downloading"),
        (Operation::Update, Some(ProgressStage::Installing)) => gettext("Updating"),
        (_, Some(ProgressStage::Installing)) => gettext("Installing"),
        (_, Some(ProgressStage::Finishing)) => gettext("Finishing"),
    };
    with_progress(stage, progress)
}

/// `stage` with an ellipsis, then the percentage and bytes of `progress`.
pub fn with_progress(stage: &str, progress: Option<&Progress>) -> String {
    let mut text = match progress.and_then(|p| p.fraction) {
        // Rounded to whole percent; the fraction is clamped to 0..=1.
        Some(f) => format!("{stage}… {:.0}%", f.clamp(0.0, 1.0) * 100.0),
        None => format!("{stage}…"),
    };
    if let Some((done, total)) = progress.and_then(|p| p.bytes) {
        text.push_str(&tr!(" · {0} of {1}", format_size(done), format_size(total)));
    }
    text
}

/// Body of the removal confirmation once the other affected packages are known.
pub fn removal_impact_text(base: &str, names: &[String]) -> String {
    const SHOWN: usize = 8;
    if names.is_empty() {
        return base.to_owned();
    }
    let mut list = names
        .iter()
        .take(SHOWN)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if names.len() > SHOWN {
        list.push_str(&tr!(" and {0} more", names.len() - SHOWN));
    }
    let lead = if names.len() == 1 {
        gettext("This package depends on it and will be removed too")
    } else {
        gettext("These packages depend on it and will be removed too")
    };
    format!("{base}\n\n{lead}: {list}")
}

/// Toast shown when an operation on `name` has finished.
pub fn operation_toast(operation: Operation, name: &str, ok: bool) -> String {
    match (operation, ok) {
        (Operation::Install, true) => tr!("{0} installed", name),
        (Operation::Update, true) => tr!("{0} updated", name),
        (Operation::Remove, true) => tr!("{0} removed", name),
        (Operation::Install, false) => tr!("{0} could not be installed", name),
        (Operation::Update, false) => tr!("{0} could not be updated", name),
        (Operation::Remove, false) => tr!("{0} could not be removed", name),
    }
}

/// Toast when "Check Again" could not download fresh metadata of `formats`;
/// the catalogs still load from what is on disk.
pub fn metadata_refresh_toast(formats: &[PackageFormat]) -> String {
    let names: Vec<_> = formats.iter().map(|f| f.display_name()).collect();
    tr!(
        "Could not refresh {0} package lists",
        names.join(gettext(" and "))
    )
}

/// Toast after the user cancelled an operation.
pub fn cancelled_toast(operation: Operation, name: &str) -> String {
    match operation {
        Operation::Install => tr!("Installing {0} was cancelled", name),
        Operation::Update => tr!("Updating {0} was cancelled", name),
        Operation::Remove => tr!("Removing {0} was cancelled", name),
    }
}

/// Hint under the format selector when another format is newer.
pub fn newer_version_hint(selected: &Package, newer: &Package) -> String {
    tr!(
        "{0} {1} is newer than {2} {3}",
        newer.format,
        newer.version.as_deref().unwrap_or_default(),
        selected.format,
        selected.version.as_deref().unwrap_or_default()
    )
}

/// One-line description of an install state.
pub fn state_text(state: &InstallState) -> String {
    match state {
        InstallState::NotInstalled => gettext("Not installed").to_owned(),
        InstallState::Installed { version: Some(v) } => tr!("Installed · {0}", v),
        InstallState::Installed { version: None } => gettext("Installed").to_owned(),
        InstallState::UpdateAvailable {
            installed,
            available,
        } => match (installed, available) {
            (Some(old), Some(new)) => tr!("Update available · {0} → {1}", old, new),
            (_, Some(new)) => tr!("Update available · {0}", new),
            _ => gettext("Update available").to_owned(),
        },
    }
}

/// Count of unused runtimes with their total size when known:
/// `2 runtimes · 1.2 GB`; `None` when there are none.
pub fn unused_summary(unused: &[UnusedComponent]) -> Option<String> {
    if unused.is_empty() {
        return None;
    }
    let count = count_text("{n} runtime", "{n} runtimes", unused.len() as u64);
    let size: u64 = unused.iter().filter_map(|c| c.size).sum();
    Some(if size > 0 {
        format!("{count} · {}", format_size(size))
    } else {
        count
    })
}

/// Toast after a Flatpak app was removed and runtimes became unused.
pub fn unused_toast(count: usize) -> String {
    count_text(
        "{n} unused runtime is left",
        "{n} unused runtimes are left",
        count as u64,
    )
}

/// Body of the confirmation before removing unused runtimes: one line each.
pub fn unused_list(unused: &[UnusedComponent]) -> String {
    unused
        .iter()
        .map(|c| match (c.branch.is_empty(), c.size) {
            (true, None) => c.id.clone(),
            (true, Some(size)) => format!("{} ({})", c.id, format_size(size)),
            (false, None) => format!("{} {}", c.id, c.branch),
            (false, Some(size)) => format!("{} {} ({})", c.id, c.branch, format_size(size)),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Byte count in decimal units: `512 B`, `1.5 kB`, `48.2 MB`.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["kB", "MB", "GB", "TB"];
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    // Precision loss above 2^53 bytes is irrelevant with one decimal shown.
    let mut value = bytes as f64 / 1000.0;
    let mut unit = 0;
    while value >= 999.95 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// Short toast text for a backend that failed to load.
pub fn load_error_toast(error: &LoadError, now: SystemTime) -> String {
    match (error.step, error.cached) {
        (LoadStep::Catalog, Some(saved)) => tr!(
            "{0} catalog could not be loaded, showing the copy from {1}",
            error.format,
            age_text(saved, now)
        ),
        (LoadStep::Catalog, None) => tr!("{0} catalog could not be loaded", error.format),
        (LoadStep::Updates, _) => tr!("Could not check {0} updates", error.format),
        (LoadStep::Installed, _) => tr!("Installed {0} apps could not be listed", error.format),
    }
}

/// Why the store is empty: no package tool is installed, or every installed
/// one is switched off.
pub fn no_sources_text(any_installed: bool) -> &'static str {
    if any_installed {
        gettext("Every package format on this system is switched off in the preferences")
    } else {
        gettext("Install Flatpak or snapd to get apps, then open Atlas again")
    }
}

/// How long before `now` the moment `then` was, e.g. "3 hours ago".
pub fn age_text(then: SystemTime, now: SystemTime) -> String {
    let secs = now.duration_since(then).map_or(0, |d| d.as_secs());
    match secs {
        0..60 => gettext("just now").to_owned(),
        60..3_600 => count_text("{n} minute ago", "{n} minutes ago", secs / 60),
        3_600..86_400 => count_text("{n} hour ago", "{n} hours ago", secs / 3_600),
        _ => count_text("{n} day ago", "{n} days ago", secs / 86_400),
    }
}

/// `path` with the home directory shown as `~`.
pub fn home_relative(path: &Path) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match home.as_deref().and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// File name of `path` for toasts.
pub fn file_label(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// Display name of a processor architecture named like `std::env::consts::ARCH`.
pub fn arch_name(arch: &str) -> String {
    match arch {
        "x86_64" => "x86-64".into(),
        "aarch64" => "ARM64".into(),
        "x86" => tr!("{0} (32-bit)", "x86"),
        "arm" => tr!("{0} (32-bit)", "ARM"),
        "riscv64" => "RISC-V".into(),
        "powerpc64" => "POWER".into(),
        "loongarch64" => "LoongArch".into(),
        "s390x" => "IBM Z".into(),
        "mips" => "MIPS".into(),
        other => other.into(),
    }
}

/// Note for an AppImage built for another kind of computer; `None` when it
/// runs here or its architecture is unknown.
pub fn arch_note(arch: Option<&str>) -> Option<String> {
    let arch = arch.filter(|a| !crate::appimage::runs_here(a))?;
    Some(tr!(
        "Made for {0} computers; this one is {1}, so it may not start",
        arch_name(arch),
        arch_name(std::env::consts::ARCH)
    ))
}

/// Toast shown after an update, naming the new version when known.
pub fn updated_toast(name: &str, version: Option<&str>) -> String {
    match version {
        Some(version) => tr!("{0} was updated to {1}", name, version),
        None => tr!("{0} was updated", name),
    }
}

/// Appends what a delta update saved to an "updated" toast.
pub fn delta_toast(toast: String, stats: &UpdateStats) -> String {
    if stats.reused == 0 {
        return toast;
    }
    tr!(
        "{0} · {1} downloaded, {2} reused",
        toast,
        format_size(stats.downloaded),
        format_size(stats.reused)
    )
}

/// Body of the confirmation shown before integrating an AppImage.
/// `in_place` tells whether the file already is in the install directory.
pub fn integrate_body(preview: &Preview, install_dir: &str, in_place: bool) -> String {
    let mut facts = Vec::new();
    if let Some(version) = &preview.version {
        facts.push(tr!("Version {0}", version));
    }
    facts.push(format_size(preview.size));
    let mut text = facts.join(" · ");
    if !preview.summary.is_empty() {
        text = format!("{}\n{text}", preview.summary);
    }
    if in_place {
        text.push_str(gettext("\n\nIt will be added to the app menu."));
    } else {
        text.push_str(&tr!(
            "\n\nThe file will be moved to {0} and added to the app menu.",
            install_dir
        ));
    }
    if preview.replaces {
        text.push_str(gettext(" It replaces the version added before."));
    }
    if preview.limited {
        text.push_str(gettext(
            " Its icon and details cannot be read, so the file name is used.",
        ));
    }
    if !preview.updatable {
        text.push_str(gettext(
            " It has no update information, so Atlas cannot update it.",
        ));
    }
    if let Some(note) = arch_note(preview.arch.as_deref()) {
        text.push_str(&format!("\n\n{note}."));
    }
    text.push_str(gettext(
        "\n\nAppImages run with your permissions. Only add files from sources you trust.",
    ));
    text
}

/// Version change shown on an update row: `1.2 → 1.3`, the only version
/// known (or the same one, rebuilt), or nothing.
pub fn update_versions(installed: Option<&str>, available: Option<&str>) -> String {
    match (installed, available) {
        (Some(old), Some(new)) if old != new => format!("{old} → {new}"),
        (_, Some(version)) | (Some(version), None) => version.to_owned(),
        (None, None) => String::new(),
    }
}

/// Second line of a system component row: its branch and the version
/// offered, e.g. `Runtime 26.08 · 1.100.1`.
pub fn system_subtitle(update: &SystemUpdate) -> String {
    let mut text = match update.branch.as_str() {
        "" => gettext("Runtime").to_owned(),
        branch => tr!("Runtime {0}", branch),
    };
    if let Some(version) = &update.version {
        text.push_str(&format!(" · {version}"));
    }
    text
}

/// Toast shown when "Update All" has gone through its list.
pub fn update_all_toast(updated: usize, failed: usize) -> String {
    if updated == 0 && failed > 0 {
        return count_text(
            "{n} app could not be updated",
            "{n} apps could not be updated",
            failed as u64,
        );
    }
    let success = count_text("{n} app updated", "{n} apps updated", updated as u64);
    if failed == 0 {
        success
    } else {
        let failures = count_text("{n} failed", "{n} failed", failed as u64);
        format!("{success}, {failures}")
    }
}

/// Title and subtitle of the sandbox row.
pub fn sandbox_text(permissions: &Permissions) -> (&'static str, &'static str) {
    let notable = permissions
        .items
        .iter()
        .any(|i| i.category != permissions::Category::Basic);
    match permissions.sandbox {
        Sandbox::Sandboxed if !permissions.listed => (
            gettext("Runs in a sandbox"),
            gettext("Its permissions could not be read"),
        ),
        Sandbox::Sandboxed if !notable => (
            gettext("Runs in a sandbox"),
            gettext("Needs no permissions"),
        ),
        Sandbox::Sandboxed => (
            gettext("Runs in a sandbox"),
            gettext("Can reach only what is listed"),
        ),
        Sandbox::Classic => (
            gettext("Not sandboxed"),
            gettext("Classic snap: runs like a regular program, with your user’s access"),
        ),
        Sandbox::Devmode => (
            gettext("Not sandboxed"),
            gettext("Developer mode snap: the sandbox is not enforced"),
        ),
        Sandbox::None => (
            gettext("Not sandboxed"),
            gettext("Runs like a regular program, with your user’s access"),
        ),
    }
}

/// Row title of a permission group.
pub fn permission_title(category: permissions::Category) -> &'static str {
    match category {
        permissions::Category::Files => gettext("Files"),
        permissions::Category::Camera => gettext("Camera"),
        permissions::Category::Microphone => gettext("Microphone"),
        permissions::Category::Location => gettext("Location"),
        permissions::Category::Network => gettext("Network"),
        permissions::Category::Devices => gettext("Devices"),
        permissions::Category::Personal => gettext("Passwords and keys"),
        permissions::Category::System => gettext("System"),
        permissions::Category::Basic => "", // never shown
    }
}

/// Subtitle of a group row: its permissions, leaving out a label that only
/// repeats the title ("Camera").
pub fn group_subtitle(category: permissions::Category, labels: &[&str]) -> String {
    let title = permission_title(category);
    labels
        .iter()
        .filter(|label| **label != title)
        .copied()
        .collect::<Vec<_>>()
        .join(", ")
}

/// Name shown for a package: its name with the version.
pub fn package_title(info: &FileInfo) -> String {
    if info.version.is_empty() {
        info.name.clone()
    } else {
        format!("{} {}", info.name, info.version)
    }
}

/// Body of the confirmation dialog.
pub fn package_file_body(info: &FileInfo, file: &Path) -> String {
    let mut body = String::new();
    if !info.summary.is_empty() {
        body.push_str(&info.summary);
        body.push_str("\n\n");
    }
    let file = file.file_name().map_or_else(
        || file.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    body.push_str(&tr!("File: {0}", file));
    if let Some(maintainer) = &info.maintainer {
        body.push_str(&tr!("\nMaintainer: {0}", maintainer));
    }
    body.push_str(
        gettext("\n\nThe package is installed for all users together with the packages it needs. Only install files from sources you trust."),
    );
    body
}
