use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::controller_store::RunSpec;
use super::recovery_batch::{ProjectGroup, SnapshotReport};
use super::recovery_codex::RecoveryPlan;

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
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) recovery_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) recovery: Option<RecoveryInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) recovery_plan: Option<RecoveryPlan>,
    #[serde(default, alias = "nextRecoveryAt", skip_serializing_if = "Option::is_none")]
    pub(crate) retry_at: Option<i64>,
    #[serde(default, skip_serializing_if = "no_retries")]
    pub(crate) recovery_attempts: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) context: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) auth_profile: Option<uuid::Uuid>,
    pub state: JobState,
    pub detail: String,
}

fn no_retries(value: &u8) -> bool {
    *value == 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum JobState {
    Pending,
    Analyzing,
    Running,
    Completed,
    NeedsAttention,
    Cancelled,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct RecoveryInput {
    pub(crate) group: ProjectGroup,
    pub(crate) snapshot: SnapshotReport,
}

impl ProjectQueue {
    pub(crate) fn queued(&self) -> Option<&ProjectJob> {
        self.ready(i64::MAX)
    }

    pub(crate) fn ready(&self, now: i64) -> Option<&ProjectJob> {
        self.ready_where(now, |_| true)
    }

    pub(crate) fn ready_where(
        &self,
        now: i64,
        eligible: impl Fn(&ProjectJob) -> bool,
    ) -> Option<&ProjectJob> {
        self.enabled
            .then(|| {
                self.items.iter().find(|job| {
                    matches!(job.state, JobState::Pending | JobState::Analyzing)
                        && job.retry_at.is_none_or(|retry| retry <= now)
                        && eligible(job)
                })
            })
            .flatten()
    }

    pub(crate) fn set_state(&mut self, id: &str, state: JobState, detail: String) {
        if let Some(job) = self.items.iter_mut().find(|job| job.id == id) {
            job.state = state;
            job.detail = detail;
            job.retry_at = None;
        }
    }
}
