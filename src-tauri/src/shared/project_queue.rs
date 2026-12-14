use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::controller_store::RunSpec;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectQueue {
    pub enabled: bool,
    pub items: Vec<ProjectJob>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectJob {
    pub id: String,
    pub repo: PathBuf,
    pub base: String,
    pub spec: RunSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) context: Option<String>,
    pub state: JobState,
    pub detail: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum JobState {
    Pending,
    Running,
    Completed,
    NeedsAttention,
    Cancelled,
}

impl ProjectQueue {
    pub(crate) fn queued(&self) -> Option<&ProjectJob> {
        self.enabled
            .then(|| self.items.iter().find(|job| job.state == JobState::Pending))
            .flatten()
    }

    pub(crate) fn set_state(&mut self, id: &str, state: JobState, detail: String) {
        if let Some(job) = self.items.iter_mut().find(|job| job.id == id) {
            job.state = state;
            job.detail = detail;
        }
    }
}
