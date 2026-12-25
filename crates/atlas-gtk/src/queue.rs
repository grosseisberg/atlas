//! Operations waiting for their turn (ADR-035). One operation runs at a
//! time; requests made meanwhile wait here in order. "Update All" puts its
//! items here as a batch, reported once when the last one finished.
//!
//! Toolkit-free: the window starts the jobs and shows the queue.

use std::collections::VecDeque;

use crate::detail::Running;
use crate::updates::Target;

/// Something to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Job {
    /// An operation on a store package or system component; `target` is its
    /// row on the updates page.
    Store {
        running: Running,
        name: String,
        target: Target,
    },
    /// An AppImage update.
    AppImage { id: String },
}

impl Job {
    pub fn target(&self) -> Target {
        match self {
            Self::Store { target, .. } => target.clone(),
            Self::AppImage { id } => Target::AppImage { id: id.clone() },
        }
    }

    /// Whether this job acts on `target`. Store packages and system
    /// components compare by format and id, so the detail page (which only
    /// knows packages) finds either.
    pub fn is_for(&self, target: &Target) -> bool {
        match (self, target) {
            (
                Self::Store { running, .. },
                Target::Store { format, id } | Target::System { format, id },
            ) => running.format == *format && running.id == *id,
            (Self::AppImage { id }, Target::AppImage { id: other }) => id == other,
            _ => false,
        }
    }
}

/// Outcome counts of "Update All".
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Batch {
    pub updated: usize,
    pub failed: usize,
}

#[derive(Debug, Default)]
pub struct Queue {
    /// Waiting jobs, next first; `true` marks "Update All" items.
    jobs: VecDeque<(Job, bool)>,
    /// Counts of the "Update All" run, while one is going on.
    batch: Option<Batch>,
}

impl Queue {
    pub fn is_empty(&self) -> bool {
        self.jobs.is_empty()
    }

    /// Adds `job` at the end (or the front with `first`) unless it or
    /// `running` already act on the same thing; `false` when skipped.
    pub fn push(&mut self, job: Job, batch: bool, first: bool, running: Option<&Target>) -> bool {
        let target = job.target();
        let duplicate = running.is_some_and(|r| job.is_for(r) || *r == target)
            || self.jobs.iter().any(|(j, _)| j.is_for(&target));
        if duplicate {
            return false;
        }
        if batch {
            self.batch.get_or_insert_default();
        }
        if first {
            self.jobs.push_front((job, batch));
        } else {
            self.jobs.push_back((job, batch));
        }
        true
    }

    /// The next job and whether it belongs to "Update All".
    pub fn pop(&mut self) -> Option<(Job, bool)> {
        self.jobs.pop_front()
    }

    /// Drops the waiting job for `target`; `false` when none waits.
    pub fn remove(&mut self, target: &Target) -> bool {
        let before = self.jobs.len();
        self.jobs.retain(|(job, _)| !job.is_for(target));
        self.jobs.len() != before
    }

    /// Records the outcome of a finished "Update All" item.
    pub fn record(&mut self, ok: bool) {
        if let Some(batch) = &mut self.batch {
            if ok {
                batch.updated += 1;
            } else {
                batch.failed += 1;
            }
        }
    }

    /// Ends "Update All" when none of its items waits and `running_batch`
    /// (whether the running job is one) is false, returning its counts.
    pub fn finish_batch(&mut self, running_batch: bool) -> Option<Batch> {
        if running_batch || self.jobs.iter().any(|(_, batch)| *batch) {
            return None;
        }
        self.batch.take()
    }

    /// Updates page rows of the waiting jobs.
    pub fn targets(&self) -> Vec<Target> {
        self.jobs.iter().map(|(job, _)| job.target()).collect()
    }

    /// Waiting store operations, for the detail page.
    pub fn runnings(&self) -> Vec<Running> {
        self.jobs
            .iter()
            .filter_map(|(job, _)| match job {
                Job::Store { running, .. } => Some(running.clone()),
                Job::AppImage { .. } => None,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atlas_core::model::PackageFormat;
    use atlas_core::operation::Operation;

    fn store(id: &str, operation: Operation) -> Job {
        Job::Store {
            running: Running {
                format: PackageFormat::Flatpak,
                id: id.to_owned(),
                operation,
            },
            name: id.to_owned(),
            target: Target::Store {
                format: PackageFormat::Flatpak,
                id: id.to_owned(),
            },
        }
    }

    fn target(id: &str) -> Target {
        Target::Store {
            format: PackageFormat::Flatpak,
            id: id.to_owned(),
        }
    }

    #[test]
    fn runs_in_order_and_skips_duplicates() {
        let mut queue = Queue::default();
        assert!(queue.push(store("a", Operation::Install), false, false, None));
        assert!(queue.push(store("b", Operation::Remove), false, false, None));
        // The same package again, or the one running, is not queued twice.
        assert!(!queue.push(store("a", Operation::Remove), false, false, None));
        assert!(!queue.push(
            store("c", Operation::Install),
            false,
            false,
            Some(&target("c"))
        ));
        assert!(queue.push(store("d", Operation::Update), false, true, None));
        assert_eq!(queue.targets(), [target("d"), target("a"), target("b")]);
        assert_eq!(queue.pop().map(|(j, _)| j.target()), Some(target("d")));
    }

    #[test]
    fn removing_finds_system_components_by_package() {
        let mut queue = Queue::default();
        let mut job = store("runtime/org.gnome.Platform/x86_64/50", Operation::Update);
        if let Job::Store {
            target, running, ..
        } = &mut job
        {
            *target = Target::System {
                format: running.format,
                id: running.id.clone(),
            };
        }
        queue.push(job, false, false, None);
        queue.push(Job::AppImage { id: "tool".into() }, false, false, None);
        assert_eq!(queue.runnings().len(), 1);
        assert!(queue.remove(&target("runtime/org.gnome.Platform/x86_64/50")));
        assert!(!queue.remove(&target("missing")));
        assert!(queue.remove(&Target::AppImage { id: "tool".into() }));
        assert!(queue.is_empty());
    }

    #[test]
    fn batch_reports_once_its_items_are_done() {
        let mut queue = Queue::default();
        queue.push(store("a", Operation::Update), true, false, None);
        queue.push(store("b", Operation::Update), true, false, None);
        queue.push(store("c", Operation::Install), false, false, None);
        let (_, batch) = queue.pop().unwrap();
        assert!(batch);
        queue.record(true);
        assert_eq!(queue.finish_batch(false), None, "b still waits");
        queue.pop();
        assert_eq!(queue.finish_batch(true), None, "b runs");
        queue.record(false);
        assert_eq!(
            queue.finish_batch(false),
            Some(Batch {
                updated: 1,
                failed: 1
            })
        );
        assert_eq!(queue.finish_batch(false), None, "reported once");
    }
}
