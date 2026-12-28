//! Reopens Atlas after it was updated, so the window is the new version.
//!
//! The process replaces itself after GTK has shut down: the application name
//! on the session bus is free again by then.

use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use atlas_core::backends;

/// Tells the new process that the computer still has to restart.
const RESTART_REQUIRED: &str = "ATLAS_RESTART_REQUIRED";

/// The running program: its path and the file it was started from.
static PROGRAM: OnceLock<(PathBuf, FileId)> = OnceLock::new();
static REQUESTED: AtomicBool = AtomicBool::new(false);

/// Device and inode. Package managers write a new file and rename it.
type FileId = (u64, u64);

fn file_id(path: &Path) -> Option<FileId> {
    let data = std::fs::metadata(path).ok()?;
    Some((data.dev(), data.ino()))
}

/// Call at the start, while the path still leads to the running program.
pub fn remember() {
    if std::env::var_os(RESTART_REQUIRED).is_some() {
        backends::request_restart();
    }
    if let Ok(path) = std::env::current_exe()
        && let Some(id) = file_id(&path)
    {
        let _ = PROGRAM.set((path, id));
    }
}

/// Whether another version of Atlas was installed since the start.
pub fn replaced() -> bool {
    PROGRAM.get().is_some_and(|(path, id)| changed(path, *id))
}

/// `false` also while there is no file, e.g. when Atlas was removed.
fn changed(path: &Path, id: FileId) -> bool {
    file_id(path).is_some_and(|now| now != id)
}

/// Makes [`run_if_requested`] start Atlas again.
pub fn request() {
    REQUESTED.store(true, Ordering::Relaxed);
}

/// Call after the main loop ended.
pub fn run_if_requested() {
    if !REQUESTED.load(Ordering::Relaxed) {
        return;
    }
    let Some((path, _)) = PROGRAM.get() else {
        return;
    };
    let mut command = std::process::Command::new(path);
    if backends::restart_required() {
        command.env(RESTART_REQUIRED, "1");
    }
    // Only returns when it failed.
    eprintln!("atlas: reopening: {}", command.exec());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_a_new_program_file() {
        let dir = std::env::temp_dir().join(format!("atlas-reopen-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (program, new) = (dir.join("atlas"), dir.join("atlas.new"));
        std::fs::write(&program, "1").unwrap();
        let id = file_id(&program).unwrap();
        assert!(!changed(&program, id));
        std::fs::write(&new, "2").unwrap();
        std::fs::rename(&new, &program).unwrap();
        assert!(changed(&program, id));
        std::fs::remove_file(&program).unwrap();
        assert!(!changed(&program, id), "removed, nothing to open");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
