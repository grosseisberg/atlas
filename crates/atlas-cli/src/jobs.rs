//! Runs operations one after another with a progress line, and stops them
//! with Ctrl+C the way the window's cancel button does (ADR-035).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use atlas_core::AtlasError;
use atlas_core::appimage::AppImageManager;
use atlas_core::backends::{Backend, Progress, ProgressStage, ProgressTx};
use atlas_core::i18n::tr;
use atlas_core::operation::Operation;
use atlas_core::text;
use tokio::sync::mpsc;

use crate::{CANCELLED, Cli, FAILED, Failure, Outcome};

/// What a job does.
pub enum Work {
    Store {
        backend: Arc<dyn Backend>,
        id: String,
        operation: Operation,
    },
    AddAppImage(PathBuf),
    UpdateAppImage(String),
    RemoveAppImage {
        id: String,
        keep_file: bool,
    },
}

pub struct Job {
    pub name: String,
    pub work: Work,
}

impl Job {
    fn operation(&self) -> Operation {
        match &self.work {
            Work::Store { operation, .. } => *operation,
            Work::AddAppImage(_) => Operation::Install,
            Work::UpdateAppImage(_) => Operation::Update,
            Work::RemoveAppImage { .. } => Operation::Remove,
        }
    }
}

impl Cli {
    /// Runs every job; a failure does not stop the others, Ctrl+C does.
    pub async fn run_jobs(&self, jobs: Vec<Job>) -> Outcome {
        let agent = self.password_agent();
        let count = jobs.len();
        let mut failed = 0;
        let mut outcome = Ok(());
        for job in jobs {
            let operation = job.operation();
            self.term.progress(&job.name, operation, None);
            let result = self.run_job(&job).await;
            self.term.clear_status();
            match result {
                Ok(message) => self.term.done(&message),
                Err(AtlasError::Cancelled) => {
                    let message = text::cancelled_toast(operation, &job.name);
                    outcome = Err(Failure::new(CANCELLED, message));
                    break;
                }
                Err(error) => {
                    failed += 1;
                    let message = text::operation_toast(operation, &job.name, false);
                    self.term.problem(&format!("{message}: {error}"));
                }
            }
        }
        if let Some(mut agent) = agent {
            let _ = agent.kill().await;
        }
        outcome?;
        match failed {
            0 => Ok(()),
            // The only failure was already explained.
            _ if count == 1 => Err(Failure::new(FAILED, String::new())),
            n => Err(Failure::error(tr!("{0} of {1} failed", n, count))),
        }
    }

    /// Runs one job and returns the sentence for its success.
    async fn run_job(&self, job: &Job) -> atlas_core::Result<String> {
        let operation = job.operation();
        let interrupted = Arc::new(AtomicBool::new(false));
        let (cancel_tx, mut cancel_rx) = mpsc::unbounded_channel();
        let flag = Arc::clone(&interrupted);
        let watcher = tokio::spawn(async move {
            while tokio::signal::ctrl_c().await.is_ok() {
                flag.store(true, Ordering::Relaxed);
                if cancel_tx.send(()).is_err() {
                    break;
                }
            }
        });
        let draw = |p: Progress| self.term.progress(&job.name, operation, Some(&p));
        let result = match &job.work {
            Work::Store { backend, id, .. } => operation
                .run_cancellable(backend.as_ref(), id, draw, cancel_rx, |e| {
                    self.term.clear_status();
                    self.term.note(&tr!("Cannot stop now: {0}", e));
                })
                .await
                .map(|()| text::operation_toast(operation, &job.name, true)),
            work => {
                let manager = AppImageManager::new(&self.config.appimage)?;
                run_appimage(&manager, work, &job.name, draw, &mut cancel_rx).await
            }
        };
        watcher.abort();
        // The terminal sends Ctrl+C to the tools a backend started as well,
        // so they may fail before the request arrives.
        match result {
            Err(_) if interrupted.load(Ordering::Relaxed) => Err(AtlasError::Cancelled),
            other => other,
        }
    }

    /// Asks for the password in the terminal where no desktop does it, e.g.
    /// over SSH. With an agent of the desktop running this one stays unused.
    fn password_agent(&self) -> Option<tokio::process::Child> {
        if !self.term.interactive {
            return None;
        }
        tokio::process::Command::new("pkttyagent")
            .arg("--fallback")
            .arg("--process")
            .arg(std::process::id().to_string())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()
    }
}

/// Adds, updates or removes an AppImage. Only a download can be cancelled:
/// the rest is short and changes files that belong together.
async fn run_appimage(
    manager: &AppImageManager,
    work: &Work,
    name: &str,
    mut draw: impl FnMut(Progress),
    cancel: &mut mpsc::UnboundedReceiver<()>,
) -> atlas_core::Result<String> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let running = appimage_work(manager, work, name, tx);
    tokio::pin!(running);
    let mut downloading = matches!(work, Work::UpdateAppImage(_));
    loop {
        tokio::select! {
            result = &mut running => return result,
            Some(progress) = rx.recv() => {
                if progress.stage == ProgressStage::Installing {
                    downloading = false;
                }
                draw(progress);
            }
            Some(()) = cancel.recv(), if downloading => {
                break;
            }
        }
    }
    if let Work::UpdateAppImage(id) = work {
        manager.discard_download(id).await;
    }
    Err(AtlasError::Cancelled)
}

async fn appimage_work(
    manager: &AppImageManager,
    work: &Work,
    name: &str,
    progress: ProgressTx,
) -> atlas_core::Result<String> {
    match work {
        Work::AddAppImage(file) => {
            manager.integrate_reporting(file, &progress).await?;
            Ok(text::operation_toast(Operation::Install, name, true))
        }
        Work::UpdateAppImage(id) => {
            let stats = manager.update(id, progress).await?;
            let done = text::updated_toast(name, None);
            Ok(match stats {
                Some(stats) => text::delta_toast(done, &stats),
                None => tr!("{0} is up to date", name),
            })
        }
        Work::RemoveAppImage { id, keep_file } => {
            manager.remove(id, *keep_file).await?;
            Ok(text::operation_toast(Operation::Remove, name, true))
        }
        Work::Store { .. } => Ok(String::new()),
    }
}
