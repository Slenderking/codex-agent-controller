use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{interval, timeout, MissedTickBehavior};

use crate::backend::app_server::{
    spawn_isolated_workspace_session, spawn_workspace_session, WorkspaceSession,
};
use crate::backend::events::{AppServerEvent, EventSink, TerminalExit, TerminalOutput};
use crate::codex::{args::parse_codex_args, home::resolve_default_codex_home};
use crate::types::{WorkspaceEntry, WorkspaceKind};

use super::controller_repo;
use super::controller_store::{CheckEvidence, RunIntent, RunPhase, RunRecord, RunSpec, RunStore};
use super::project_queue::{JobState, ProjectJob, ProjectQueue};
use super::recovery_codex::RecoveryPlan;
use super::{recovery_codex, recovery_history};

const RPC_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_RETRIES: u8 = 5;
const MAX_REPAIRS: u8 = 1;
const USAGE_WAIT_SECONDS: i64 = 120;
const RUN_LIFETIME_SECONDS: i64 = 24 * 60 * 60;

#[derive(Clone)]
pub(crate) struct Launch {
    pub bin: Option<String>,
    pub args: Option<String>,
    pub preferences: Option<PathBuf>,
    pub account_homes: Option<PathBuf>,
    pub auth_profile: Option<uuid::Uuid>,
}

impl Launch {
    async fn identity(
        &self,
        server: &WorkspaceSession,
        home: &Path,
    ) -> Result<WorkspaceIdentity, AttachError> {
        read_identity(
            server,
            home,
            self.args.as_deref(),
            self.auth_profile.is_some(),
        )
        .await
    }

    pub(crate) fn account_root(&self) -> Result<&Path, String> {
        self.account_homes
            .as_deref()
            .ok_or_else(|| "Private account storage is unavailable.".into())
    }

    pub(crate) fn home(&self) -> Result<PathBuf, String> {
        let Some(profile) = self.auth_profile else {
            return resolve_default_codex_home()
                .ok_or_else(|| "Cannot resolve the existing Codex home.".into());
        };
        if let Some(path) = self.preferences.as_deref() {
            if super::controller_store::read_account_page_preferences(path)?
                .archived_profiles
                .contains(&profile)
            {
                return Err("Restore this isolated Codex profile in Accounts & Workspaces before running its projects.".into());
            }
        }
        let root = self.account_root()?;
        let path = root.join(profile.to_string());
        let real_root = root
            .canonicalize()
            .map_err(|_| "Private account storage is unavailable.")?;
        if path.canonicalize().ok().as_ref() != Some(&real_root.join(profile.to_string()))
            || path.join("auth.json").exists()
        {
            return Err(
                "The isolated Codex profile is unavailable or contains a file-backed credential."
                    .into(),
            );
        }
        Ok(path)
    }

    pub(crate) async fn spawn<E: EventSink>(
        &self,
        entry: WorkspaceEntry,
        sink: E,
    ) -> Result<Arc<WorkspaceSession>, String> {
        let bin = self.bin.clone();
        let args = Some(scoped_arguments(self)?);
        let home = Some(self.home()?);
        let version = env!("CARGO_PKG_VERSION").into();
        if self.auth_profile.is_some() {
            spawn_isolated_workspace_session(entry, bin, args, home, version, sink).await
        } else {
            spawn_workspace_session(entry, bin, args, home, version, sink).await
        }
    }
}

pub(crate) enum RunCommand {
    Start(WorkspaceEntry, RunSpec, Launch),
    Pause,
    Stop,
    Resume(Launch),
    Enqueue(ProjectJob, Launch),
    ApproveQueue(Vec<String>, String, Arc<WorkspaceSession>, Launch, bool),
    RecordIndependentCheck(String, String),
    QueueEnabled(bool, Launch),
    CancelQueued(String),
    Quit,
}

#[derive(Clone)]
pub(crate) struct ControllerHandle {
    commands: mpsc::Sender<(RunCommand, oneshot::Sender<Result<(), String>>)>,
    view: watch::Receiver<Option<RunRecord>>,
    queue: watch::Receiver<ProjectQueue>,
    usage_session: watch::Receiver<Option<UsageSession>>,
}

#[derive(Clone)]
struct UsageSession {
    server: Arc<WorkspaceSession>,
    login: String,
    workspace: String,
}

impl ControllerHandle {
    pub(crate) fn spawn(root: PathBuf, launch: Launch) -> Result<Self, String> {
        let store = RunStore::open(root)?;
        let mut run = store.load()?;
        if let Some(record) = run.as_mut() {
            if record.usage_wait_since.is_none()
                && matches!(
                    record.phase,
                    RunPhase::WaitingForUsage | RunPhase::WaitingForAuthentication
                )
            {
                record.usage_wait_since = Some(
                    record
                        .next_retry_at
                        .map(|time| time.saturating_sub(USAGE_WAIT_SECONDS))
                        .unwrap_or_else(now),
                );
            }
        }
        let queue = store.load_queue()?;
        let (commands, inbox) = mpsc::channel(8);
        let (publish, view) = watch::channel(run.clone());
        let (publish_queue, queue_view) = watch::channel(queue.clone());
        let (events, notices) = mpsc::channel(128);
        let (publish_usage_session, usage_session) = watch::channel(None);
        let controller = Controller {
            run,
            queue,
            publish_queue,
            store,
            launch,
            publish,
            events,
            connection: 0,
            server: None,
            publish_usage_session,
            verification: None,
            recovery: None,
        };
        tauri::async_runtime::spawn(controller.serve(inbox, notices));
        Ok(Self {
            commands,
            view,
            queue: queue_view,
            usage_session,
        })
    }

    pub(crate) fn state(&self) -> Option<RunRecord> {
        self.view.borrow().clone()
    }

    pub(crate) async fn active_run_usage(&self) -> Option<Result<Value, String>> {
        if !self.view.borrow().as_ref().is_some_and(|run| {
            run.intent == RunIntent::Running && !run.terminal()
        }) {
            return None;
        }
        let session = self.usage_session.borrow().clone();
        let Some(session) = session else {
            return Some(Err("Waiting for the autonomous run's verified Codex session.".into()));
        };
        let result = super::codex_core::verified_rate_limits(
            &session.server,
            Some((&session.login, &session.workspace)),
        ).await;
        let same_server = self.usage_session.borrow().as_ref()
            .is_some_and(|current| Arc::ptr_eq(&current.server, &session.server));
        Some(if same_server {
            result
        } else {
            Err("The autonomous Codex session changed during usage refresh.".into())
        })
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<Option<RunRecord>> {
        self.view.clone()
    }

    pub(crate) fn queue(&self) -> ProjectQueue {
        self.queue.borrow().clone()
    }

    pub(crate) fn subscribe_queue(&self) -> watch::Receiver<ProjectQueue> {
        self.queue.clone()
    }

    pub(crate) fn owns_thread(&self, id: &str) -> bool {
        self.view
            .borrow()
            .as_ref()
            .is_some_and(|run| !run.terminal() && run.thread_id.as_deref() == Some(id))
    }

    pub(crate) async fn command(&self, command: RunCommand) -> Result<(), String> {
        let (reply, result) = oneshot::channel();
        self.commands
            .send((command, reply))
            .await
            .map_err(|_| "The controller stopped.")?;
        result.await.map_err(|_| "The controller stopped.")?
    }
}

#[derive(Clone)]
struct ControllerEvents(mpsc::Sender<(u64, Notice)>, u64);

enum Notice {
    TurnStarted {
        thread: String,
        id: String,
    },
    TurnEnded {
        thread: String,
        id: String,
        status: String,
        quota: bool,
        model_unavailable: bool,
    },
    Activity(&'static str),
    Interaction,
    AccountChanged,
    Verification(u64, Result<CheckEvidence, String>),
    Recovery {
        id: String,
        result: Result<RecoveryPlan, String>,
    },
}

impl EventSink for ControllerEvents {
    fn emit_app_server_event(&self, event: AppServerEvent) {
        let message = event.message;
        let method = message.get("method").and_then(Value::as_str);
        let turn = message.pointer("/params/turn");
        let turn_id = turn.and_then(|turn| turn.get("id")).and_then(Value::as_str);
        let thread_id = message.pointer("/params/threadId").and_then(Value::as_str);
        let notice = match method {
            Some(_) if message.get("id").is_some() => Notice::Interaction,
            Some("account/updated") => Notice::AccountChanged,
            Some("turn/started") => {
                let (Some(thread), Some(id)) = (thread_id, turn_id) else {
                    return;
                };
                Notice::TurnStarted {
                    thread: thread.to_owned(),
                    id: id.to_owned(),
                }
            }
            Some("turn/completed") => {
                let (Some(thread), Some(id)) = (thread_id, turn_id) else {
                    return;
                };
                let status = message
                    .pointer("/params/turn/status")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let error_info = message
                    .pointer("/params/turn/error/codexErrorInfo")
                    .and_then(Value::as_str);
                Notice::TurnEnded {
                    thread: thread.to_owned(),
                    id: id.to_owned(),
                    status: status.to_owned(),
                    quota: error_info == Some("usageLimitExceeded"),
                    model_unavailable: error_info == Some("modelNotFound"),
                }
            }
            Some("item/started") => {
                let text = match message.pointer("/params/item/type").and_then(Value::as_str) {
                    Some("commandExecution") => "Codex is running a command.",
                    Some("fileChange") => "Codex is editing the worktree.",
                    Some("mcpToolCall") => "Codex is waiting on a tool.",
                    _ => return,
                };
                Notice::Activity(text)
            }
            _ => return,
        };
        if matches!(notice, Notice::Activity(_)) {
            let _ = self.0.try_send((self.1, notice));
        } else if let Err(mpsc::error::TrySendError::Full(notice)) =
            self.0.try_send((self.1, notice))
        {
            let sender = self.0.clone();
            tokio::spawn(async move {
                let _ = sender.send(notice).await;
            });
        }
    }

