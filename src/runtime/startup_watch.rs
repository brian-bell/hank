//! Journal coverage during the launch refresh. The runtime serializes report
//! observation, export starts, and the handoff to normal live refresh.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::app::RefreshScope;
use crate::watch::Report;

pub(super) enum StartupOutcome {
    Complete,
    Incomplete,
}

#[derive(Default)]
pub(super) struct StartupWatch {
    active: Option<Changes>,
}

#[derive(Default)]
struct Changes {
    pending: BTreeSet<PathBuf>,
    covered: BTreeSet<PathBuf>,
    full: bool,
}

impl StartupWatch {
    pub(super) fn begin(&mut self) {
        self.active = Some(Changes::default());
    }

    pub(super) fn observe(&mut self, report: &Report) {
        let Some(changes) = &mut self.active else {
            return;
        };
        match report {
            Report::Changed { repo, .. } => {
                changes.pending.insert(repo.clone());
            }
            Report::Rebaseline { .. } => changes.full = true,
            Report::Warning(_) => {}
        }
    }

    /// An export provisionally covers reports already observed for this repo.
    /// A later report for the same repo goes back into `pending`.
    pub(super) fn before_export(&mut self, repo: &Path) {
        if let Some(changes) = &mut self.active
            && let Some(repo) = changes.pending.take(repo)
        {
            changes.covered.insert(repo);
        }
    }

    /// Startup tracks individual reports. Once finished, forward every batch,
    /// including one whose reports were already covered by startup exports.
    pub(super) fn forward_batch(&self, scope: RefreshScope) -> Option<RefreshScope> {
        self.active.is_none().then_some(scope)
    }

    pub(super) fn finish(&mut self, outcome: StartupOutcome) -> Option<RefreshScope> {
        let mut changes = self.active.take()?;
        if changes.full {
            return Some(RefreshScope::Full);
        }
        if matches!(outcome, StartupOutcome::Incomplete) {
            changes.pending.extend(changes.covered);
        }
        (!changes.pending.is_empty()).then_some(RefreshScope::Repos(changes.pending))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watch::Checkpoint;

    fn change(repo: &str, seq: u64) -> Report {
        Report::Changed {
            repo: PathBuf::from(repo),
            checkpoint: Checkpoint {
                seq,
                ts: format!("t{seq}"),
            },
        }
    }

    fn repos(paths: &[&str]) -> RefreshScope {
        RefreshScope::Repos(paths.iter().map(PathBuf::from).collect())
    }

    #[test]
    fn startup_exports_cover_earlier_reports_and_leave_racing_reports_pending() {
        let mut watch = StartupWatch::default();
        watch.begin();
        watch.observe(&change("/a", 1));
        watch.observe(&change("/b", 1));
        watch.before_export(Path::new("/a"));
        watch.observe(&change("/a", 2));
        watch.before_export(Path::new("/b"));

        assert_eq!(watch.finish(StartupOutcome::Complete), Some(repos(&["/a"])));
    }

    #[test]
    fn incomplete_startup_restores_covered_reports_alongside_pending_reports() {
        let mut watch = StartupWatch::default();
        watch.begin();
        watch.observe(&change("/a", 1));
        watch.before_export(Path::new("/a"));
        watch.before_export(Path::new("/b"));
        watch.observe(&change("/b", 1));

        assert_eq!(
            watch.finish(StartupOutcome::Incomplete),
            Some(repos(&["/a", "/b"]))
        );
    }

    #[test]
    fn startup_truncation_requests_a_full_refresh_even_after_export() {
        let mut watch = StartupWatch::default();
        watch.begin();
        watch.observe(&Report::Rebaseline { repo: "/a".into() });
        watch.before_export(Path::new("/a"));
        watch.observe(&change("/b", 1));

        assert_eq!(
            watch.finish(StartupOutcome::Complete),
            Some(RefreshScope::Full)
        );
    }

    #[test]
    fn a_batch_for_covered_reports_is_forwarded_after_startup_finishes() {
        let mut watch = StartupWatch::default();
        watch.begin();
        watch.observe(&change("/a", 1));
        watch.before_export(Path::new("/a"));

        let batch = repos(&["/a"]);
        assert_eq!(watch.forward_batch(batch.clone()), None);
        assert_eq!(watch.finish(StartupOutcome::Complete), None);
        assert_eq!(watch.forward_batch(batch.clone()), Some(batch));
    }
}
