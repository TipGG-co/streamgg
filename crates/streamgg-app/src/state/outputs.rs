//! The outputs as the engine has them: whether the media backend runs, the stream, the recording
//! and the replay buffer, and what they have to tell the user.

use streamgg_engine::{Change, ChangeSet, OutputReport, Outputs, Snapshot};

#[derive(Debug, Clone)]
pub struct OutputMirror {
    /// The last [`ChangeSet::revision`] applied; older and repeated sets are skipped.
    pub revision: u32,
    /// False in a build without a media backend and when it did not start.
    pub media_backend: bool,
    pub outputs: Outputs,
    pub report: OutputReport,
}

impl OutputMirror {
    pub fn new(snapshot: &Snapshot) -> Self {
        Self {
            revision: snapshot.revision,
            media_backend: snapshot.media_backend,
            outputs: snapshot.outputs,
            report: snapshot.output_report.clone(),
        }
    }

    /// Applies `set` when it is newer than what the mirror has. True when it touched this domain.
    pub fn apply(&mut self, set: &ChangeSet) -> bool {
        if set.revision <= self.revision {
            return false;
        }
        let mut touched = false;
        for change in &set.changes {
            touched |= match change {
                Change::Snapshot(snapshot) => {
                    *self = Self::new(snapshot);
                    true
                }
                Change::Outputs(outputs) => {
                    self.outputs = *outputs;
                    true
                }
                Change::OutputReport(report) => {
                    self.report = report.clone();
                    true
                }
                _ => false,
            };
        }
        self.revision = set.revision;
        touched
    }
}