    fn emit_terminal_output(&self, _: TerminalOutput) {}
    fn emit_terminal_exit(&self, _: TerminalExit) {}
}

struct Controller {
    run: Option<RunRecord>,
    queue: ProjectQueue,
    publish_queue: watch::Sender<ProjectQueue>,
    store: RunStore,
    launch: Launch,
    publish: watch::Sender<Option<RunRecord>>,
    events: mpsc::Sender<(u64, Notice)>,
    connection: u64,
    server: Option<Arc<WorkspaceSession>>,
    publish_usage_session: watch::Sender<Option<UsageSession>>,
    verification: Option<tokio::task::JoinHandle<()>>,
    recovery: Option<(String, Option<oneshot::Sender<()>>)>,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn check_queued_repository(job: &ProjectJob) -> Result<(PathBuf, String), String> {
    let (repo, base) = controller_repo::preflight(&job.repo)?;
    if !job.base.is_empty() && base != job.base {
        return Err(
            "The repository or its source revision changed. Review it before continuing.".into(),
        );
    }
    Ok((repo, base))
}

fn validate_job_checkpoint(job: &ProjectJob, run: &RunRecord) -> Result<(), String> {
    if job.id != run.id
        || (job.repo != run.repo && job.repo.canonicalize().ok().as_ref() != Some(&run.repo))
        || job.base != run.base
        || job.spec != run.spec
    {
        return Err("The saved checkpoint does not match the queued objective.".into());
    }
    Ok(())
}

fn check_resume(job: &ProjectJob, run: &RunRecord, owner: Option<&str>) -> Result<(), String> {
    validate_job_checkpoint(job, run)?;
    if run.phase == RunPhase::Completed {
        return Err("The saved project is already verified.".into());
    }
    if run
        .pending
        .as_deref()
        .is_some_and(|pending| pending != "createWorktree")
    {
        return Err(
            "Execution blocked by an unacknowledged operation. Review the saved run.".into(),
        );
    }
    if run.usage_wait_since.is_none() && now() >= run.deadline {
        return Err("The saved run reached its time limit. Its worktree is preserved.".into());
    }
    if run.owner.as_deref() != owner {
        if run.thread_id.is_some() || !run.prior_threads.is_empty() {
            return Err(
                "The saved Codex conversation needs its original authorized profile and workspace. The checkpoint is preserved."
                    .into(),
            );
        }
        if run.tokens_used >= u64::from(run.spec.token_budget) {
            return Err("The saved run has used its token budget.".into());
        }
    }
    if run.pending.as_deref() == Some("createWorktree") && !run.worktree.exists() {
        check_queued_repository(job).map(|_| ())
    } else {
        controller_repo::validate(run)
    }
}

fn resume_saved_run(run: &mut RunRecord, owner: Option<String>, at: i64) {
    if run.owner != owner {
        run.tokens_before_thread = run.tokens_used;
        run.model = None;
        run.rejected_models.clear();
        run.restore_usage_time(at);
        run.owner = owner;
    }
    run.turn_id = None;
    run.intent = RunIntent::Running;
    run.phase = RunPhase::Reconnecting;
    run.generation += 1;
    run.retries = 0;
    run.next_retry_at = None;
    run.detail = "Checking workspace, permissions and usage for the saved objective.".into();
}

fn complete_run(run: &mut RunRecord, evidence: CheckEvidence, detail: &str) {
    run.phase = RunPhase::Completed;
    run.intent = RunIntent::Stopped;
    run.evidence = Some(evidence);
    run.detail = detail.into();
}

impl Controller {
    async fn serve(
        mut self,
        mut commands: mpsc::Receiver<(RunCommand, oneshot::Sender<Result<(), String>>)>,
        mut notices: mpsc::Receiver<(u64, Notice)>,
    ) {
        let mut pulse = interval(Duration::from_secs(5));
        pulse.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                command = commands.recv() => {
                    let Some((command, reply)) = command else { break };
                    let quit = matches!(command, RunCommand::Quit);
                    let result = self.apply(command).await;
                    let _ = reply.send(result);
                    if quit { break; }
                }
                Some((connection, notice)) = notices.recv() => {
                    if connection != self.connection { continue; }
                    if let Err(error) = self.notice(notice).await { self.block(error).await; }
                }
                _ = pulse.tick() => self.tick().await,
            }
        }
        self.disconnect().await;
    }

    fn run(&self) -> Result<&RunRecord, String> {
        self.run
            .as_ref()
            .ok_or_else(|| "No controller run exists.".into())
    }

    fn save(&mut self, apply: impl FnOnce(&mut RunRecord)) -> Result<(), String> {
        let mut candidate = self.run()?.clone();
        apply(&mut candidate);
        self.store.save(&candidate)?;
        self.run = Some(candidate.clone());
        self.publish.send_replace(Some(candidate));
        Ok(())
    }

    fn save_queue(&mut self, update: impl FnOnce(&mut ProjectQueue)) -> Result<(), String> {
        let mut candidate = self.queue.clone();
        update(&mut candidate);
        self.store.write("queue.json", &candidate)?;
        self.queue = candidate.clone();
        self.publish_queue.send_replace(candidate);
        Ok(())
    }

    async fn apply(&mut self, command: RunCommand) -> Result<(), String> {
        match command {
            RunCommand::Start(entry, spec, launch) => {
                if self.recovery.is_some() || self.queue.queued().is_some() {
                    return Err(
                        "Pause the project queue before starting a separate objective.".into(),
                    );
                }
                self.reconcile_queue()?;
                self.start_run(
                    entry.id,
                    ProjectJob {
                        id: uuid::Uuid::new_v4().to_string(),
                        repo: PathBuf::from(entry.path),
                        base: String::new(),
                        spec,
                        source_revision: None,
                        recovery_key: None,
                        recovery: None,
                        recovery_plan: None,
                        retry_at: None,
                        recovery_attempts: 0,
                        context: None,
                        auth_profile: launch.auth_profile,
                        state: JobState::Running,
                        detail: String::new(),
                    },
                    launch,
                )
                .await
            }
            RunCommand::Enqueue(job, launch) => {
                job.spec.validate()?;
                if self.queue.items.len() >= 200 {
                    return Err("Remove finished entries before adding more projects.".into());
                }
                if self.queue.items.iter().any(|existing| {
                    existing.repo == job.repo
                        && matches!(
                            existing.state,
                            JobState::Pending | JobState::Analyzing | JobState::Running
                        )
                }) {
                    return Err("This repository already has a queued objective.".into());
                }
                if job.recovery_key.is_some()
                    && self.queue.items.iter().any(|existing| {
                        existing.context == job.context
                            && existing.recovery_key == job.recovery_key
                            && !matches!(
                                existing.state,
                                JobState::NeedsAttention | JobState::Cancelled
                            )
                    })
                {
                    return Err(
                        "This set of source revisions is already in the project queue.".into(),
                    );
                }
                self.save_queue(|queue| queue.items.push(job))?;
                if self.run.as_ref().is_none_or(RunRecord::terminal) {
                    self.launch = launch;
                }
                Ok(())
            }
            RunCommand::QueueEnabled(enabled, launch) => {
                self.save_queue(|queue| queue.enabled = enabled)?;
                if !enabled {
                    self.cancel_recovery();
                }
                if let Some(run) = self.run.as_ref().filter(|run| enabled && run.phase == RunPhase::Paused) {
                    if let Some(job) = self.queue.items.iter().find(|job| job.id == run.id) {
                        if job.state == JobState::NeedsAttention {
                            let detail = job.detail.clone();
                            self.save(|run| {
                                run.phase = RunPhase::Blocked;
                                run.detail = detail;
                            })?;
                        } else if (job.state == JobState::Running
                            || (job.state == JobState::Pending && job.retry_at.is_some()))
                            && job.context.is_some()
                            && job.context == run.owner
                            && job.auth_profile == run.auth_profile
                        {
                            let owner = run.owner.clone();
                            self.save(|run| resume_saved_run(run, owner, now()))?;
                        }
                    }
                }
                if self
                    .run
                    .as_ref()
                    .is_none_or(|run| run.terminal() || run.phase == RunPhase::Blocked)
                {
                    self.launch = launch;
                }
                Ok(())
            }
            RunCommand::ApproveQueue(ids, owner, server, launch, start) => {
                self.approve_queue(ids, owner, &server, launch, start).await
            }
            RunCommand::RecordIndependentCheck(id, review) => {
                self.record_independent_check(&id, review).await
            }
            RunCommand::CancelQueued(id) => {
                self.reconcile_queue()?;
                let active = self.run.as_ref().is_some_and(|run| {
                    run.id == id && !run.terminal() && run.phase != RunPhase::Blocked
                });
                self.save_queue(|queue| {
                    queue.items.retain(|job| {
                        job.id != id
                            || active
                            || matches!(job.state, JobState::Analyzing | JobState::Running)
                    });
                })
            }
            RunCommand::Quit if self.queue.enabled => {
                self.cancel_recovery();
                self.quiesce().await;
                Ok(())
            }
            RunCommand::Pause | RunCommand::Stop | RunCommand::Quit => {
                self.cancel_recovery();
                let queue_saved = if self.queue.enabled {
                    self.save_queue(|queue| queue.enabled = false)
                } else {
                    Ok(())
                };
                let stop = matches!(command, RunCommand::Stop);
                if self.run.as_ref().is_none_or(|run| {
                    run.terminal() || (matches!(command, RunCommand::Quit) && run.phase == RunPhase::Blocked)
                }) {
                    return queue_saved;
                }
                let saved = self.save(|run| {
                    run.intent = if stop {
                        RunIntent::Stopped
                    } else {
                        RunIntent::Paused
                    };
                    run.phase = if stop {
                        RunPhase::Stopped
                    } else {
                        RunPhase::Paused
                    };
                    run.generation += 1;
                    run.next_retry_at = None;
                    run.detail = if stop {
                        "Stopped. The worktree and thread were kept."
                    } else {
                        "Paused. The worktree and thread were kept."
                    }
                    .into();
                });
                self.quiesce().await;
                saved.and(queue_saved)
            }
            RunCommand::Resume(launch) => {
                if self.recovery.is_some() {
                    return Err("Pause the project queue before resuming another objective.".into());
                }
                let run = self.run()?;
                if run.terminal() || run.intent == RunIntent::Running {
                    return Err("This run cannot be resumed.".into());
                }
                if run
                    .pending
                    .as_deref()
                    .is_some_and(|pending| pending != "createWorktree")
                    || (run.usage_wait_since.is_none() && now() >= run.deadline)
                {
                    return Err("Review the interrupted operation or start a new run.".into());
                }
                self.launch = launch;
                self.save(|run| {
                    run.intent = RunIntent::Running;
                    run.phase = RunPhase::Reconnecting;
                    run.generation += 1;
                    run.retries = 0;
                    run.next_retry_at = None;
                    run.detail = "Checking workspace, permissions and usage.".into();
                })
            }
        }
    }

    fn saved_run(&self, id: &str) -> Result<Option<RunRecord>, String> {
        match self.run.as_ref().filter(|run| run.id == id) {
            Some(run) => Ok(Some(run.clone())),
            None => self.store.load_archived(id),
        }
    }

    fn reviewable_job(&self, id: &str) -> Result<&ProjectJob, String> {
        self.queue
            .items
            .iter()
            .find(|job| job.id == id)
            .filter(|job| {
                job.recovery.is_none()
                    && !job
                        .recovery_plan
                        .as_ref()
                        .is_some_and(|plan| plan.human_review)
            })
            .ok_or_else(|| "The project is missing or still requires a recovery review.".into())
    }

