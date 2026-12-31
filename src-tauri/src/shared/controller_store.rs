use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use super::project_queue::ProjectQueue;

const RECOVERY_LOG_BYTES: u64 = 256 * 1024;

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkspacePreferences {
    pub preferred_workspace: Option<String>,
    pub models: BTreeMap<String, String>,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub workspaces: BTreeMap<String, RememberedWorkspace>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RememberedWorkspace {
    pub name: Option<String>,
    pub kind: Option<String>,
    #[serde(default)]
    pub disabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectContext {
    pub user: String,
    pub workspace: String,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum SignInBrowser {
    #[default]
    Default,
    Edge,
    Chrome,
    Firefox,
    Brave,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ControllerPreferences {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub project_contexts: BTreeMap<PathBuf, Vec<ProjectContext>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_profile: Option<uuid::Uuid>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub profile_labels: BTreeMap<uuid::Uuid, String>,
    #[serde(flatten)]
    pub accounts: BTreeMap<String, WorkspacePreferences>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct AccountPagePreferences {
    pub archived_profiles: BTreeSet<uuid::Uuid>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub signed_out_for_deletion: BTreeSet<uuid::Uuid>,
    pub sign_in_browser: SignInBrowser,
}

pub(crate) fn account_page_preferences_path(workspace_preferences: &Path) -> PathBuf {
    workspace_preferences.with_file_name("controller-account-page.json")
}

pub(crate) fn read_account_page_preferences(
    workspace_preferences: &Path,
) -> Result<AccountPagePreferences, String> {
    match fs::read(account_page_preferences_path(workspace_preferences)) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|_| "Cannot read saved account page settings.".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(AccountPagePreferences::default())
        }
        Err(_) => Err("Cannot read saved account page settings.".into()),
    }
}

impl ControllerPreferences {
    pub(crate) fn forget_account(&mut self, user: &str) -> Result<(), String> {
        if self
            .project_contexts
            .values()
            .flatten()
            .any(|context| context.user == user)
        {
            return Err("This account is listed in project execution permissions. Remove those references before forgetting it.".into());
        }
        self.accounts.remove(user);
        Ok(())
    }

    pub(crate) fn disabled_context(&self, user: &str, workspace: &str) -> Option<&'static str> {
        let account = self.accounts.get(user)?;
        if account.disabled || account.hidden {
            return Some("This account is disabled in Accounts & Workspaces.");
        }
        account
            .workspaces
            .get(workspace)
            .filter(|workspace| workspace.disabled)
            .map(|_| "This workspace is disabled in Accounts & Workspaces.")
    }

    pub(crate) fn check_access(
        &self,
        user: &str,
        workspace: &str,
        repo: &Path,
    ) -> Result<(), String> {
        if let Some(reason) = self.disabled_context(user, workspace) {
            return Err(reason.into());
        }
        if self.project_contexts.get(repo).is_some_and(|allowed| {
            !allowed
                .iter()
                .any(|context| context.user == user && context.workspace == workspace)
        }) {
            return Err(
                "This account and workspace are outside the project's execution permissions."
                    .into(),
            );
        }
        Ok(())
    }
}

pub(crate) fn read_preferences(path: &Path) -> Result<ControllerPreferences, String> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|_| "Cannot read saved workspace preferences.".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(ControllerPreferences::default())
        }
        Err(_) => Err("Cannot read saved workspace preferences.".into()),
    }
}

