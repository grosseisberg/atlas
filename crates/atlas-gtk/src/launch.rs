//! Starting apps from Atlas.

use relm4::gtk::{gdk, gio, prelude::*};

/// Launch context for an app started from Atlas: startup notification from
/// the display, and the environment of a snap Atlas may have been started
/// from removed (`atlas_core::launch::clean_env`).
pub fn context() -> gio::AppLaunchContext {
    let context = gdk::Display::default().map_or_else(gio::AppLaunchContext::new, |d| {
        d.app_launch_context().upcast()
    });
    with_clean_env(context)
}

fn with_clean_env(context: gio::AppLaunchContext) -> gio::AppLaunchContext {
    let env: Vec<(String, String)> = std::env::vars().collect();
    for (name, value) in atlas_core::launch::clean_env(&env) {
        match value {
            Some(value) => context.setenv(&name, &value),
            None => context.unsetenv(&name),
        }
    }
    context
}

/// Starts the app of the desktop entry at `path`; `false` when it could not.
pub fn desktop_entry(path: &std::path::Path) -> bool {
    launch(path, &context())
}

/// Like [`desktop_entry`], for the command line, where GTK is not running.
pub fn without_display(path: &std::path::Path) -> bool {
    launch(path, &with_clean_env(gio::AppLaunchContext::new()))
}

fn launch(path: &std::path::Path, context: &gio::AppLaunchContext) -> bool {
    let Some(info) = gio_unix::DesktopAppInfo::from_filename(path) else {
        eprintln!("atlas: no app in {}", path.display());
        return false;
    };
    match info.launch(&[], Some(context)) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("atlas: launching {}: {e}", path.display());
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The command line starts apps without GTK being initialized.
    #[test]
    fn apps_start_without_a_display() {
        let dir = std::env::temp_dir().join(format!("atlas-launch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (entry, started) = (dir.join("a.desktop"), dir.join("started"));
        let text = format!(
            "[Desktop Entry]\nType=Application\nName=A\nExec=touch {}\n",
            started.display()
        );
        std::fs::write(&entry, text).unwrap();
        assert!(without_display(&entry));
        let found = (0..100).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(20));
            started.exists()
        });
        assert!(found);
        assert!(!without_display(&dir.join("missing.desktop")));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