    async fn approve_queue(
        &mut self,
        ids: Vec<String>,
        owner: String,
        server: &WorkspaceSession,
        launch: Launch,
        start: bool,
    ) -> Result<(), String> {
        if ids.is_empty() || ids.len() > self.queue.items.len() {
            return Err("Select the saved projects to approve.".into());
        }
        if self.recovery.is_some()
            || self
                .run
                .as_ref()
                .is_some_and(|run| run.intent == RunIntent::Running && !run.terminal())
        {
            return Err(
                "Pause the active objective or let it finish before approving the queue.".into(),
            );
        }
        self.reconcile_queue()?;
        let scope = queue_identity(server, &launch).await?;
        if scope.owner != owner {
            return Err(
                "The authenticated account or workspace changed. Review it before approving."
                    .into(),
            );
        }
        let mut selected = std::collections::HashSet::new();
        let mut approved = Vec::new();
        let mut declined = Vec::new();
        for id in ids {
            if !selected.insert(id.clone()) {
                continue;
            }
            let result = async {
                let job = self.reviewable_job(&id)?;
                let repo = job.repo.canonicalize().map_err(|_| "The project repository is unavailable.")?;
                check_project_context(&launch, &scope, &repo).map_err(|error| match error {
                    AttachError::ContextDisabled(reason) => reason.to_owned(),
                    AttachError::Blocked(error) => error,
                    _ => "Cannot verify the project's execution permissions.".into(),
                })?;
                self.review_queue_approval(&id, &owner).await
            }.await;
            match result {
                Ok(()) => approved.push(id),
                Err(reason) => declined.push((id, reason)),
            }
        }
        if queue_owner(server, &launch).await? != owner {
            return Err(
                "The authenticated account or workspace changed. Review it before approving."
                    .into(),
            );
        }
        if approved.is_empty() {
            return Err(declined.into_iter().next().map_or_else(
                || "No selected project can resume.".into(),
                |(_, reason)| reason,
            ));
        }
        self.save_queue_approval(approved, declined, owner, launch.auth_profile, start)?;
        self.launch = launch;
        Ok(())
    }

    fn save_queue_approval(
        &mut self,
        approved: Vec<String>,
        declined: Vec<(String, String)>,
        owner: String,
        auth_profile: Option<uuid::Uuid>,
        start: bool,
    ) -> Result<(), String> {
        if self.run.as_ref().is_some_and(|run| {
            run.phase == RunPhase::Paused && self.queue.items.iter().any(|job| job.id == run.id)
        }) {
            self.save(|run| {
                run.phase = RunPhase::Blocked;
                run.detail =
                    "Execution paused. The checkpoint is available for queue approval.".into();
            })?;
            self.reconcile_queue()?;
        }
        self.save_queue(|queue| {
            queue.enabled = start;
            for (id, reason) in declined {
                if let Some(job) = queue
                    .items
                    .iter_mut()
                    .find(|job| job.id == id && job.state != JobState::Completed)
                {
                    if job.state == JobState::Pending {
                        job.state = JobState::NeedsAttention;
                    }
                    job.detail = reason;
                }
            }
            for job in &mut queue.items {
                if approved.contains(&job.id) {
                    job.context = Some(owner.clone());
                    job.auth_profile = auth_profile;
                    job.state = JobState::Pending;
                    job.detail = "Approved for the current workspace. Waiting to continue.".into();
                    job.retry_at = None;
                }
            }
        })
    }

    async fn review_queue_approval(&self, id: &str, owner: &str) -> Result<(), String> {
        let job = self.reviewable_job(id)?.clone();
        let run = self.saved_run(id)?;
        if !matches!(
            job.state,
            JobState::Pending | JobState::NeedsAttention | JobState::Cancelled
        ) && !(job.state == JobState::Running
            && run
                .as_ref()
                .is_some_and(|run| run.phase == RunPhase::Paused))
        {
            return Err("Only paused or unfinished queued objectives can be approved.".into());
        }
        let owner = owner.to_owned();
        tokio::task::spawn_blocking(move || {
            if let Some(run) = run {
                check_resume(&job, &run, Some(&owner))
            } else {
                check_queued_repository(&job).map(|_| ())
            }
        })
        .await
        .map_err(|_| "Repository check stopped.")?
    }

    async fn record_independent_check(&mut self, id: &str, review: String) -> Result<(), String> {
        let review = review.trim();
        if review.is_empty() || review.len() > 2000 {
            return Err("Summarize the verification results in 2,000 bytes or fewer.".into());
        }
        let job = self.reviewable_job(id)?;
        if !matches!(job.state, JobState::NeedsAttention | JobState::Cancelled) {
            return Err("Select a blocked or stopped objective with a saved worktree.".into());
        }
        let mut run = self
            .saved_run(id)?
            .ok_or("This project has no saved run to verify.")?;
        validate_job_checkpoint(job, &run)?;
        if run.phase == RunPhase::Completed {
            return self.save_queue(|queue| queue.set_state(id, JobState::Completed, run.detail));
        }
        if !matches!(run.phase, RunPhase::Blocked | RunPhase::Stopped) || run.pending.is_some() {
            return Err(
                "Resolve the interrupted operation before marking this run verified.".into(),
            );
        }
        let evidence = CheckEvidence {
            exit_code: 0,
            head: run.base.clone(),
            fingerprint: controller_repo::fingerprint(&run).await?,
            checked_at: now(),
            independent_review: Some(review.into()),
        };
        let detail = format!("Independent verification confirmed: {review}");
        complete_run(&mut run, evidence, &detail);
        if self.run.as_ref().is_some_and(|current| current.id == id) {
            self.save(|active| *active = run)?;
        } else {
            self.store.archive(&run)?;
        }
        self.save_queue(|queue| queue.set_state(id, JobState::Completed, detail))
    }

    async fn start_run(
        &mut self,
        workspace_id: String,
        job: ProjectJob,
        launch: Launch,
    ) -> Result<(), String> {
        if self
            .run
            .as_ref()
            .is_some_and(|run| {
                !run.terminal()
                    && run.phase != RunPhase::Blocked
                    && !(self.waiting_job().is_some()
                        && job.context.is_some()
                        && job.context != run.owner)
            })
        {
            return Err("Stop the existing run before starting a new objective.".into());
        }
        if let Some(previous) = &self.run {
            self.store.archive(previous)?;
        }
        if let Some(mut run) = self.saved_run(&job.id)? {
            check_resume(&job, &run, job.context.as_deref())?;
            resume_saved_run(&mut run, job.context, now());
            run.auth_profile = job.auth_profile;
            self.store.save(&run)?;
            self.run = Some(run.clone());
            self.publish.send_replace(Some(run));
            self.launch = launch;
            return Ok(());
        }
        job.spec.validate()?;
        let pending_job = job.clone();
        let (repo, base) =
            tokio::task::spawn_blocking(move || check_queued_repository(&pending_job))
                .await
                .map_err(|_| "Repository inspection stopped.")??;
        let worktree = controller_repo::worktree_path(&repo, &job.id)
            .ok_or("Select a repository with a parent directory for the isolated worktree.")?;
        let run = RunRecord {
            version: 1,
            worktree,
            id: job.id,
            workspace_id,
            repo,
            spec: job.spec,
            base,
            intent: RunIntent::Running,
            phase: RunPhase::Preparing,
            generation: 1,
            thread_id: None,
            prior_threads: Vec::new(),
            turn_id: None,
            model: None,
            rejected_models: Vec::new(),
            tokens_used: 0,
            tokens_before_thread: 0,
            next_retry_at: None,
            retries: 0,
            repairs: 0,
            deadline: now() + RUN_LIFETIME_SECONDS,
            usage_wait_since: None,
            detail: "Preparing an isolated worktree.".into(),
            evidence: None,
            pending: Some("createWorktree".into()),
            owner: job.context,
            auth_profile: job.auth_profile,
        };
        self.store.save(&run)?;
        self.run = Some(run.clone());
        self.publish.send_replace(Some(run));
        self.launch = launch;
        let record = self.run()?.clone();
        let result = tokio::task::spawn_blocking(move || controller_repo::create(&record))
            .await
            .map_err(|_| "Worktree creation stopped.")?;
        if let Err(error) = result {
            self.block(error.clone()).await;
            return Err(error);
        }
        self.save(|run| run.pending = None)
    }

    fn reconcile_queue(&mut self) -> Result<(), String> {
        if let Some(run) = &self.run {
            let state = match run.phase {
                RunPhase::Completed => JobState::Completed,
                RunPhase::Blocked => JobState::NeedsAttention,
                RunPhase::Stopped => JobState::Cancelled,
                _ => JobState::Running,
            };
            if self.queue.items.iter().any(|job| {
                job.id == run.id
                    && job.state != state
                    && !(job.state == JobState::Pending
                        && job.retry_at.is_some()
                        && self.waiting_job().is_some())
                    && (job.state == JobState::Running
                        || run.phase == RunPhase::Completed
                        || (job.state == JobState::Pending
                            && job.retry_at.is_some()
                            && run.owner == job.context)
                        || (run.intent == RunIntent::Running && run.owner == job.context))
            }) {
                let id = run.id.clone();
                let detail = run.detail.clone();
                self.save_queue(|queue| queue.set_state(&id, state, detail))?;
            }
        }
        Ok(())
    }

    fn waiting_job(&self) -> Option<&RunRecord> {
        self.run.as_ref().filter(|run| {
            run.intent == RunIntent::Running
                && matches!(
                    run.phase,
                    RunPhase::WaitingForUsage | RunPhase::WaitingForAuthentication
                )
                && run.next_retry_at.is_some()
                && run.pending.is_none()
                && self.server.is_none()
                && self.queue.items.iter().any(|job| {
                    job.id == run.id && job.context.is_some() && job.context == run.owner
                })
        })
    }

    async fn advance_queue(&mut self) -> Result<(), String> {
        self.reconcile_queue()?;
        if self.recovery.is_some() {
            return Ok(());
        }
        let at = now();
        let job = if let Some(waiting) = self.waiting_job() {
            if waiting.next_retry_at.is_some_and(|retry| retry <= at) {
                return Ok(());
            }
            let next = self
                .queue
                .ready_where(at, |job| job.context.is_some() && job.context != waiting.owner)
                .cloned();
            if next.is_some() {
                let id = waiting.id.clone();
                let detail = waiting.detail.clone();
                let retry_at = waiting.next_retry_at;
                self.save_queue(|queue| {
                    if let Some(job) = queue.items.iter_mut().find(|job| job.id == id) {
                        job.state = JobState::Pending;
                        job.detail = detail;
                        job.retry_at = retry_at;
                    }
                })?;
            }
            next
        } else if self
            .run
            .as_ref()
            .is_none_or(|run| run.terminal() || run.phase == RunPhase::Blocked)
        {
            self.queue.ready(at).cloned()
        } else {
            None
        };
        if let Some(job) = job {
            let id = job.id.clone();
            if job.context.is_none() {
                return self.save_queue(|queue| {
                    queue.set_state(
                        &id,
                        JobState::NeedsAttention,
                        "Workspace approval required for this project.".into(),
                    )
                });
            }
            if job.recovery.is_some() {
                return self.start_recovery(job);
            }
            if let Err(error) = self.start_run(id.clone(), job, self.launch.clone()).await {
                self.save_queue(|queue| queue.set_state(&id, JobState::NeedsAttention, error))?;
            }
            self.reconcile_queue()?;
        }
        Ok(())
    }