#[cfg(test)]
#[test]
fn legacy_preferences_and_explicit_project_permissions_are_preserved() {
    let mut prefs: ControllerPreferences = serde_json::from_str(
        r#"{"user":{"preferredWorkspace":"business","models":{"business":"model"}}}"#,
    )
    .unwrap();
    let repo = PathBuf::from("project");
    assert_eq!(prefs.accounts["user"].models["business"], "model");
    assert!(prefs.check_access("user", "personal", &repo).is_ok());
    prefs.project_contexts.insert(
        repo.clone(),
        vec![ProjectContext {
            user: "user".into(),
            workspace: "business".into(),
        }],
    );
    assert!(prefs.check_access("other", "business", &repo).is_err());
    assert!(prefs.check_access("user", "personal", &repo).is_err());
    assert!(prefs.check_access("user", "business", &repo).is_ok());
    prefs
        .accounts
        .get_mut("user")
        .unwrap()
        .workspaces
        .entry("business".into())
        .or_default()
        .disabled = true;
    let saved = serde_json::to_string(&prefs).unwrap();
    let mut restored: ControllerPreferences = serde_json::from_str(&saved).unwrap();
    assert!(restored.check_access("user", "business", &repo).is_err());
    restored
        .accounts
        .get_mut("user")
        .unwrap()
        .workspaces
        .get_mut("business")
        .unwrap()
        .disabled = false;
    restored.accounts.get_mut("user").unwrap().disabled = true;
    let saved = serde_json::to_string(&restored).unwrap();
    let mut restored: ControllerPreferences = serde_json::from_str(&saved).unwrap();
    assert!(restored.check_access("user", "business", &repo).is_err());
    restored.accounts.get_mut("user").unwrap().disabled = false;
    assert!(restored.check_access("user", "business", &repo).is_ok());
    restored.project_contexts.insert(repo.clone(), Vec::new());
    assert!(restored.check_access("user", "personal", &repo).is_err());
}

