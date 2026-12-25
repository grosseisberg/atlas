//! Environment for apps started from Atlas.
//!
//! When Atlas itself was started from inside a snap (e.g. the terminal of an
//! editor installed as a snap), it inherits that snap's environment:
//! `SNAP_*`, `LD_LIBRARY_PATH` and Vulkan driver lists pointing into the
//! snap, and search paths with the snap's directories first. Apps started
//! with that environment load the snap's libraries, which makes them slow to
//! start or crash. [`clean_env`] lists the changes that undo it.

/// Changes to the inherited environment `env` for an app started from
/// Atlas: `(name, Some(value))` sets, `(name, None)` unsets. Empty when
/// Atlas does not run inside a snap's environment.
pub fn clean_env(env: &[(String, String)]) -> Vec<(String, Option<String>)> {
    let Some(snap) = env
        .iter()
        .find(|(name, _)| name == "SNAP")
        .map(|(_, value)| value.trim_end_matches('/'))
        .filter(|value| !value.is_empty())
    else {
        return Vec::new();
    };
    let inside = |entry: &str| entry == snap || entry.starts_with(&format!("{snap}/"));
    let mut changes: Vec<(String, Option<String>)> = Vec::new();
    for (name, value) in env {
        // VS Code's snap keeps the original values next to the changed ones.
        if let Some(base) = name.strip_suffix("_VSCODE_SNAP_ORIG") {
            changes.push((name.clone(), None));
            changes.retain(|(n, _)| n != base);
            changes.push((
                base.to_owned(),
                Some(value.clone()).filter(|v| !v.is_empty()),
            ));
            continue;
        }
        if name.starts_with("SNAP") || name.starts_with("GIO_LAUNCHED_DESKTOP_FILE") {
            changes.push((name.clone(), None));
            continue;
        }
        if changes.iter().any(|(n, _)| n == name) {
            continue; // Restored from its `_VSCODE_SNAP_ORIG` copy.
        }
        let entries: Vec<&str> = value.split(':').collect();
        if !entries.iter().any(|e| inside(e)) {
            continue;
        }
        let kept: Vec<&str> = entries
            .into_iter()
            .filter(|e| !e.is_empty() && !inside(e))
            .collect();
        changes.push((name.clone(), Some(kept.join(":")).filter(|v| !v.is_empty())));
    }
    changes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(vars: &[(&str, &str)]) -> Vec<(String, String)> {
        vars.iter()
            .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn change(changes: &[(String, Option<String>)], name: &str) -> Option<Option<String>> {
        changes
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
    }

    #[test]
    fn nothing_outside_a_snap() {
        let vars = env(&[("PATH", "/usr/bin"), ("LD_LIBRARY_PATH", "/opt/lib")]);
        assert!(clean_env(&vars).is_empty());
    }

    #[test]
    fn removes_the_snaps_variables_and_paths() {
        let vars = env(&[
            ("SNAP", "/snap/zed/138"),
            ("SNAP_NAME", "zed"),
            ("GIO_LAUNCHED_DESKTOP_FILE", "/x/zed_zed.desktop"),
            (
                "LD_LIBRARY_PATH",
                "/snap/zed/138/usr/lib/x86_64-linux-gnu:/usr/lib/x86_64-linux-gnu",
            ),
            (
                "VK_DRIVER_FILES",
                "/snap/zed/138/a.json:/snap/zed/138/b.json",
            ),
            ("PATH", "/usr/bin:/snap/zed/138/bin:/bin"),
            ("HOME", "/home/u"),
            ("OTHER", "/snap/zed/1380/x"),
        ]);
        let changes = clean_env(&vars);
        assert_eq!(change(&changes, "SNAP"), Some(None));
        assert_eq!(change(&changes, "SNAP_NAME"), Some(None));
        assert_eq!(change(&changes, "GIO_LAUNCHED_DESKTOP_FILE"), Some(None));
        assert_eq!(
            change(&changes, "LD_LIBRARY_PATH"),
            Some(Some("/usr/lib/x86_64-linux-gnu".into()))
        );
        assert_eq!(change(&changes, "VK_DRIVER_FILES"), Some(None));
        assert_eq!(change(&changes, "PATH"), Some(Some("/usr/bin:/bin".into())));
        assert_eq!(change(&changes, "HOME"), None);
        // Another revision's directory is not inside this snap.
        assert_eq!(change(&changes, "OTHER"), None);
    }

    #[test]
    fn restores_vscode_originals() {
        let vars = env(&[
            ("SNAP", "/snap/code/200"),
            ("GTK_PATH", "/snap/code/200/usr/lib/gtk-3.0"),
            ("GTK_PATH_VSCODE_SNAP_ORIG", ""),
            ("XDG_DATA_DIRS_VSCODE_SNAP_ORIG", "/usr/share"),
            ("XDG_DATA_DIRS", "/snap/code/200/usr/share:/usr/share"),
        ]);
        let changes = clean_env(&vars);
        assert_eq!(change(&changes, "GTK_PATH"), Some(None));
        assert_eq!(
            change(&changes, "XDG_DATA_DIRS"),
            Some(Some("/usr/share".into()))
        );
        assert_eq!(change(&changes, "GTK_PATH_VSCODE_SNAP_ORIG"), Some(None));
        assert_eq!(
            changes.iter().filter(|(n, _)| n == "XDG_DATA_DIRS").count(),
            1
        );
    }
}