    fn start_recovery(&mut self, job: ProjectJob) -> Result<(), String> {
        let input = job.recovery.ok_or("Recovery inputs are missing.")?;
        let owner = job.context.ok_or("Recovery approval is missing.")?;
        let id = job.id;
        let approved: Vec<super::project_catalog::ProjectSource> =
            self.store.read("project-sources.json")?;
        if input.snapshot.repository != job.repo
            || input.snapshot.revision != job.base
            || input
                .group
                .histories
                .iter()
                .any(|history| !approved.contains(&history.source))
        {
            return self.save_queue(|queue| {
                queue.set_state(
                    &id,
                    JobState::NeedsAttention,
                    "Recovery permissions or the saved snapshot changed.".into(),
                )
            });
        }
        self.save_queue(|queue| {
            queue.set_state(
                &id,
                JobState::Analyzing,
                "Codex is reconstructing the objective from approved history.".into(),
            )
        })?;
        let (cancel, mut cancellation) = oneshot::channel();
        self.recovery = Some((id.clone(), Some(cancel)));
        let events = self.events.clone();
        let connection = self.connection;
        let mut launch = self.launch.clone();
        launch.auth_profile = job.auth_profile;
        tokio::spawn(async move {
            let result = async {
                let path = input.snapshot.repository.clone();
                let (_, baseline) =
                    tokio::task::spawn_blocking(move || controller_repo::preflight(&path))
                        .await
                        .map_err(|_| "Cannot inspect the recovered snapshot.")??;
                if baseline != input.snapshot.revision {
                    return Err(
                        "The recovered snapshot changed. Review it before continuing.".into(),
                    );
                }
                let history = tokio::select! {
                    _ = &mut cancellation => return Err("Recovery analysis was paused.".into()),
                    history = recovery_history::collect(&input.group) => history?,
                };
                recovery_codex::analyze(
                    &launch,
                    &owner,
                    &input.group.name,
                    &input.snapshot,
                    &history,
                    cancellation,
                )
                .await
            }
            .await;
            let _ = events
                .send((connection, Notice::Recovery { id, result }))
                .await;
        });
        Ok(())
    }

    fn cancel_recovery(&mut self) {
        if let Some((_, sender)) = self.recovery.as_mut() {
            if let Some(sender) = sender.take() {
                let _ = sender.send(());
            }
        }
    }

    fn finish_recovery(
        &mut self,
        id: &str,
        result: Result<RecoveryPlan, String>,
    ) -> Result<(), String> {
        if !self
            .recovery
            .as_ref()
            .is_some_and(|(active, _)| id == active)
        {
            return Ok(());
        }
        let cancelled = self
            .recovery
            .take()
            .is_some_and(|(_, sender)| sender.is_none());
        self.save_queue(|queue| {
            let Some(job) = queue.items.iter_mut().find(|job| job.id == id) else {
                return;
            };
            if cancelled {
                job.state = JobState::Pending;
                job.detail = "Recovery analysis paused.".into();
                return;
            }
            match result {
                Ok(plan) => {
                    let proposed = RunSpec {
                        objective: plan.objective.clone(),
                        criteria: plan.criteria.clone(),
                        ..job.spec.clone()
                    };
                    let needs_review = plan.human_review || proposed.validate().is_err();
                    if !needs_review {
                        job.spec = proposed;
                    }
                    job.recovery_plan = Some(plan);
                    job.recovery = None;
                    job.retry_at = None;
                    job.recovery_attempts = 0;
                    job.state = if needs_review {
                        JobState::NeedsAttention
                    } else {
                        JobState::Pending
                    };
                    job.detail = if needs_review {
                        "Review the reconstructed objective and criteria.".into()
                    } else {
                        "Codex reconstructed the approved project objective.".into()
                    };
                }
                Err(error)
                    if error == recovery_codex::USAGE_WAIT
                        || error == recovery_codex::IDENTITY_WAIT =>
                {
                    job.state = JobState::Pending;
                    job.retry_at = Some(now() + USAGE_WAIT_SECONDS);
                    job.detail = error;
                }
                Err(error) if error == recovery_codex::RETRY_ANALYSIS && job.recovery_attempts < MAX_RETRIES => {
                    job.recovery_attempts += 1;
                    job.retry_at = Some(now() + (10 << (job.recovery_attempts - 1)));
                    job.state = JobState::Pending;
                    job.detail = error;
                }
                Err(error) => {
                    job.state = JobState::NeedsAttention;
                    job.detail = if error == recovery_codex::RETRY_ANALYSIS {
                        "The Codex recovery connection repeatedly failed. Check connectivity before rerunning this project.".into()
                    } else { error };
                }
            }
        })
    }

    async fn tick(&mut self) {
        if let Err(error) = self.advance_queue().await {
            self.queue.enabled = false;
            self.publish_queue.send_replace(self.queue.clone());
            self.block(error).await;
            return;
        }
        if self.recovery.is_some() {
            return;
        }
        let Ok(run) = self.run() else { return };
        if run.intent != RunIntent::Running
            || run.terminal()
            || run.next_retry_at.is_some_and(|time| now() < time)
        {
            return;
        }
        if run.usage_wait_since.is_none() && now() >= run.deadline {
            self.block("The 24-hour run deadline expired.".into()).await;
            return;
        }
        if self.server.is_none() {
            match self.attach().await {
                Ok(()) => {}
                Err(AttachError::Blocked(error)) => self.block(error).await,
                Err(AttachError::Retry(error)) => self.retry(error).await,
                Err(AttachError::ScopeChanged) => {
                    self.wait_for_context("Waiting for the original authorized Codex profile and workspace.").await;
                }
                Err(AttachError::AuthenticationRequired) => {
                    self.wait_for_context("Waiting for the approved Codex profile to sign in again.").await;
                }
                Err(AttachError::ContextDisabled(reason)) => {
                    self.wait_for_context(reason).await;
                }
            }
            return;
        }
        if let Err(error) = self.observe().await {
            self.retry(error).await;
        }
    }

    async fn attach(&mut self) -> Result<(), AttachError> {
        let run = self.run().map_err(AttachError::Blocked)?.clone();
        if run.pending.as_deref() == Some("createWorktree") {
            let record = run.clone();
            tokio::task::spawn_blocking(move || controller_repo::create(&record))
                .await
                .map_err(|_| AttachError::Blocked("Worktree recovery stopped.".into()))?
                .map_err(AttachError::Blocked)?;
            self.save(|record| record.pending = None)
                .map_err(AttachError::Blocked)?;
        } else if run.pending.is_some() {
            return Err(AttachError::Blocked("The previous operation lacked an acknowledgement. Review the saved worktree before starting again.".into()));
        }
        controller_repo::validate(&run).map_err(AttachError::Blocked)?;
        let mut launch = self.launch.clone();
        launch.auth_profile = run.auth_profile;
        let home = launch.home().map_err(AttachError::Blocked)?;
        let entry = WorkspaceEntry {
            id: run.id.clone(),
            name: "Controller run".into(),
            path: crate::utils::normalize_windows_namespace_path(&run.worktree.to_string_lossy()),
            parent_id: None,
            kind: WorkspaceKind::Worktree,
            settings: Default::default(),
            worktree: None,
        };
        self.connection = self.connection.wrapping_add(1);
        let server = launch
            .spawn(
                entry,
                ControllerEvents(self.events.clone(), self.connection),
            )
            .await
            .map_err(AttachError::Retry)?;
        self.server = Some(server.clone());
        let scope = launch.identity(&server, &home).await?;
        let owner = scope.owner.clone();
        if run
            .owner
            .as_ref()
            .is_some_and(|previous| previous != &owner)
        {
            return Err(AttachError::ScopeChanged);
        }
        check_project_context(&self.launch, &scope, &run.repo)?;
        let preferred = preferred_model(&self.launch, &scope, run.owner.is_none())?;
        if run.owner.is_none() {
            self.save(|run| run.owner = Some(owner))
                .map_err(AttachError::Blocked)?;
        }
        let capacity = scoped_usage(&server, &scope)
            .await
            .map_err(|error| {
                if requires_sign_in(&error) {
                    AttachError::AuthenticationRequired
                } else {
                    AttachError::Retry(error)
                }
            })?
            .is_some_and(|usage| usage["ordinaryUsageAllowed"].as_bool() == Some(true));
        if !capacity {
            self.wait_for_usage().await.map_err(AttachError::Blocked)?;
            return Ok(());
        }
        if run.usage_wait_since.is_some() {
            self.save(|record| record.restore_usage_time(now()))
                .map_err(AttachError::Blocked)?;
        }
        let mut params = thread_params(&run);
        let config = rpc(
            &server,
            "config/read",
            json!({
                "cwd": params["cwd"], "includeLayers": false
            }),
        )
        .await
        .map_err(AttachError::Blocked)?;
        if config
            .pointer("/config/sandboxMode")
            .and_then(Value::as_str)
            == Some("read-only")
        {
            return Err(AttachError::Blocked(
                "The selected Codex profile is configured for read-only access.".into(),
            ));
        }
        let disabled_servers: serde_json::Map<String, Value> = config
            .pointer("/config/mcp_servers")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|servers| servers.keys())
            .map(|name| (name.clone(), json!({"enabled": false})))
            .collect();
        params["config"] = json!({"mcp_servers": disabled_servers});
        let current = launch.identity(&server, &home).await?;
        if current.owner != scope.owner {
            return Err(AttachError::ScopeChanged);
        }
        let model = apply_eligible_model(
            &server,
            &config,
            preferred.as_deref(),
            &run.rejected_models,
            &mut params,
        )
        .await?;
        let confirmed = launch.identity(&server, &home).await?;
        if self.run.as_ref().and_then(|run| run.owner.as_ref()) != Some(&confirmed.owner)
            || current.owner != confirmed.owner
        {
            return Err(AttachError::ScopeChanged);
        }
        self.publish_usage_session.send_replace(Some(UsageSession {
            server: server.clone(),
            login: confirmed.login,
            workspace: confirmed.workspace,
        }));
        self.save(|run| run.model = Some(model.clone()))
            .map_err(AttachError::Blocked)?;
        if let Some(thread) = run.thread_id.as_deref() {
            let previous = rpc(
                &server,
                "thread/read",
                json!({"threadId": thread, "includeTurns": false}),
            )
            .await
            .map_err(saved_thread_error)?;
            assert_cwd(&run.worktree, &previous["thread"]["cwd"]).map_err(AttachError::Blocked)?;
            let goal = rpc(&server, "thread/goal/get", json!({"threadId": thread}))
                .await
                .map_err(saved_thread_error)?;
            let status = goal.pointer("/goal/status").and_then(Value::as_str);
            match status {
                Some("active") => {
                    goal_status(&server, thread, "paused", "automatic")
                        .await
                        .map_err(AttachError::Retry)?;
                }
                Some("complete" | "usageLimited" | "paused") => {}
                _ => {
                    return Err(AttachError::Blocked(
                        "The saved goal is missing, blocked or out of budget.".into(),
                    ))
                }
            }
            params["threadId"] = json!(thread);
            let resumed = rpc(&server, "thread/resume", params)
                .await
                .map_err(saved_thread_error)?;
            assert_scope(&run.worktree, &resumed).map_err(AttachError::Blocked)?;
            confirm_model(&resumed, &model).map_err(AttachError::Blocked)?;
            confirm_mcp_scope(&server, thread)
                .await
                .map_err(AttachError::Blocked)?;
            if status != Some("complete") {
                goal_status(&server, thread, "active", "user")
                    .await
                    .map_err(AttachError::Retry)?;
            }
        } else {
            if !run.prior_threads.is_empty() {
                return Err(AttachError::Blocked(
                    "The checkpoint has prior Codex conversations but no active thread. Reopen the original conversation before continuing."
                        .into(),
                ));
            }
            let remaining = u64::from(run.spec.token_budget).saturating_sub(run.tokens_used);
            if remaining == 0 {
                return Err(AttachError::Blocked(
                    "The saved run has used its token budget.".into(),
                ));
            }
            self.save(|run| run.pending = Some("createThread".into()))
                .map_err(AttachError::Blocked)?;
            let result = rpc(&server, "thread/start", params)
                .await
                .map_err(AttachError::Blocked)?;
            assert_scope(&run.worktree, &result).map_err(AttachError::Blocked)?;
            confirm_model(&result, &model).map_err(AttachError::Blocked)?;
            let thread = result
                .pointer("/thread/id")
                .and_then(Value::as_str)
                .ok_or_else(|| AttachError::Blocked("Codex did not return a thread ID.".into()))?
                .to_owned();
            confirm_mcp_scope(&server, &thread)
                .await
                .map_err(AttachError::Blocked)?;
            self.save(|run| {
                run.thread_id = Some(thread.clone());
                run.pending = Some("createGoal".into());
            })
            .map_err(AttachError::Blocked)?;
            let objective = run.spec.goal();
            rpc(
                &server,
                "thread/goal/set",
                json!({
                    "threadId": thread, "origin": "user", "objective": objective,
                    "status": "paused", "tokenBudget": remaining,
                }),
            )
            .await
            .map_err(AttachError::Blocked)?;
            self.save(|run| run.pending = None)
                .map_err(AttachError::Blocked)?;
            goal_status(&server, &thread, "active", "user")
                .await
                .map_err(AttachError::Retry)?;
        }
        self.save(|run| {
            run.phase = RunPhase::Running;
            run.turn_id = None;
            run.next_retry_at = None;
            run.detail = "Codex is working toward the objective.".into();
        })
        .map_err(AttachError::Blocked)
    }