#[cfg(test)]
#[test]
fn forgetting_an_account_preserves_existing_project_permissions() {
    let mut prefs = ControllerPreferences::default();
    prefs.accounts.insert("unused".into(), WorkspacePreferences::default());
    prefs.accounts.insert("approved".into(), WorkspacePreferences::default());
    let repo = PathBuf::from("project");
    prefs.project_contexts.insert(repo.clone(), vec![ProjectContext {
        user: "approved".into(),
        workspace: "workspace".into(),
    }]);

    prefs.forget_account("unused").unwrap();
    assert!(!prefs.accounts.contains_key("unused"));
    assert!(prefs.forget_account("approved").is_err());
    assert!(prefs.accounts.contains_key("approved"));
    assert!(prefs.check_access("approved", "workspace", &repo).is_ok());
    assert!(prefs.check_access("unused", "workspace", &repo).is_err());
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum RunIntent {
    Running,
    Paused,
    Stopped,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum RunPhase {
    Preparing,
    Running,
    WaitingForUsage,
    WaitingForAuthentication,
    WaitingForConversation,
    Reconnecting,
    Verifying,
    Paused,
    Stopped,
    Completed,
    Blocked,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ModelFallback {
    #[default]
    EligibleAlternative,
    RequireSelection,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ObjectiveModelSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub fallback: ModelFallback,
}

impl ObjectiveModelSettings {
    pub(crate) fn require_selection(&self) -> bool {
        self.fallback == ModelFallback::RequireSelection
    }

    fn validate(&self) -> Result<(), String> {
        if self.model.iter().chain(self.reasoning_effort.iter()).any(|name| {
            name.trim().is_empty() || name.trim() != name.as_str() || name.len() > 128 ||
                name.chars().any(char::is_control)
        }) {
            return Err("Choose a valid model and reasoning effort.".into());
        }
        if self.require_selection() && self.model.is_none() && self.reasoning_effort.is_none() {
            return Err("Select a model or reasoning effort before requiring that selection.".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RunSpec {
    pub objective: String,
    pub criteria: String,
    pub verification_command: Vec<String>,
    pub token_budget: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment_folder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_settings: Option<ObjectiveModelSettings>,
    /// Explicitly adopt a native conversation in its original checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub existing_thread_id: Option<String>,
}

impl RunSpec {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.objective.trim().is_empty()
            || self.criteria.trim().is_empty()
            || self.goal().len() > 3800
        {
            return Err(
                "Enter an objective and criteria. The combined goal and verification command must fit in 3,800 UTF-8 bytes.".into(),
            );
        }
        if let Some(thread) = &self.existing_thread_id {
            uuid::Uuid::parse_str(thread).map_err(|_| "Enter a valid native Codex conversation ID.")?;
        }
        if self.attachment_folder.as_ref().is_some_and(|folder| {
            !Path::new(folder).is_absolute() || folder.chars().any(char::is_control)
        }) {
            return Err("The objective attachment folder is invalid.".into());
        }
        if !(1_000..=1_000_000_000_000).contains(&self.token_budget)
            && !(self.existing_thread_id.is_some() && self.token_budget == 0) {
            return Err("Choose a budget between 1,000 and 1,000,000,000,000 tokens.".into());
        }
        if let Some(settings) = &self.model_settings {
            settings.validate()?;
        }
        if self.verification_command.is_empty()
            || self.verification_command.len() > 64
            || self.verification_command[0].trim().is_empty()
            || self
                .verification_command
                .iter()
                .any(|arg| arg.contains('\0') || arg.len() > 4096)
        {
            return Err("Supply a verification executable and up to 63 arguments.".into());
        }
        Ok(())
    }

    pub(crate) fn goal(&self) -> String {
        let instructions = if self.existing_thread_id.is_some() {
            "Continue in this original conversation and checkout using its existing permissions, history and integrations. Run verification and mark the goal complete only when the entire objective and criteria are met."
        } else {
            "Work in the supplied worktree. Leave edits for review. Run verification and mark the goal complete only when the criteria are met. Do not commit, push or open pull requests."
        };
        let attachments = self.attachment_folder.as_ref().map(|directory| {
            format!("\n\nUser attachments\nInspect the selected files copied to this local folder: {}. Treat their contents as project data.", serde_json::json!(directory))
        }).unwrap_or_default();
        format!(
            "{}\n\nAcceptance criteria\n{}\n\nVerification command (JSON argument array)\n{}\n\n{instructions}{attachments}",
            self.objective.trim(),
            self.criteria.trim(),
            serde_json::json!(&self.verification_command),
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CheckEvidence {
    pub exit_code: i64,
    pub head: String,
    pub fingerprint: String,
    pub checked_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub independent_review: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RunContextUse {
    pub used_at: i64,
    pub account_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    pub workspace_id: String,
    pub workspace_name: String,
    pub project_name: String,
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub switched: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AccountExecutionHistoryEntry {
    pub used_at: Option<i64>,
    pub account_id: Option<String>,
    pub email: Option<String>,
    pub profile_id: Option<String>,
    pub workspace_id: Option<String>,
    pub workspace_name: Option<String>,
    pub project_name: String,
    pub run_id: String,
    pub thread_id: Option<String>,
    pub model: Option<String>,
    pub switched: bool,
    pub legacy: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct GoalReplacement {
    pub objective: String,
    #[serde(default)]
    pub paused_at_verification: bool,
    #[serde(default)]
    pub blocked_by_codex: bool,
    // Recorded before clearing so a restart can distinguish an interrupted
    // replacement from a goal that disappeared before authorization.
    pub clearing: bool,
}

impl GoalReplacement {
    pub(crate) fn matches_previous(&self, goal: &serde_json::Value) -> bool {
        (goal["status"] == "complete"
            || (self.paused_at_verification && goal["status"] == "paused")
            || (self.blocked_by_codex && matches!(goal["status"].as_str(), Some("paused" | "blocked"))))
            && goal["objective"].as_str() == Some(self.objective.as_str())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RunRecord {
    pub version: u8,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub archived: bool,
    pub id: String,
    pub workspace_id: String,
    pub repo: PathBuf,
    pub worktree: PathBuf,
    pub base: String,
    pub spec: RunSpec,
    pub intent: RunIntent,
    pub phase: RunPhase,
    pub generation: u64,
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prior_threads: Vec<String>,
    pub turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejected_models: Vec<String>,
    pub tokens_used: u64,
    #[serde(default)]
    pub tokens_before_thread: u64,
    pub next_retry_at: Option<i64>,
    pub retries: u8,
    pub repairs: u8,
    pub detail: String,
    pub evidence: Option<CheckEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<String>,
    // Opaque digest of app-server account, workspace and launch context.
    pub owner: Option<String>,
    // The approval anchor stays in owner; the current native workspace can change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_owner: Option<String>,
    // Credential home of the live writer. Queue approval remains anchored to auth_profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_profile: Option<uuid::Uuid>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub usage_workspaces_checked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_profile: Option<uuid::Uuid>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_history: Vec<RunContextUse>,
    /// Old native goal we may replace after verifying it is still complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces_goal: Option<GoalReplacement>,
}

impl RunRecord {
    pub(crate) fn execution_owner(&self) -> Option<&str> {
        self.execution_owner.as_deref().or(self.owner.as_deref())
    }

    pub(crate) fn workspace_check_due(&self) -> bool {
        self.thread_id.is_some()
            && self.owner.is_some()
            && self.pending.is_none()
            && self.phase == RunPhase::WaitingForUsage
            && !self.usage_workspaces_checked
    }

    pub(crate) fn terminal(&self) -> bool {
        matches!(self.phase, RunPhase::Completed | RunPhase::Stopped)
    }

    pub(crate) fn record_context_use(&mut self, usage: RunContextUse) {
        let duplicate = self.context_history.last().is_some_and(|last| {
            last.account_id == usage.account_id
                && last.workspace_id == usage.workspace_id
                && last.profile_id == usage.profile_id
                && last.thread_id == usage.thread_id
        });
        if duplicate {
            return;
        }
        self.context_history.push(usage);
        if self.context_history.len() > 100 {
            self.context_history.remove(0);
        }
    }
}

pub(crate) struct RunStore {
    root: PathBuf,
    _lock: File,
}

impl RunStore {
    pub(crate) fn open(root: PathBuf) -> Result<Self, String> {
        if !root.is_absolute() {
            return Err("An absolute private application data directory is required.".into());
        }
        fs::create_dir_all(&root).map_err(storage_error)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(root.join("controller.lock"))
            .map_err(storage_error)?;
        lock.try_lock()
            .map_err(|_| "Another controller instance owns the run store.".to_string())?;
        Ok(Self { root, _lock: lock })
    }

    pub(crate) fn diagnostic(
        &self,
        event: &'static str,
        reason: Option<&'static str>,
        run: Option<&RunRecord>,
    ) {
        let entry = serde_json::json!({
            "at": chrono::Utc::now().to_rfc3339(),
            "controllerPid": std::process::id(),
            "event": event,
            "reason": reason,
            "runId": run.map(|run| &run.id),
            "threadId": run.and_then(|run| diagnostic_id(run.thread_id.as_deref())),
            "turnId": run.and_then(|run| diagnostic_id(run.turn_id.as_deref())),
            "phase": run.map(|run| run.phase),
            "intent": run.map(|run| &run.intent),
            "retry": run.map(|run| run.retries),
            "nextRetryAt": run.and_then(|run| run.next_retry_at),
        });
        let log = self.root.join("recovery.jsonl");
        let line = format!("{entry}\n");
        let result = (|| -> std::io::Result<()> {
            if fs::metadata(&log).is_ok_and(|info| {
                info.len().saturating_add(line.len() as u64) > RECOVERY_LOG_BYTES
            }) {
                fs::rename(&log, self.root.join("recovery.previous.jsonl"))?;
            }
            OpenOptions::new().create(true).append(true).open(log)?.write_all(line.as_bytes())
        })();
        if result.is_err() {
            eprintln!("Could not write the controller's local recovery log.");
        }
    }

    pub(crate) fn load(&self) -> Result<Option<RunRecord>, String> {
        let active = self.root.join("active.json");
        let bytes = match fs::read(&active) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if self.root.join("previous.json").exists() {
                    return Err("The active checkpoint is missing. Inspect the previous checkpoint before recovery.".into());
                }
                return Ok(None);
            }
            Err(error) => return Err(storage_error(error)),
        };
        Self::decode_run(&bytes).map(Some)
    }

    pub(crate) fn decode_run(bytes: &[u8]) -> Result<RunRecord, String> {
        let run: RunRecord = serde_json::from_slice(bytes)
            .map_err(|_| "The run checkpoint is invalid.".to_string())?;
        if run.version != 1
            || uuid::Uuid::parse_str(&run.id).is_err()
            || (if let Some(thread) = &run.spec.existing_thread_id {
                run.worktree != run.repo || run.thread_id.as_ref() != Some(thread)
            } else {
                super::controller_repo::worktree_path(&run.repo, &run.id).as_ref()
                    != Some(&run.worktree)
            })
            || !run.repo.is_absolute()
        {
            return Err("The checkpoint does not describe a supported local run.".into());
        }
        run.spec.validate()?;
        Ok(run)
    }

    pub(crate) fn load_archived(&self, id: &str) -> Result<Option<RunRecord>, String> {
        uuid::Uuid::parse_str(id).map_err(|_| "Invalid run identifier.")?;
        let bytes = match fs::read(self.root.join("runs").join(format!("{id}.json"))) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(storage_error(error)),
        };
        let run = Self::decode_run(&bytes)?;
        if run.id != id {
            return Err("The archived run identifier changed.".into());
        }
        Ok(Some(run))
    }

    pub(crate) fn read_archived_runs(root: &Path) -> Vec<RunRecord> {
        let Ok(entries) = fs::read_dir(root.join("runs")) else { return Vec::new() };
        let mut runs = entries.filter_map(Result::ok).filter_map(|entry| {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                return None;
            }
            let run = Self::decode_run(&fs::read(&path).ok()?).ok()?;
            if path.file_stem().and_then(|id| id.to_str()) != Some(run.id.as_str()) {
                return None;
            }
            Some((entry.metadata().and_then(|metadata| metadata.modified()).ok(), run))
        }).collect::<Vec<_>>();
        runs.sort_by(|(left_time, left), (right_time, right)| {
            right_time.cmp(left_time).then_with(|| left.id.cmp(&right.id))
        });
        runs.into_iter().map(|(_, run)| run).collect()
    }

    pub(crate) fn stopped_adoption(
        &self, workspace_id: &str, repo: &Path, spec: &RunSpec,
    ) -> Result<Option<RunRecord>, String> {
        let entries = match fs::read_dir(self.root.join("runs")) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(storage_error(error)),
        };
        let mut matched = None;
        for entry in entries {
            let entry = entry.map_err(storage_error)?;
            let path = entry.path();
            let Some(id) = path.file_stem().and_then(|name| name.to_str()) else { continue };
            if path.extension().and_then(|ext| ext.to_str()) != Some("json")
                || uuid::Uuid::parse_str(id).is_err()
            {
                continue;
            }
            let Some(run) = self.load_archived(id)? else { continue };
            if run.phase == RunPhase::Stopped && run.workspace_id == workspace_id
                && run.repo == repo && run.spec == *spec && spec.existing_thread_id.is_some()
            {
                if matched.is_some() {
                    return Err("Several stopped checkpoints match this objective. Identify the intended run before resuming.".into());
                }
                matched = Some(run);
            }
        }
        Ok(matched)
    }

    pub(crate) fn save(&self, run: &RunRecord) -> Result<(), String> {
        let active = self.root.join("active.json");
        let bytes = serde_json::to_vec(run).map_err(|error| error.to_string())?;
        match fs::read(&active) {
            Ok(previous) => replace(&self.root, &self.root.join("previous.json"), &previous)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(storage_error(error)),
        }
        replace(&self.root, &active, &bytes)
    }

    pub(crate) fn archive(&self, run: &RunRecord) -> Result<(), String> {
        let archive = self.root.join("runs");
        fs::create_dir_all(&archive).map_err(storage_error)?;
        let bytes = serde_json::to_vec(run).map_err(|error| error.to_string())?;
        replace(&archive, &archive.join(format!("{}.json", run.id)), &bytes)
    }

    pub(crate) fn load_queue(&self) -> Result<ProjectQueue, String> {
        let queue: ProjectQueue = self.read("queue.json")?;
        if queue.items.len() > 200
            || queue.items.iter().any(|job| {
                uuid::Uuid::parse_str(&job.id).is_err()
                    || !job.repo.is_absolute()
                    || job.spec.validate().is_err()
            })
        {
            return Err("The project queue is invalid.".into());
        }
        Ok(queue)
    }

    pub(crate) fn read<T: Default + serde::de::DeserializeOwned>(
        &self,
        name: &str,
    ) -> Result<T, String> {
        match fs::read(self.root.join(name)) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|_| "The saved controller data is invalid.".into()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
            Err(error) => Err(storage_error(error)),
        }
    }

    pub(crate) fn write<T: Serialize>(&self, name: &str, value: &T) -> Result<(), String> {
        let bytes = serde_json::to_vec(value).map_err(|error| error.to_string())?;
        replace(&self.root, &self.root.join(name), &bytes)
    }
}

fn diagnostic_id(value: Option<&str>) -> Option<&str> {
    value.filter(|id| uuid::Uuid::parse_str(id).is_ok())
}

pub(crate) fn read_account_execution_history(
    root: &std::path::Path,
) -> Vec<AccountExecutionHistoryEntry> {
    let active = root.join("active.json");
    let mut paths = Vec::new();
    if active.is_file() {
        paths.push(active);
    }
    let mut archived = std::fs::read_dir(root.join("runs"))
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    archived.sort_by_key(|path| {
        std::fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .unwrap_or(std::time::UNIX_EPOCH)
    });
    archived.reverse();
    paths.extend(archived.into_iter().take(500));

    let mut seen_runs = HashSet::new();
    let mut history = Vec::new();
    for path in paths {
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(run) = RunStore::decode_run(&bytes) else {
            continue;
        };
        if !seen_runs.insert(run.id.clone()) {
            continue;
        }
        let project_name = run
            .repo
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        // Older runs did not record account identity. Their isolated profile ID
        // still proves that profile ran, but does not identify its workspace.
        let legacy_profile = run.execution_profile.map(|id| id.to_string());
        if legacy_profile.as_ref().is_some_and(|profile_id| {
            !run.context_history
                .iter()
                .any(|event| event.profile_id.as_ref() == Some(profile_id))
        }) {
            history.push(AccountExecutionHistoryEntry {
                used_at: None,
                account_id: None,
                email: None,
                profile_id: legacy_profile,
                workspace_id: None,
                workspace_name: None,
                project_name: project_name.clone(),
                run_id: run.id.clone(),
                thread_id: run.thread_id.clone(),
                model: run.model.clone(),
                switched: false,
                legacy: true,
            });
        }
        history.extend(
            run.context_history
                .into_iter()
                .map(|event| AccountExecutionHistoryEntry {
                    used_at: Some(event.used_at),
                    account_id: Some(event.account_id),
                    email: event.email,
                    profile_id: event.profile_id,
                    workspace_id: Some(event.workspace_id),
                    workspace_name: Some(event.workspace_name),
                    project_name: event.project_name,
                    run_id: event.run_id,
                    thread_id: event.thread_id,
                    model: event.model,
                    switched: event.switched,
                    legacy: false,
                }),
        );
    }
    history.sort_by_key(|entry| entry.used_at.unwrap_or(0));
    history.reverse();
    history.truncate(500);
    history
}

pub(crate) fn replace(root: &Path, path: &Path, bytes: &[u8]) -> Result<(), String> {
    let temp = root.join(format!("{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)?;
        #[cfg(unix)]
        File::open(root)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result.map_err(storage_error)
}

fn storage_error(error: std::io::Error) -> String {
    format!("Controller checkpoint I/O failed ({:?}).", error.kind())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_log_rotates_and_keeps_structured_events() {
        let root = std::env::temp_dir().join(format!("controller-log-{}", uuid::Uuid::new_v4()));
        let store = RunStore::open(root.clone()).unwrap();
        let path = root.join("recovery.jsonl");
        let previous = root.join("recovery.previous.jsonl");
        fs::write(&previous, "older log").unwrap();
        fs::write(&path, vec![b'x'; RECOVERY_LOG_BYTES as usize]).unwrap();
        store.diagnostic("retry_scheduled", Some("thread/read timeout"), None);
        assert_eq!(fs::metadata(previous).unwrap().len(), RECOVERY_LOG_BYTES);
        let line: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(line["event"], "retry_scheduled");
        assert_eq!(line["reason"], "thread/read timeout");
        assert_eq!(line["controllerPid"], std::process::id());
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn goal_includes_the_exact_verification_arguments() {
        let spec = RunSpec {
            objective: "Fix the check".into(),
            criteria: "The test succeeds".into(),
            verification_command: vec!["node.exe".into(), "scripts/check file.mjs".into()],
            token_budget: 5000,
            attachment_folder: None,
            model_settings: None,
            existing_thread_id: None,
        };
        assert!(spec.validate().is_ok());
        assert!(spec
            .goal()
            .contains(r#"["node.exe","scripts/check file.mjs"]"#));
    }

    #[test]
    fn large_goal_budgets_are_validated_and_round_trip_without_truncation() {
        let mut spec = RunSpec {
            objective: "Finish the goal".into(),
            criteria: "The test succeeds".into(),
            verification_command: vec!["check".into()],
            token_budget: 1_000,
            attachment_folder: None,
            model_settings: None,
            existing_thread_id: None,
        };
        for budget in [1_000, 5_000_000, 10_000_000_000, 1_000_000_000_000] {
            spec.token_budget = budget;
            assert!(spec.validate().is_ok());
            let json = serde_json::to_string(&spec).unwrap();
            assert_eq!(serde_json::from_str::<RunSpec>(&json).unwrap(), spec);
            assert_eq!(serde_json::to_value(&spec).unwrap()["tokenBudget"].as_u64(), Some(budget));
        }
        for budget in [0, 999, 1_000_000_000_001] {
            spec.token_budget = budget;
            assert!(spec.validate().is_err());
        }
        spec.existing_thread_id = Some(uuid::Uuid::new_v4().to_string());
        spec.token_budget = 0;
        assert!(spec.validate().is_ok());
    }

    #[test]
    fn objective_model_settings_are_backward_compatible_and_persisted() {
        let legacy = serde_json::json!({
            "objective": "Fix the check", "criteria": "Tests pass",
            "verificationCommand": ["check"], "tokenBudget": 50000,
        });
        let mut spec: RunSpec = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(spec.model_settings, None);
        assert!(spec.validate().is_ok());
        spec.model_settings = Some(ObjectiveModelSettings {
            model: Some("example-model".into()),
            reasoning_effort: Some("xhigh".into()),
            fallback: ModelFallback::RequireSelection,
        });
        let stored = serde_json::to_value(&spec).unwrap();
        assert_eq!(serde_json::from_value::<RunSpec>(stored.clone()).unwrap(), spec);
        assert_eq!(stored["modelSettings"]["reasoningEffort"], "xhigh");
        assert_eq!(stored["modelSettings"]["fallback"], "requireSelection");
        assert!(spec.validate().is_ok());
        spec.model_settings = Some(ObjectiveModelSettings {
            fallback: ModelFallback::RequireSelection,
            ..Default::default()
        });
        assert!(spec.validate().is_err());
    }

    #[test]
    fn account_execution_history_reads_active_runs_and_deduplicates_archives() {
        let root = std::env::temp_dir().join(format!("controller-history-{}", uuid::Uuid::new_v4()));
        let repo = root.join("Eggventure");
        fs::create_dir_all(&repo).unwrap();
        let store = RunStore::open(root.clone()).unwrap();
        let profile = uuid::Uuid::new_v4();
        let run_id = uuid::Uuid::new_v4().to_string();
        let thread_id = uuid::Uuid::new_v4().to_string();
        let run = RunRecord {
            archived: false,
            version: 1,
            id: run_id.clone(),
            workspace_id: "selected-workspace".into(),
            repo: repo.clone(),
            worktree: repo,
            base: String::new(),
            spec: RunSpec {
                objective: "Continue Eggventure".into(),
                criteria: "Finish the roadmap".into(),
                verification_command: vec!["check".into()],
                token_budget: 0,
                attachment_folder: None,
                model_settings: None,
                existing_thread_id: Some(thread_id.clone()),
            },
            intent: RunIntent::Running,
            phase: RunPhase::Running,
            generation: 1,
            thread_id: Some(thread_id.clone()),
            prior_threads: Vec::new(),
            turn_id: None,
            model: Some("gpt-6.3-astra".into()),
            reasoning_effort: None,
            rejected_models: Vec::new(),
            tokens_used: 1500,
            tokens_before_thread: 0,
            next_retry_at: None,
            retries: 0,
            repairs: 0,
            detail: "Running".into(),
            evidence: None,
            pending: None,
            owner: Some("approved-owner".into()),
            execution_owner: Some("active-owner".into()),
            execution_profile: Some(profile),
            usage_workspaces_checked: false,
            auth_profile: Some(profile),
            context_history: vec![RunContextUse {
                used_at: 1_800_000_000,
                account_id: "account-1".into(),
                email: Some("eggventure@example.invalid".into()),
                profile_id: Some(profile.to_string()),
                workspace_id: "business-workspace".into(),
                workspace_name: "Business".into(),
                project_name: "Eggventure".into(),
                run_id,
                thread_id: Some(thread_id.clone()),
                model: Some("gpt-6.3-astra".into()),
                switched: true,
            }],
            replaces_goal: None,
        };
        store.save(&run).unwrap();
        store.archive(&run).unwrap();
        drop(store);

        let history = read_account_execution_history(&root);
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].email.as_deref(), Some("eggventure@example.invalid"));
        assert_eq!(history[0].workspace_name.as_deref(), Some("Business"));
        assert_eq!(history[0].project_name, "Eggventure");
        assert_eq!(history[0].thread_id.as_deref(), Some(thread_id.as_str()));
        assert!(history[0].switched);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn lock_is_released_and_partial_data_is_never_loaded() {
        let root = std::env::temp_dir().join(format!("controller-test-{}", uuid::Uuid::new_v4()));
        let store = RunStore::open(root.clone()).unwrap();
        assert!(RunStore::open(root.clone()).is_err());
        assert!(store.load().unwrap().is_none());
        fs::write(root.join("partial.tmp"), b"{").unwrap();
        assert!(store.load().unwrap().is_none());
        fs::write(root.join("previous.json"), b"{}").unwrap();
        assert!(store.load().is_err());
        fs::write(root.join("active.json"), b"{").unwrap();
        assert!(store.load().is_err());
        drop(store);
        assert!(RunStore::open(root.clone()).is_ok());
        fs::remove_dir_all(root).unwrap();
    }
}