    async fn observe(&mut self) -> Result<(), String> {
        let run = self.run()?.clone();
        let Some(thread) = run.thread_id.as_deref() else {
            return Ok(());
        };
        let Some(server) = self.server.clone() else {
            return Ok(());
        };
        if !matches!(server.child.lock().await.try_wait(), Ok(None)) {
            return Err("The Codex child process exited.".into());
        }
        if self.verification.is_some() {
            return Ok(());
        }
        let result = rpc(&server, "thread/goal/get", json!({"threadId": thread})).await?;
        let goal = &result["goal"];
        let tokens = goal["tokensUsed"]
            .as_u64()
            .map_or(run.tokens_used, |tokens| {
                run.tokens_used
                    .max(run.tokens_before_thread.saturating_add(tokens))
            });
        if tokens != run.tokens_used {
            self.save(|run| run.tokens_used = tokens)?;
        }
        match goal["status"].as_str() {
            Some("active") => {}
            Some("complete") if run.turn_id.is_none() => {
                let info = rpc(
                    &server,
                    "thread/read",
                    json!({"threadId": thread, "includeTurns": true}),
                )
                .await?;
                if info.pointer("/thread/status/type").and_then(Value::as_str) == Some("active")
                    || info
                        .pointer("/thread/turns")
                        .and_then(Value::as_array)
                        .and_then(|turns| turns.last())
                        .and_then(|turn| turn["status"].as_str())
                        == Some("inProgress")
                {
                    return Ok(());
                }
                self.save(|run| {
                    run.phase = RunPhase::Verifying;
                    run.detail = "Running the verification command in the worktree sandbox.".into();
                })?;
                let events = self.events.clone();
                let connection = self.connection;
                self.verification = Some(tokio::spawn(async move {
                    let generation = run.generation;
                    let result = verify(&server, &run).await;
                    let _ = events
                        .send((connection, Notice::Verification(generation, result)))
                        .await;
                }));
            }
            Some("complete") => {}
            Some("usageLimited") => self.wait_for_usage().await?,
            Some("budgetLimited") => {
                self.block("The native goal reached this project's token budget.".into())
                    .await
            }
            _ => {
                self.block("The native goal paused, blocked or exhausted its run budget.".into())
                    .await
            }
        }
        Ok(())
    }

    async fn notice(&mut self, notice: Notice) -> Result<(), String> {
        let notice = match notice {
            Notice::Recovery { id, result } => return self.finish_recovery(&id, result),
            other => other,
        };
        let Ok(run) = self.run() else { return Ok(()) };
        if run.intent != RunIntent::Running || self.server.is_none() || run.terminal() {
            return Ok(());
        }
        match notice {
            Notice::TurnStarted { thread, id } if run.thread_id.as_deref() == Some(thread.as_str()) => self.save(|run| {
                run.turn_id = Some(id);
                run.detail = "Codex started a goal turn.".into();
            })?,
            Notice::TurnEnded { thread, id, status, quota, model_unavailable }
                if run.thread_id.as_deref() == Some(thread.as_str())
                    && run.turn_id.as_deref().is_none_or(|active| active == id) => {
                self.save(|run| run.turn_id = None)?;
                if quota {
                    self.wait_for_usage().await?;
                } else if model_unavailable {
                    if let Some(model) = self.run()?.model.clone() {
                        self.save(|run| run.rejected_models.push(model))?;
                        self.retry("The workspace rejected the selected model. Checking for an eligible alternative.".into()).await;
                    } else {
                        self.block("The workspace rejected the selected Codex model.".into()).await;
                    }
                } else if status == "failed" {
                    self.retry("The Codex turn failed.".into()).await;
                } else if status == "interrupted" {
                    self.block("The Codex turn was interrupted.".into()).await;
                }
            }
            Notice::Activity(detail) => {
                let mut status = run.clone();
                status.detail = detail.into();
                self.publish.send_replace(Some(status));
            }
            Notice::AccountChanged => {
                let owner = run.owner.clone();
                let mut launch = self.launch.clone();
                launch.auth_profile = run.auth_profile;
                let home = launch.home()?;
                let server = self.server.clone().ok_or("Codex session closed.")?;
                let result = async {
                    let scope = launch.identity(&server, &home).await?;
                    let capacity = scoped_usage(&server, &scope).await.map_err(AttachError::Retry)?
                        .is_some_and(|usage| usage["ordinaryUsageAllowed"].as_bool() == Some(true));
                    Ok::<_, AttachError>((scope.owner, capacity))
                }.await;
                match result {
                    Ok((current, true)) if owner.as_ref() == Some(&current) => {}
                    Ok((current, false)) if owner.as_ref() == Some(&current) => self.wait_for_usage().await?,
                    Err(AttachError::AuthenticationRequired) => self.wait_for_context("Waiting for the approved Codex profile to sign in again.").await,
                    Err(AttachError::Retry(error)) => {
                        self.disconnect().await;
                        self.retry(error).await;
                    }
                    _ => self.wait_for_context("Waiting for the original authorized Codex profile and workspace.").await,
                }
            }
            Notice::Interaction => self.block("Execution blocked. Codex requested an approval or input. Review the thread and worktree before continuing.".into()).await,
            Notice::Verification(generation, evidence) if run.generation == generation => {
                self.verification.take();
                match evidence {
                    Ok(evidence) => self.finish_check(evidence).await?,
                    Err(error) => self.block(format!("Verification could not finish. {error}")).await,
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn finish_check(&mut self, evidence: CheckEvidence) -> Result<(), String> {
        let run = self.run()?.clone();
        if evidence.exit_code == 0 {
            self.save(|run| {
                complete_run(
                    run,
                    evidence,
                    "The worktree passed the verification command.",
                )
            })?;
            self.disconnect().await;
            return Ok(());
        }
        let exit = evidence.exit_code;
        let budget = u64::from(run.spec.token_budget).saturating_sub(run.tokens_used);
        self.save(|run| run.evidence = Some(evidence))?;
        if run.repairs >= MAX_REPAIRS || budget < 1_000 {
            return Err(format!(
                "Verification failed with exit code {exit}. Review the preserved worktree."
            ));
        }
        let server = self
            .server
            .as_ref()
            .cloned()
            .ok_or("The Codex session closed during verification.")?;
        self.save(|run| {
            run.repairs += 1;
            run.pending = Some("repairGoal".into());
            run.phase = RunPhase::Running;
            run.detail =
                format!("Verification exited with code {exit}. Codex has one repair attempt.");
        })?;
        rpc(&server, "thread/goal/set", json!({
            "threadId": run.thread_id, "origin": "user", "status": "active",
            "objective": format!("{}\n\nIndependent verification exited with code {exit}. Reproduce the failure, correct it and recheck the same acceptance criteria.", run.spec.goal()),
        })).await?;
        self.save(|run| run.pending = None)
    }

    async fn retry(&mut self, detail: String) {
        self.quiesce().await;
        let Ok(run) = self.run() else { return };
        if run.pending.is_some() || run.retries >= MAX_RETRIES {
            self.block(detail).await;
            return;
        }
        let result = self.save(|run| {
            run.retries += 1;
            let jitter = i64::from(uuid::Uuid::new_v4().as_bytes()[0] % 5);
            run.next_retry_at = Some(now() + (10 << (run.retries - 1)) + jitter);
            run.phase = RunPhase::Reconnecting;
            run.detail = detail;
        });
        if let Err(error) = result {
            self.block(error).await;
        }
    }

    async fn wait_for_usage(&mut self) -> Result<(), String> {
        self.save(|run| {
            run.usage_wait_since.get_or_insert_with(now);
            run.phase = RunPhase::WaitingForUsage;
            run.next_retry_at = Some(now() + USAGE_WAIT_SECONDS);
            run.detail = "Waiting for confirmed usage capacity in the same Codex workspace.".into();
        })?;
        self.disconnect().await;
        Ok(())
    }

    async fn wait_for_context(&mut self, detail: &str) {
        // The app-server may already be using a different account.
        self.disconnect().await;
        if let Err(error) = self.save(|run| {
            run.usage_wait_since.get_or_insert_with(now);
            run.phase = RunPhase::WaitingForAuthentication;
            run.next_retry_at = Some(now() + USAGE_WAIT_SECONDS);
            run.detail = detail.into();
        }) {
            self.block(error).await;
        }
    }

    async fn block(&mut self, detail: String) {
        if self
            .save(|run| {
                run.intent = RunIntent::Paused;
                run.phase = RunPhase::Blocked;
                run.next_retry_at = None;
                run.detail = detail;
            })
            .is_err()
        {
            if let Some(run) = &mut self.run {
                run.intent = RunIntent::Paused;
                run.phase = RunPhase::Blocked;
                run.detail = "Checkpoint write failed. The run is detached.".into();
                self.publish.send_replace(Some(run.clone()));
            }
        }
        self.quiesce().await;
    }

    async fn quiesce(&mut self) {
        if let (Some(server), Ok(run)) = (&self.server, self.run()) {
            if let Some(thread) = run.thread_id.as_deref() {
                let _ = timeout(
                    Duration::from_secs(2),
                    goal_status(server, thread, "paused", "automatic"),
                )
                .await;
                if let Some(turn) = run.turn_id.as_deref() {
                    let _ = timeout(
                        Duration::from_secs(2),
                        rpc(
                            server,
                            "turn/interrupt",
                            json!({"threadId": thread, "turnId": turn}),
                        ),
                    )
                    .await;
                }
            }
        }
        self.disconnect().await;
    }

    async fn disconnect(&mut self) {
        self.publish_usage_session.send_replace(None);
        if let Some(verification) = self.verification.take() {
            verification.abort();
        }
        if let Some(server) = self.server.take() {
            server.close_owned().await;
        }
    }
}

pub(crate) enum AttachError {
    Blocked(String),
    Retry(String),
    ScopeChanged,
    AuthenticationRequired,
    ContextDisabled(&'static str),
}

fn saved_thread_error(error: String) -> AttachError {
    if error.contains("This thread was created with a different ChatGPT account or workspace.") {
        AttachError::Blocked(error)
    } else {
        AttachError::Retry(error)
    }
}

fn requires_sign_in(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    [
        "401 unauthorized",
        "not logged in",
        "please sign in",
        "please log out and sign in",
        "refresh token has expired",
        "refresh token was revoked",
    ]
    .iter()
    .any(|message| error.contains(message))
}

pub(crate) async fn rpc(
    server: &WorkspaceSession,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    timeout(RPC_TIMEOUT, server.request_result(method, params))
        .await
        .map_err(|_| format!("{method} did not respond."))?
}

pub(super) async fn apply_eligible_model(
    server: &WorkspaceSession,
    config: &Value,
    preferred: Option<&str>,
    rejected: &[String],
    params: &mut Value,
) -> Result<String, AttachError> {
    let catalog = model_catalog(server).await.map_err(AttachError::Retry)?;
    let model = eligible_model(&catalog, preferred, config.pointer("/config/model").and_then(Value::as_str), rejected)
        .ok_or_else(|| AttachError::Blocked("Codex did not list an eligible model for this workspace. Check the workspace and model configuration.".into()))?;
    let name = model["model"]
        .as_str()
        .expect("model selection requires a name");
    params["model"] = json!(name);
    if let Some(effort) = model["defaultReasoningEffort"].as_str() {
        let configured = config
            .pointer("/config/model_reasoning_effort")
            .and_then(Value::as_str);
        let supported = model["supportedReasoningEfforts"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|option| option["reasoningEffort"].as_str() == configured);
        params["config"]["model_reasoning_effort"] =
            json!(configured.filter(|_| supported).unwrap_or(effort));
    }
    Ok(name.to_owned())
}

fn eligible_model<'a>(
    catalog: &'a Value,
    preferred: Option<&str>,
    configured: Option<&str>,
    rejected: &[String],
) -> Option<&'a Value> {
    catalog["data"]
        .as_array()?
        .iter()
        .filter_map(|row| {
            let name = row["model"].as_str().filter(|name| !name.is_empty())?;
            if rejected.iter().any(|rejected| rejected == name)
                || row["hidden"].as_bool() == Some(true)
                || row["inputModalities"]
                    .as_array()
                    .is_some_and(|modes| !modes.iter().any(|mode| mode == "text"))
            {
                return None;
            }
            let priority = if Some(name) == preferred {
                0
            } else if Some(name) == configured {
                1
            } else if row["isDefault"].as_bool() == Some(true) {
                2
            } else {
                3
            };
            Some((priority, row))
        })
        .min_by_key(|(priority, _)| *priority)
        .map(|(_, model)| model)
}

pub(crate) async fn identity_and_capacity(
    server: &WorkspaceSession,
    home: &Path,
    profile: Option<&str>,
) -> Result<(String, bool), AttachError> {
    let identity = identity(server, home, profile).await?;
    let usage = rpc(server, "account/rateLimits/read", Value::Null)
        .await
        .map_err(|error| {
            if requires_sign_in(&error) {
                AttachError::AuthenticationRequired
            } else {
                AttachError::Retry(error)
            }
        })?;
    let capacity = usage["ordinaryUsageAllowed"].as_bool() == Some(true)
        && usage["accountId"].as_str() == Some(identity.workspace.as_str());
    Ok((identity.owner, capacity))
}

pub(crate) async fn queue_owner(
    server: &WorkspaceSession,
    launch: &Launch,
) -> Result<String, String> {
    queue_identity(server, launch)
        .await
        .map(|scope| scope.owner)
}

pub(crate) async fn queue_identity(
    server: &WorkspaceSession,
    launch: &Launch,
) -> Result<WorkspaceIdentity, String> {
    let home = launch.home()?;
    scoped_arguments(launch)?;
    launch
        .identity(server, &home)
        .await
        .map_err(|error| match error {
            AttachError::Blocked(s) | AttachError::Retry(s) => s,
            AttachError::ContextDisabled(reason) => reason.into(),
            AttachError::ScopeChanged => "The selected Codex authorization changed.".into(),
            AttachError::AuthenticationRequired => {
                "Sign in to this Codex profile with ChatGPT first.".into()
            }
        })
}

pub(crate) struct WorkspaceIdentity {
    pub owner: String,
    pub label: String,
    pub login: String,
    pub user: String,
    pub workspace: String,
}

pub(crate) async fn scoped_usage(server: &WorkspaceSession, scope: &WorkspaceIdentity) -> Result<Option<Value>, String> {
    let usage = rpc(server, "account/rateLimits/read", Value::Null).await?;
    Ok((usage["accountId"].as_str() == Some(&scope.workspace)).then_some(usage))
}

pub(crate) fn check_project_context(launch: &Launch, scope: &WorkspaceIdentity, repo: &Path) -> Result<(), AttachError> {
    if let Some(path) = launch.preferences.as_deref() {
        let preferences = super::controller_store::read_preferences(path).map_err(AttachError::Blocked)?;
        if let Some(reason) = preferences.disabled_context(&scope.user, &scope.workspace) {
            return Err(AttachError::ContextDisabled(reason));
        }
        preferences.check_access(&scope.user, &scope.workspace, repo).map_err(AttachError::Blocked)?;
    }
    Ok(())
}

pub(crate) async fn model_catalog(server: &WorkspaceSession) -> Result<Value, String> {
    rpc(
        server,
        "model/list",
        json!({"modelProvider":"openai", "includeHidden":false}),
    )
    .await
}

pub(super) fn confirm_model(response: &Value, expected: &str) -> Result<(), String> {
    if response["model"].as_str() == Some(expected) {
        Ok(())
    } else {
        Err("Codex did not confirm the selected model for the authorized workspace.".into())
    }
}

pub(super) fn preferred_model(
    launch: &Launch,
    identity: &WorkspaceIdentity,
    require_preferred_workspace: bool,
) -> Result<Option<String>, AttachError> {
    let Some(path) = launch.preferences.as_deref() else {
        return Ok(None);
    };
    let preferences =
        super::controller_store::read_preferences(path).map_err(AttachError::Blocked)?;
    let Some(account) = preferences.accounts.get(&identity.user) else {
        return Ok(None);
    };
    if require_preferred_workspace && account
        .preferred_workspace
        .as_ref()
        .is_some_and(|id| id != &identity.workspace)
    {
        return Err(AttachError::Blocked("Select your preferred ChatGPT workspace in Accounts & Workspaces before running this objective.".into()));
    }
    Ok(account.models.get(&identity.workspace).cloned())
}

pub(super) async fn identity(
    server: &WorkspaceSession,
    home: &Path,
    profile: Option<&str>,
) -> Result<WorkspaceIdentity, AttachError> {
    read_identity(server, home, profile, false).await
}

async fn read_identity(
    server: &WorkspaceSession,
    home: &Path,
    profile: Option<&str>,
    isolated: bool,
) -> Result<WorkspaceIdentity, AttachError> {
    let account = rpc(server, "account/read", json!({"refreshToken": false}))
        .await
        .map_err(|error| {
            if requires_sign_in(&error) {
                AttachError::AuthenticationRequired
            } else {
                AttachError::Retry(error)
            }
        })?;
    if account.pointer("/account/type").and_then(Value::as_str) != Some("chatgpt") {
        return Err(AttachError::AuthenticationRequired);
    }
    let sessions = rpc(server, "accountSession/list", json!({}))
        .await
        .map_err(AttachError::Blocked)?;
    let active = sessions["activeSessionId"].as_str()
        .ok_or_else(|| AttachError::Blocked("Cannot verify the active Codex login.".into()))?;
    let session = sessions["sessions"]
        .as_array()
        .and_then(|sessions| {
            sessions.iter().find(|session| {
                session["sessionId"]
                    .as_str()
                    .is_some_and(|id| id == active)
            })
        })
        .ok_or_else(|| AttachError::Blocked("Cannot verify the active Codex login.".into()))?;
    let workspace = session["selectedWorkspaceAccountId"]
        .as_str()
        .ok_or_else(|| {
            AttachError::Blocked("Cannot verify the selected ChatGPT workspace.".into())
        })?;
    let user = session["userId"].as_str().filter(|id| !id.is_empty());
    // Managed OAuth can replace the login session ID. An isolated profile can
    // resume only for the same verified user, workspace and Codex home.
    let owner_login = if isolated {
        user.ok_or_else(|| {
            AttachError::Blocked("Codex did not verify the isolated profile's user.".into())
        })?
    } else {
        active
    };
    let owner = format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(&json!([
                owner_login,
                session["userId"],
                workspace,
                home,
                profile,
                "openai"
            ]))
            .map_err(|error| AttachError::Blocked(error.to_string()))?
        )
    );
    let user = user.unwrap_or(active);
    let workspace_name = session["workspaces"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|row| row["accountId"].as_str() == Some(workspace))
        .and_then(|row| row["name"].as_str())
        .unwrap_or(workspace);
    let email = session["email"]
        .as_str()
        .or_else(|| account.pointer("/account/email").and_then(Value::as_str));
    let label = email.map_or_else(
        || workspace_name.into(),
        |email| format!("{workspace_name} · {email}"),
    );
    Ok(WorkspaceIdentity {
        owner,
        label,
        login: active.into(),
        user: user.into(),
        workspace: workspace.into(),
    })
}

pub(crate) fn scoped_arguments(launch: &Launch) -> Result<String, String> {
    let mut args = parse_codex_args(launch.args.as_deref())?;
    let standalone = crate::backend::app_server::standalone_app_server(launch.bin.as_deref());
    let safe_profile = |value: &str| {
        !value.is_empty()
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    };
    match args.as_slice() {
        [] => {}
        [flag, _] if standalone && (flag == "-p" || flag == "--profile") => {
            return Err("Configure the standalone Codex app-server through its Codex home.".into())
        }
        [flag, name] if (flag == "-p" || flag == "--profile") && safe_profile(name) => {}
        _ => return Err("Autonomous runs accept only a named profile in Codex arguments.".into()),
    }
    for feature in ["apps", "plugins", "hooks"] {
        if standalone {
            args.extend(["-c".into(), format!("features.{feature}=false")]);
        } else {
            args.extend(["--disable".into(), feature.into()]);
        }
    }
    args.extend(
        [
            "-c",
            "web_search=\"disabled\"",
            "-c",
            "sandbox_workspace_write.network_access=false",
            "-c",
            "sandbox_workspace_write.writable_roots=[]",
            "-c",
            "sandbox_workspace_write.exclude_tmpdir_env_var=true",
            "-c",
            "sandbox_workspace_write.exclude_slash_tmp=true",
        ]
        .into_iter()
        .map(str::to_owned),
    );
    if launch.auth_profile.is_some() {
        args.extend(["-c".into(), "cli_auth_credentials_store=\"keyring\"".into()]);
    }
    Ok(shell_words::join(args))
}

fn thread_params(run: &RunRecord) -> Value {
    let cwd = crate::utils::normalize_windows_namespace_path(&run.worktree.to_string_lossy());
    json!({
        "cwd": cwd,
        "runtimeWorkspaceRoots": [cwd],
        "modelProvider": "openai",
        "sandbox": "workspace-write",
        "approvalPolicy": "on-request",
        "approvalsReviewer": "user",
    })
}

fn assert_cwd(expected: &Path, value: &Value) -> Result<(), String> {
    let cwd = value
        .as_str()
        .and_then(|value| Path::new(value).canonicalize().ok());
    if cwd.is_none() || cwd != expected.canonicalize().ok() {
        return Err("Codex resolved a different worktree.".into());
    }
    Ok(())
}

fn assert_scope(cwd: &Path, result: &Value) -> Result<(), String> {
    assert_cwd(cwd, &result["cwd"])?;
    let sandbox = &result["sandbox"];
    if result["modelProvider"] != "openai"
        || result["approvalPolicy"] != "on-request"
        || sandbox["type"] != "workspaceWrite"
        || sandbox["networkAccess"].as_bool() != Some(false)
        || sandbox["excludeTmpdirEnvVar"].as_bool() != Some(true)
        || sandbox["excludeSlashTmp"].as_bool() != Some(true)
        || result["approvalsReviewer"] != "user"
        || !sandbox["writableRoots"]
            .as_array()
            .is_some_and(|roots| roots.iter().all(|root| assert_cwd(cwd, root).is_ok()))
    {
        return Err(
            "Codex did not apply the requested repository-only approval and sandbox policy.".into(),
        );
    }
    Ok(())
}

pub(super) async fn confirm_mcp_scope(
    server: &WorkspaceSession,
    thread: &str,
) -> Result<(), String> {
    let inventory = rpc(
        server,
        "mcpServerStatus/list",
        json!({
            "threadId": thread, "detail": "toolsAndAuthOnly", "limit": 100
        }),
    )
    .await?;
    if inventory["nextCursor"].is_null()
        && inventory["data"].as_array().is_some_and(|servers| {
            servers.iter().all(|server| {
                server["runtimeStatus"] == "disabled"
                    && server["tools"]
                        .as_object()
                        .is_some_and(serde_json::Map::is_empty)
            })
        })
    {
        Ok(())
    } else {
        Err("Codex did not disable external MCP tools for the repository-only run.".into())
    }
}

async fn goal_status(
    server: &WorkspaceSession,
    thread: &str,
    status: &str,
    origin: &str,
) -> Result<(), String> {
    let result = rpc(
        server,
        "thread/goal/set",
        json!({"threadId": thread, "status": status, "origin": origin}),
    )
    .await?;
    if result.pointer("/goal/status").and_then(Value::as_str) != Some(status) {
        return Err("Codex did not acknowledge the requested goal state.".into());
    }
    Ok(())
}

async fn verify(server: &WorkspaceSession, run: &RunRecord) -> Result<CheckEvidence, String> {
    let before = controller_repo::fingerprint(run).await?;
    let result = timeout(Duration::from_secs(185), server.request_result("command/exec", json!({
        "command": run.spec.verification_command,
        "cwd": crate::utils::normalize_windows_namespace_path(&run.worktree.to_string_lossy()),
        "processId": format!("verify-{}-{}", run.id, run.generation),
        "timeoutMs": 180_000,
        "sandboxPolicy": {
            "type": "workspaceWrite", "writableRoots": [],
            "networkAccess": false, "excludeTmpdirEnvVar": true, "excludeSlashTmp": true
        },
    }))).await.map_err(|_| "The verification command did not finish in time.")??;
    let after = controller_repo::fingerprint(run).await?;
    if before != after {
        return Err(
            "The verification command changed the source tree. No result was accepted.".into(),
        );
    }
    let exit_code = result["exitCode"]
        .as_i64()
        .ok_or("Codex did not report a verification exit code.")?;
    Ok(CheckEvidence {
        exit_code,
        head: run.base.clone(),
        fingerprint: after,
        checked_at: now(),
        independent_review: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::git_core::run_git_command;

    #[test]
    fn creator_scope_denial_blocks_a_saved_thread_without_retrying() {
        let denied = "This thread was created with a different ChatGPT account or workspace. Sign in with the original account to resume it.";
        assert!(
            matches!(saved_thread_error(denied.into()), AttachError::Blocked(error) if error == denied)
        );
        assert!(matches!(
            saved_thread_error("thread/resume did not respond.".into()),
            AttachError::Retry(_)
        ));
    }

    fn fixture_controller(root: PathBuf) -> (Controller, mpsc::Receiver<(u64, Notice)>) {
        let store = RunStore::open(root).unwrap();
        let run = store.load().unwrap();
        let queue = store.load_queue().unwrap();
        let (publish, _) = watch::channel(run.clone());
        let (publish_queue, _) = watch::channel(queue.clone());
        let (events, rx) = mpsc::channel(16);
        (
            Controller {
                run,
                queue,
                publish_queue,
                store,
                launch: Launch {
                    bin: None,
                    args: None,
                    preferences: None,
                    account_homes: None,
                    auth_profile: None,
                },
                publish,
                events,
                connection: 1,
                server: None,
                publish_usage_session: watch::channel(None).0,
                verification: None,
                recovery: None,
            },
            rx,
        )
    }

    #[tokio::test]
    async fn queue_waits_for_usage_across_restart_and_advances_past_blocked_and_verified_runs() {
        let root = std::env::temp_dir().join(format!("controller-queue-{}", uuid::Uuid::new_v4()));
        let private = root.join("private");
        let (mut original, _) = fixture_controller(private.clone());
        let launch = original.launch.clone();
        let mut ids = Vec::new();
        for index in 0..3 {
            let repo = root.join(format!("project-{index}"));
            std::fs::create_dir(&repo).unwrap();
            let git = git2::Repository::init(&repo).unwrap();
            let mut index_entries = git.index().unwrap();
            std::fs::write(repo.join(".gitignore"), b"/.pio/\n").unwrap();
            index_entries.add_path(Path::new(".gitignore")).unwrap();
            index_entries.write().unwrap();
            let tree = git.find_tree(index_entries.write_tree().unwrap()).unwrap();
            let user = git2::Signature::now("Fixture", "test@example.invalid").unwrap();
            let base = git
                .commit(Some("HEAD"), &user, &user, "Initialize fixture", &tree, &[])
                .unwrap();
            if index == 0 {
                std::fs::create_dir(repo.join(".pio")).unwrap();
                std::fs::write(repo.join(".pio/firmware.bin"), b"ignored build output").unwrap();
                assert!(controller_repo::preflight(&repo).is_ok());
                let source = repo.join("untracked-source.txt");
                std::fs::write(&source, b"unfinished user work").unwrap();
                assert!(controller_repo::preflight(&repo).is_err());
                std::fs::remove_file(source).unwrap();
            }
            let id = uuid::Uuid::new_v4().to_string();
            ids.push(id.clone());
            original
                .apply(RunCommand::Enqueue(
                    ProjectJob {
                        id,
                        repo,
                        base: base.to_string(),
                        spec: RunSpec {
                            objective: "Finish the fixture".into(),
                            criteria: "The fixture check succeeds".into(),
                            verification_command: vec!["check-fixture".into()],
                            token_budget: 5000,
                        },
                        source_revision: None,
                        recovery_key: None,
                        recovery: None,
                        recovery_plan: None,
                        retry_at: None,
                        recovery_attempts: 0,
                        context: Some("original owner".into()),
                        auth_profile: None,
                        state: JobState::Pending,
                        detail: String::new(),
                    },
                    launch.clone(),
                ))
                .await
                .unwrap();
        }
        original.advance_queue().await.unwrap();
        assert!(original.run.is_none());
        original
            .apply(RunCommand::QueueEnabled(true, launch))
            .await
            .unwrap();
        original.advance_queue().await.unwrap();
        assert_eq!(original.run().unwrap().id, ids[0]);
        let run = original.run().unwrap().clone();
        controller_repo::create(&run).unwrap();
        std::fs::write(run.worktree.join("interrupted-edit.txt"), b"keep this edit").unwrap();
        assert!(controller_repo::create(&run).is_err());
        assert_eq!(
            std::fs::read(run.worktree.join("interrupted-edit.txt")).unwrap(),
            b"keep this edit"
        );
        original.wait_for_usage().await.unwrap();
        let usage_started = now() - 3 * RUN_LIFETIME_SECONDS;
        original
            .save(|run| {
                run.usage_wait_since = Some(usage_started);
                run.deadline = usage_started + RUN_LIFETIME_SECONDS;
            })
            .unwrap();
        drop(original);
        let (mut resumed, _) = fixture_controller(private);
        resumed.advance_queue().await.unwrap();
        assert_eq!(resumed.run().unwrap().id, ids[0]);
        assert_eq!(resumed.run().unwrap().phase, RunPhase::WaitingForUsage);
        assert_eq!(resumed.run().unwrap().usage_wait_since, Some(usage_started));
        let capacity_restored = usage_started + 3 * RUN_LIFETIME_SECONDS;
        let mut checkpoint = resumed.run().unwrap().clone();
        checkpoint.restore_usage_time(capacity_restored);
        assert_eq!(
            checkpoint.deadline,
            capacity_restored + RUN_LIFETIME_SECONDS
        );
        resumed.save(|run| {
            run.thread_id = Some("waiting-thread".into());
            run.tokens_used = 1375;
        }).unwrap();
        let isolated = uuid::Uuid::new_v4();
        resumed.save_queue(|queue| {
            queue.items[1].context = Some("another owner".into());
            queue.items[1].auth_profile = Some(isolated);
        }).unwrap();
        resumed.advance_queue().await.unwrap();
        assert_eq!(resumed.queue.items[0].state, JobState::Pending);
        assert!(resumed.queue.items[0].retry_at.is_some());
        assert_eq!(resumed.run().unwrap().id, ids[1]);
        assert_eq!(resumed.run().unwrap().auth_profile, Some(isolated));
        resumed.apply(RunCommand::Quit).await.unwrap();
        let private = root.join("private");
        drop(resumed);
        let (mut resumed, _) = fixture_controller(private);
        assert!(resumed.queue.enabled);
        assert_eq!(resumed.run().unwrap().id, ids[1]);
        resumed.save(|run| run.phase = RunPhase::Completed).unwrap();
        resumed.save_queue(|queue| queue.items[0].retry_at = Some(now() - 1)).unwrap();
        resumed.advance_queue().await.unwrap();
        assert_eq!(resumed.queue.items[1].state, JobState::Completed);
        assert_eq!(resumed.run().unwrap().id, ids[0]);
        assert_eq!(resumed.run().unwrap().thread_id.as_deref(), Some("waiting-thread"));
        assert_eq!(resumed.run().unwrap().tokens_used, 1375);
        assert_eq!(resumed.run().unwrap().usage_wait_since, Some(usage_started));
        assert_eq!(resumed.run().unwrap().owner.as_deref(), Some("original owner"));
        assert!(run.worktree.join("interrupted-edit.txt").exists());
        resumed.block("Permission required.".into()).await;
        resumed.advance_queue().await.unwrap();
        assert_eq!(resumed.queue.items[0].state, JobState::NeedsAttention);
        assert_eq!(resumed.run().unwrap().id, ids[2]);
        let blocked = resumed.saved_run(&ids[0]).unwrap().unwrap();
        assert!(blocked.evidence.is_none());
        resumed
            .record_independent_check(&ids[0], "Saved checks passed.".into())
            .await
            .unwrap();
        assert_eq!(resumed.queue.items[0].state, JobState::Completed);
        let checked = resumed.saved_run(&ids[0]).unwrap().unwrap();
        assert_eq!(
            checked.evidence.unwrap().independent_review.as_deref(),
            Some("Saved checks passed.")
        );
        assert_eq!(resumed.run().unwrap().id, ids[2]);
        resumed.apply(RunCommand::Pause).await.unwrap();
        assert!(!resumed.queue.enabled);
        assert_eq!(resumed.run().unwrap().phase, RunPhase::Paused);
        resumed
            .save(|run| {
                run.thread_id = Some("old-thread".into());
                run.tokens_used = 1375;
                run.repairs = 1;
                run.evidence = Some(CheckEvidence {
                    exit_code: 1,
                    head: run.base.clone(),
                    fingerprint: "failed-check-tree".into(),
                    checked_at: now(),
                    independent_review: None,
                });
            })
            .unwrap();
        let original = resumed.run().unwrap().clone();
        let edit = original.worktree.join("interrupted-edit.txt");
        std::fs::write(&edit, b"preserve unfinished work").unwrap();
        assert!(resumed
            .review_queue_approval(&ids[0], "new owner")
            .await
            .is_err());
        resumed
            .apply(RunCommand::QueueEnabled(true, resumed.launch.clone()))
            .await
            .unwrap();
        resumed.advance_queue().await.unwrap();
        assert_eq!(
            resumed.run().unwrap().thread_id.as_deref(),
            Some("old-thread")
        );
        resumed.apply(RunCommand::Pause).await.unwrap();
        let error = resumed
            .review_queue_approval(&ids[2], "new owner")
            .await
            .unwrap_err();
        assert!(error.contains("original authorized profile and workspace"));
        resumed
            .save_queue_approval(
                vec![ids[2].clone()],
                Vec::new(),
                "original owner".into(),
                None,
                false,
            )
            .unwrap();
        drop(resumed);
        let (mut resumed, _) = fixture_controller(root.join("private"));
        assert!(!resumed.queue.enabled);
        assert_eq!(resumed.queue.items[2].auth_profile, original.auth_profile);
        resumed
            .apply(RunCommand::QueueEnabled(true, resumed.launch.clone()))
            .await
            .unwrap();
        resumed.advance_queue().await.unwrap();
        let continued = resumed.run().unwrap();
        assert_eq!(continued.auth_profile, original.auth_profile);
        assert_eq!(continued.id, original.id);
        assert_eq!(continued.worktree, original.worktree);
        assert_eq!(continued.spec, original.spec);
        assert_eq!(continued.deadline, original.deadline);
        assert_eq!(continued.tokens_used, 1375);
        assert_eq!(continued.tokens_before_thread, original.tokens_before_thread);
        assert_eq!(continued.repairs, 1);
        assert_eq!(continued.evidence.as_ref().unwrap().exit_code, 1);
        assert_eq!(continued.owner, original.owner);
        assert_eq!(continued.thread_id.as_deref(), Some("old-thread"));
        assert_eq!(continued.prior_threads, original.prior_threads);
        assert_eq!(std::fs::read(edit).unwrap(), b"preserve unfinished work");
        assert_eq!(resumed.queue.items.len(), 3);
        drop(resumed);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn worktree_checkpoint_repair_and_verification_across_restart() {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let root =
                std::env::temp_dir().join(format!("controller-objective-{}", uuid::Uuid::new_v4()));
            let repo = root.join("numeric project ü");
            let private = root.join("local data");
            std::fs::create_dir_all(&repo).unwrap();
            run_git_command(&repo, &["init"]).await.unwrap();
            std::fs::write(repo.join("value.txt"), "starting value\n").unwrap();
            run_git_command(&repo, &["add", "value.txt"]).await.unwrap();
            run_git_command(
                &repo,
                &[
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-m",
                    "Fixture base",
                ],
            )
            .await
            .unwrap();
            let mut entry = WorkspaceEntry {
                id: "fixture".into(),
                name: "Fixture".into(),
                path: repo.to_string_lossy().into_owned(),
                kind: WorkspaceKind::Main,
                parent_id: None,
                settings: Default::default(),
                worktree: None,
            };
            let (mut original, _) = fixture_controller(private.clone());
            let launch = original.launch.clone();
            original
                .apply(RunCommand::Start(
                    entry.clone(),
                    RunSpec {
                        objective: "Finish the fixture".into(),
                        criteria: "The fixture check succeeds".into(),
                        verification_command: vec!["check-fixture".into()],
                        token_budget: 5000,
                    },
                    launch,
                ))
                .await
                .unwrap();
            original
                .save(|run| run.thread_id = Some("fixture-thread".into()))
                .unwrap();
            original.wait_for_usage().await.unwrap();
            assert!(original.run().unwrap().next_retry_at.unwrap() > now());
            drop(original);

            let (mut restarted, mut notices) = fixture_controller(private);
            assert_eq!(restarted.run().unwrap().phase, RunPhase::WaitingForUsage);
            assert_eq!(
                restarted.run().unwrap().thread_id.as_deref(),
                Some("fixture-thread")
            );
            let worktree = restarted.run().unwrap().worktree.clone();
            entry.path = worktree.to_string_lossy().into_owned();
            let script = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../scripts/fixtures/controller-app-server.mjs");
            let args = shell_words::join([script.to_string_lossy().into_owned()]);
            restarted.server = Some(
                spawn_workspace_session(
                    entry,
                    Some("node".into()),
                    Some(args),
                    None,
                    "fixture".into(),
                    ControllerEvents(restarted.events.clone(), 1),
                )
                .await
                .unwrap(),
            );
            restarted
                .save(|run| {
                    run.phase = RunPhase::Running;
                    run.next_retry_at = None;
                })
                .unwrap();
            for attempt in 0..2 {
                restarted.observe().await.unwrap();
                assert_eq!(restarted.run().unwrap().phase, RunPhase::Verifying);
                let (connection, notice) = timeout(Duration::from_secs(8), notices.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(connection, 1);
                restarted.notice(notice).await.unwrap();
                if attempt == 0 {
                    assert_eq!(restarted.run().unwrap().repairs, 1);
                    assert_eq!(
                        restarted
                            .run()
                            .unwrap()
                            .evidence
                            .as_ref()
                            .unwrap()
                            .exit_code,
                        1
                    );
                }
            }
            assert_eq!(restarted.run().unwrap().phase, RunPhase::Completed);
            assert_eq!(
                restarted
                    .run()
                    .unwrap()
                    .evidence
                    .as_ref()
                    .unwrap()
                    .exit_code,
                0
            );
            assert_eq!(
                std::fs::read_to_string(repo.join("value.txt")).unwrap(),
                "starting value\n"
            );
            assert!(worktree.join("value.txt").is_file());
            drop(restarted);
            std::fs::remove_dir_all(root).unwrap();
        });
    }

    #[test]
    fn turn_end_distinguishes_quota_failure_from_success() {
        let (tx, mut rx) = mpsc::channel(4);
        ControllerEvents(tx, 7).emit_app_server_event(AppServerEvent {
            workspace_id: "fixture".into(),
            message: json!({"method": "turn/completed", "params": {
                "threadId": "thread", "turn": {"id": "turn", "status": "failed",
                "error": {"codexErrorInfo": "usageLimitExceeded"}}
            }}),
        });
        assert!(matches!(
            rx.try_recv().unwrap(),
            (7, Notice::TurnEnded { quota: true, .. })
        ));
    }

    #[test]
    fn model_selection_uses_workspace_preference_and_skips_rejected_models() {
        let catalog = json!({"data":[
            {"model":"default", "isDefault":true},
            {"model":"configured"},
            {"model":"workspace-choice"},
            {"model":"hidden", "hidden":true},
        ]});
        let pick = |preferred, configured, rejected: &[String]| {
            eligible_model(&catalog, preferred, configured, rejected)
                .and_then(|row| row["model"].as_str())
        };
        assert_eq!(
            pick(Some("workspace-choice"), Some("configured"), &[]),
            Some("workspace-choice")
        );
        assert_eq!(
            pick(
                Some("workspace-choice"),
                Some("configured"),
                &["workspace-choice".into()]
            ),
            Some("configured")
        );
        assert_eq!(
            pick(Some("hidden"), Some("unavailable"), &[]),
            Some("default")
        );
        assert_eq!(
            pick(
                None,
                None,
                &[
                    "default".into(),
                    "configured".into(),
                    "workspace-choice".into()
                ]
            ),
            None
        );
    }

    #[test]
    fn a_profile_argument_cannot_widen_run_permissions() {
        let launch = |args: &str| Launch {
            bin: None,
            args: Some(args.to_owned()),
            preferences: None,
            account_homes: None,
            auth_profile: None,
        };
        assert!(scoped_arguments(&launch("--profile work")).is_ok());
        assert!(scoped_arguments(&launch("--profile work -c sandbox_mode=full-access")).is_err());
        assert!(scoped_arguments(&launch("--dangerously-bypass-approvals-and-sandbox")).is_err());
    }

    #[test]
    fn accepts_the_expected_workspace_policy_and_rejects_network_and_other_roots() {
        let cwd = std::env::temp_dir().canonicalize().unwrap();
        let mut result = json!({
            "cwd": cwd,
            "modelProvider": "openai",
            "approvalPolicy": "on-request",
            "approvalsReviewer": "user",
            "sandbox": {
                "type": "workspaceWrite", "writableRoots": [],
                "networkAccess": false, "excludeTmpdirEnvVar": true, "excludeSlashTmp": true
            }
        });
        assert!(assert_scope(&cwd, &result).is_ok());
        result["sandbox"]["networkAccess"] = json!(true);
        assert!(assert_scope(&cwd, &result).is_err());
        result["sandbox"]["networkAccess"] = json!(false);
        result["sandbox"]["writableRoots"] = json!([cwd.join("another-root")]);
        assert!(assert_scope(&cwd, &result).is_err());
    }
}
