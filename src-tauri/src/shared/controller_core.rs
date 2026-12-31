use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{interval, timeout, MissedTickBehavior};
use std::future::Future;
use std::pin::Pin;

use crate::backend::app_server::{
    spawn_isolated_workspace_session, spawn_workspace_session, WorkspaceSession,
};
use crate::backend::events::{AppServerEvent, EventSink, TerminalExit, TerminalOutput};
use crate::codex::{args::parse_codex_args, home::resolve_default_codex_home};
use crate::types::{WorkspaceEntry, WorkspaceKind};

use super::controller_repo;
use super::controller_store::{
    CheckEvidence, ObjectiveModelSettings, RunContextUse, RunIntent, RunPhase, RunRecord, RunSpec, RunStore,
};
use super::project_queue::{JobState, ProjectJob, ProjectQueue};
use super::recovery_codex::RecoveryPlan;
use super::{recovery_codex, recovery_history};

const RPC_TIMEOUT: Duration = Duration::from_secs(12);
const TURN_MODEL_CHECK_DELAYED: &str =
    "Codex is running. The model check did not respond and will be retried.";
const THREAD_METADATA_TIMEOUT: &str = "thread/read did not respond.";
const MAX_RETRIES: u8 = 5;
const MAX_REPAIRS: u8 = 1;
// Only used when Codex has not supplied a future reset (e.g. unavailable authentication).
const UNKNOWN_USAGE_RECHECK_SECONDS: i64 = 60;
const WRITER_RECHECK_SECONDS: i64 = 15;

#[derive(Clone)]
pub(crate) struct Launch {
    pub access_mode: String,
    pub bin: Option<String>,
    pub args: Option<String>,
    pub preferences: Option<PathBuf>,
    pub account_homes: Option<PathBuf>,
    pub auth_profile: Option<uuid::Uuid>,
}

impl Launch {
    fn full_access(&self) -> bool {
        self.access_mode == "full-access"
    }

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
            false,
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
        self.spawn_with_access(entry, sink, false).await
    }

    async fn spawn_with_access<E: EventSink>(
        &self, entry: WorkspaceEntry, sink: E, full_access: bool,
    ) -> Result<Arc<WorkspaceSession>, String> {
        let bin = self.bin.clone();
        let args = Some(launch_arguments(self, full_access)?);
        let home = Some(self.home()?);
        let version = env!("CARGO_PKG_VERSION").into();
        if self.auth_profile.is_some() {
            spawn_isolated_workspace_session(entry, bin, args, home, version, sink).await
        } else {
            spawn_workspace_session(entry, bin, args, home, version, sink).await
        }
    }
}

pub(crate) type SharedSessionProvider = Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<Arc<WorkspaceSession>, String>> + Send>> + Send + Sync>;
type ThreadEvents = Arc<dyn Fn(AppServerEvent) + Send + Sync>;

pub(crate) enum RunCommand {
    Start(WorkspaceEntry, RunSpec, Launch),
    Adopt(WorkspaceEntry, RunSpec, Launch, Arc<WorkspaceSession>),
    FollowUp(WorkspaceEntry, String, RunSpec, Launch),
    Pause,
    Stop,
    ArchiveFinished(String),
    Resume(Launch),
    ResumeSaved(String, WorkspaceEntry, Launch),
    Steer { run_id: String, turn_id: String, input: Vec<Value> },
    Enqueue(ProjectJob, Launch),
    ApproveQueue(Vec<String>, String, Arc<WorkspaceSession>, Launch, bool),
    RecordIndependentCheck(String, String),
    QueueEnabled(bool, Launch),
    CancelQueued(String),
    Quit,
}

#[derive(Clone)]
pub(crate) struct ControllerHandle {
    root: PathBuf,
    commands: mpsc::Sender<(RunCommand, oneshot::Sender<Result<(), String>>)>,
    view: watch::Receiver<Option<RunRecord>>,
    queue: watch::Receiver<ProjectQueue>,
    usage_session: watch::Receiver<Option<UsageSession>>,
    last_run_usage: Arc<std::sync::Mutex<Option<(String, Value)>>>,
}

#[derive(Clone)]
struct UsageSession {
    run_id: String,
    server: Arc<WorkspaceSession>,
    login: String,
    workspace: String,
}

impl UsageSession {
    async fn confirm_scope(&self) -> Result<(), String> {
        let sessions = rpc(&self.server, "accountSession/list", json!({})).await?;
        if sessions["activeSessionId"] != self.login
            || !sessions["sessions"].as_array().into_iter().flatten().any(|session| {
                session["sessionId"] == self.login
                    && session["selectedWorkspaceAccountId"] == self.workspace
            })
        {
            return Err("The authorized Codex session changed. Waiting for the controller to reconnect.".into());
        }
        Ok(())
    }
}

impl ControllerHandle {
    pub(crate) fn spawn(root: PathBuf, launch: Launch, shared_session: SharedSessionProvider, thread_events: ThreadEvents) -> Result<Self, String> {
        let store = RunStore::open(root.clone())?;
        let mut run = store.load()?;
        // A different authorized account may have become available while offline.
        if let Some(record) = run.as_mut().filter(|r| r.thread_id.is_some()) {
            record.usage_workspaces_checked = false;
        }
        let queue = store.load_queue()?;
        let (commands, inbox) = mpsc::channel(8);
        let (publish, view) = watch::channel(run.clone());
        let (publish_queue, queue_view) = watch::channel(queue.clone());
        let (events, notices) = mpsc::channel(128);
        let (publish_usage_session, usage_session) = watch::channel(None);
        store.diagnostic("controller_started", None, run.as_ref());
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
            shared_session: Some(shared_session),
            thread_events,
            borrowed_events: None,
            goal_attached: false,
            publish_usage_session,
            verification: None,
            turn_model_check: None,
            recovery: None,
        };
        tauri::async_runtime::spawn(controller.serve(inbox, notices));
        Ok(Self {
            root,
            commands,
            view,
            queue: queue_view,
            usage_session,
            last_run_usage: Arc::new(std::sync::Mutex::new(None)),
        })
    }

    pub(crate) fn state(&self) -> Option<RunRecord> {
        self.view.borrow().clone()
    }

    pub(crate) fn conversation_run(&self, workspace_id: &str, thread_id: &str) -> Option<RunRecord> {
        if let Some(run) = self.state().filter(|run| !run.archived
            && run.workspace_id == workspace_id && run.thread_id.as_deref() == Some(thread_id))
        {
            return Some(run);
        }
        self.project_runs(Some(workspace_id)).into_iter()
            .find(|run| run.thread_id.as_deref() == Some(thread_id))
    }

    pub(crate) fn project_runs(&self, workspace_id: Option<&str>) -> Vec<RunRecord> {
        let active = self.state();
        let matches = |run: &RunRecord| !run.archived
            && workspace_id.is_none_or(|id| run.workspace_id == id);
        let saved = RunStore::read_archived_runs(&self.root).into_iter().filter(|run| {
            matches(run) && active.as_ref().is_none_or(|active| active.id != run.id)
        }).collect::<Vec<_>>();
        active.into_iter().filter(matches).chain(saved).collect()
    }

    pub(crate) async fn conversation(
        &self, run: RunRecord, launch: Launch, include_turns: bool, cursor: Option<String>,
    ) -> Result<Value, String> {
        let session = self.usage_session.borrow().clone().filter(|session| session.run_id == run.id);
        let response = if let Some(session) = session {
            session.confirm_scope().await?;
            let result = read_saved_conversation(&session.server, &run, include_turns, cursor).await?;
            session.confirm_scope().await?;
            let unchanged = self.usage_session.borrow().as_ref().is_some_and(|current| {
                current.run_id == session.run_id && current.login == session.login
                    && current.workspace == session.workspace && Arc::ptr_eq(&current.server, &session.server)
            });
            if !unchanged {
                return Err("The controller changed sessions while opening the conversation. Try again.".into());
            }
            result
        } else {
            read_disconnected_conversation(&run, launch, include_turns, cursor).await?
        };
        let latest = run.thread_id.as_deref().and_then(|thread| self.conversation_run(&run.workspace_id, thread))
            .filter(|latest| {
            latest.id == run.id && latest.worktree == run.worktree
                && latest.execution_owner() == run.execution_owner()
        }).ok_or("The controller changed conversations while opening the thread. Try again.")?;
        let mut response = response;
        response["result"]["thread"]["activeTurnId"] = json!(latest.turn_id);
        Ok(response)
    }

    pub(crate) async fn active_run_usage(&self) -> Option<Result<Value, String>> {
        let (run_id, phase) = self.view.borrow().as_ref().filter(|run| {
            run.intent == RunIntent::Running && !run.terminal()
        }).map(|run| (run.id.clone(), run.phase))?;
        let session = self.usage_session.borrow().clone().filter(|session| session.run_id == run_id);
        let Some(session) = session else {
            let mut snapshot = self.last_run_usage.lock().ok()
                .and_then(|last| last.as_ref().filter(|(id, _)| id == &run_id).map(|(_, view)| view.clone()))
                .unwrap_or_else(|| json!({"controllerScope":true}));
            snapshot["controllerWaiting"] = json!(true);
            snapshot["controllerWaitPhase"] = json!(phase);
            return Some(Ok(snapshot));
        };
        let result = super::codex_core::verified_rate_limits(
            &session.server,
            Some((&session.login, &session.workspace)),
            true,
        ).await;
        let same_server = self.usage_session.borrow().as_ref()
            .is_some_and(|current| Arc::ptr_eq(&current.server, &session.server));
        Some(if same_server {
            result.map(|mut response| {
                if response["workspaceVerified"] == true && response.pointer("/result/rateLimits").is_some() {
                    response["refreshedAt"] = json!(chrono::Utc::now().timestamp_millis());
                    if let Ok(mut last) = self.last_run_usage.lock() {
                        *last = Some((run_id, response.clone()));
                    }
                }
                response
            })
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

async fn read_saved_conversation(
    server: &WorkspaceSession, run: &RunRecord, include_turns: bool, cursor: Option<String>,
) -> Result<Value, String> {
    let thread_id = run.thread_id.as_deref().ok_or("This objective does not have a conversation yet.")?;
    let mut result = rpc(server, "thread/read", json!({
        "threadId":thread_id,"includeTurns":false,
    })).await?;
    validate_adopted_thread(&run.worktree, thread_id, &result)?;
    if include_turns {
        let mut page = super::codex_core::thread_history_page(server, thread_id, cursor).await?;
        result["thread"]["turns"] = page["turns"].take();
        result["historyNextCursor"] = page["nextCursor"].take();
    }
    Ok(json!({"result":result}))
}

async fn read_disconnected_conversation(
    run: &RunRecord, mut launch: Launch, include_turns: bool, cursor: Option<String>,
) -> Result<Value, String> {
    // A disconnected background goal has no writer. Open a short-lived reader
    // under the last verified execution account, using its original index.
    launch.access_mode = "current".into();
    launch.auth_profile = run.execution_profile;
    let home = launch.home()?;
    let entry = WorkspaceEntry {
        id: run.id.clone(), name: "Controller conversation".into(),
        path: crate::utils::normalize_windows_namespace_path(&run.worktree.to_string_lossy()),
        parent_id: None, kind: WorkspaceKind::Worktree, settings: Default::default(), worktree: None,
    };
    let server = if run.auth_profile == run.execution_profile {
        launch.spawn(entry, recovery_codex::SilentEvents).await?
    } else {
        let source = Launch { auth_profile: run.auth_profile, ..launch.clone() };
        let source_home = source.home()?;
        let probe = source.spawn(entry.clone(), recovery_codex::SilentEvents).await?;
        let config = rpc(&probe, "config/read", json!({"cwd":entry.path,"includeLayers":false})).await;
        probe.close_owned().await;
        let args = adopted_profile_arguments(&launch, &source_home, &home, &config?)
            .map_err(AttachError::message)?;
        spawn_isolated_workspace_session(entry, launch.bin.clone(), Some(args), Some(home.clone()),
            env!("CARGO_PKG_VERSION").into(), recovery_codex::SilentEvents).await?
    };
    let result = async {
        let before = launch.identity(&server, &home).await.map_err(AttachError::message)?;
        if run.execution_owner() != Some(before.owner.as_str()) {
            return Err("The saved conversation belongs to a different Codex account or workspace.".into());
        }
        check_project_context(&launch, &before, &run.repo).map_err(AttachError::message)?;
        let result = read_saved_conversation(&server, run, include_turns, cursor).await?;
        let after = launch.identity(&server, &home).await.map_err(AttachError::message)?;
        if after.owner != before.owner {
            return Err("The authorized Codex session changed while opening the conversation.".into());
        }
        check_project_context(&launch, &after, &run.repo).map_err(AttachError::message)?;
        Ok(result)
    }.await;
    server.close_owned().await;
    result
}

#[derive(Clone)]
struct ControllerEvents(mpsc::Sender<(u64, Notice)>, u64);

#[derive(Clone)]
struct ProfileEvents {
    run_id: String,
    workspace_id: String,
    run: watch::Receiver<Option<RunRecord>>,
    supervisor: ControllerEvents,
    desktop: ThreadEvents,
}

impl EventSink for ProfileEvents {
    fn emit_app_server_event(&self, mut event: AppServerEvent) {
        let message = &event.message;
        let is_run_thread = message.pointer("/params/threadId").and_then(Value::as_str)
            .is_some_and(|thread| self.run.borrow().as_ref().is_some_and(|run| {
                run.id == self.run_id && run.thread_id.as_deref() == Some(thread)
            }));
        // The desktop cannot answer RPC requests on a private connection.
        if is_run_thread && message.get("id").is_none() {
            let mut desktop_event = event.clone();
            desktop_event.workspace_id.clone_from(&self.workspace_id);
            (self.desktop)(desktop_event);
        }
        event.workspace_id.clone_from(&self.workspace_id);
        self.supervisor.emit_app_server_event(event);
    }

    fn emit_terminal_output(&self, _: TerminalOutput) {}
    fn emit_terminal_exit(&self, _: TerminalExit) {}
}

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
    TurnModel {
        id: String,
        result: Option<Result<Value, String>>,
    },
    Activity(&'static str),
    Interaction,
    ToolApproval,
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
            Some("mcpServer/elicitation/request") if is_tool_approval(&message) => Notice::ToolApproval,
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
    // The local desktop adapter reconnects the existing shared app-server.
    shared_session: Option<SharedSessionProvider>,
    thread_events: ThreadEvents,
    borrowed_events: Option<tokio::task::JoinHandle<()>>,
    goal_attached: bool,
    publish_usage_session: watch::Sender<Option<UsageSession>>,
    verification: Option<tokio::task::JoinHandle<()>>,
    turn_model_check: Option<tokio::task::JoinHandle<()>>,
    recovery: Option<(String, Option<oneshot::Sender<()>>)>,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn context_use(
    run: &RunRecord,
    scope: &WorkspaceIdentity,
    profile: Option<uuid::Uuid>,
    thread_id: Option<String>,
    model: &str,
    switched: bool,
) -> RunContextUse {
    RunContextUse {
        used_at: now(),
        account_id: scope.user.clone(),
        email: scope.email.clone(),
        profile_id: profile.map(|id| id.to_string()),
        workspace_id: scope.workspace.clone(),
        workspace_name: scope.workspace_name.clone(),
        project_name: run
            .repo
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        run_id: run.id.clone(),
        thread_id,
        model: Some(model.into()),
        switched,
    }
}

fn check_queued_repository(job: &ProjectJob) -> Result<(PathBuf, String), String> {
    let adopted = job.spec.existing_thread_id.is_some();
    let (repo, base) = controller_repo::inspect(&job.repo, adopted)?;
    if !adopted && !job.base.is_empty() && base != job.base {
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
    let exact_adopted_thread = run
        .spec
        .existing_thread_id
        .as_deref()
        .is_some_and(|thread| run.thread_id.as_deref() == Some(thread));
    if run.owner.as_deref() != owner {
        if run.thread_id.is_some() || !run.prior_threads.is_empty() {
            // An adopted native conversation can be re-authorized from another
            // saved Codex home. Its live attachment path rechecks the exact
            // thread, account, workspace, project permissions, repo path and
            // native goal before resuming; do not make a local-home digest a
            // prerequisite for those protocol checks.
            if !exact_adopted_thread {
                return Err(
                    "The saved Codex conversation needs its original authorized profile and workspace. The checkpoint is preserved."
                        .into(),
                );
            }
        }
        if !exact_adopted_thread && run.tokens_used >= run.spec.token_budget {
            return Err("The saved run has used its token budget.".into());
        }
    }
    if run.pending.as_deref() == Some("createWorktree") && !run.worktree.exists() {
        check_queued_repository(job).map(|_| ())
    } else {
        controller_repo::validate(run)
    }
}

fn resume_saved_run(run: &mut RunRecord, owner: Option<String>, _at: i64) {
    if run.owner != owner {
        run.tokens_before_thread = run.tokens_used;
        run.model = None;
        run.reasoning_effort = None;
        run.rejected_models.clear();
        run.owner = owner;
        run.execution_owner = None;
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
            let retry = self.run.as_ref()
                .filter(|run| run.intent == RunIntent::Running)
                .and_then(|run| run.next_retry_at)
                .filter(|at| *at > now());
            let next_queue_retry = self.queue.enabled.then(|| self.queue.items.iter()
                .filter(|job| job.state == JobState::Pending)
                .filter_map(|job| job.retry_at)
                .filter(|at| *at > now()).min()).flatten();
            let next = retry.into_iter().chain(next_queue_retry).min();
            let reset_wait = async move {
                match next {
                    Some(at) => tokio::time::sleep(Duration::from_secs(at.saturating_sub(now()).max(0) as u64)).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                biased;
                command = commands.recv() => {
                    let Some((command, reply)) = command else {
                        self.store.diagnostic("controller_stopped", Some("command channel closed"), self.run.as_ref());
                        break;
                    };
                    let quit = matches!(command, RunCommand::Quit);
                    let result = self.apply(command).await;
                    let _ = reply.send(result);
                    if quit {
                        self.store.diagnostic("controller_stopped", Some("quit requested"), self.run.as_ref());
                        break;
                    }
                }
                Some((connection, notice)) = notices.recv() => {
                    if connection != self.connection { continue; }
                    if let Err(error) = self.notice(notice).await { self.block(error).await; }
                }
                _ = pulse.tick() => self.tick().await,
                _ = reset_wait => self.tick().await,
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
        let previous = self.run()?;
        let mut candidate = previous.clone();
        apply(&mut candidate);
        self.store.save(&candidate)?;
        if previous.phase != candidate.phase || previous.intent != candidate.intent
            || previous.turn_id != candidate.turn_id
        {
            self.store.diagnostic("checkpoint_changed", None, Some(&candidate));
        }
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
                        workspace_id: None,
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
            RunCommand::Adopt(entry, spec, launch, server) => {
                self.adopt(entry, spec, launch, &server).await
            }
            RunCommand::FollowUp(entry, id, spec, launch) => {
                self.follow_up(entry, &id, spec, launch).await
            }
            RunCommand::Steer { run_id, turn_id, input } => {
                self.steer(&run_id, &turn_id, input).await
            }
            RunCommand::Enqueue(job, launch) => {
                job.spec.validate()?;
                if job.spec.existing_thread_id.is_some() {
                    return Err("Adopt a conversation from its original workspace.".into());
                }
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
                self.launch.access_mode.clone_from(&launch.access_mode);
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
            RunCommand::ArchiveFinished(id) => {
                let mut run = self.run()?.clone();
                if run.id != id || !run.terminal() {
                    return Err("Stop the selected run before archiving it.".into());
                }
                run.archived = true;
                self.store.archive(&run)?;
                self.save_queue(|queue| queue.items.retain(|job| job.id != id))?;
                self.save(|record| record.archived = true)
            }
            RunCommand::Quit if self.queue.enabled || self.run.as_ref().is_some_and(|run| {
                run.intent == RunIntent::Running
            }) => {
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
                let waiting = matches!(run.phase, RunPhase::WaitingForUsage | RunPhase::WaitingForAuthentication | RunPhase::WaitingForConversation);
                if run.terminal() || (run.intent == RunIntent::Running && !waiting) {
                    return Err("This run cannot be resumed.".into());
                }
                if run
                    .pending
                    .as_deref()
                    .is_some_and(|pending| pending != "createWorktree")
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
                    run.usage_workspaces_checked = false;
                    run.detail = "Checking workspace, permissions and usage.".into();
                })
            }
            RunCommand::ResumeSaved(id, entry, launch) => self.resume_saved(&id, entry, launch).await,
        }
    }

    async fn resume_saved(&mut self, id: &str, entry: WorkspaceEntry, launch: Launch) -> Result<(), String> {
        if self.recovery.is_some() || self.run.as_ref().is_some_and(|run| {
            run.intent == RunIntent::Running && !run.terminal()
        }) {
            return Err("Pause the active objective before resuming a saved run.".into());
        }
        let mut run = self.saved_run(id)?.ok_or("That saved objective could not be found.")?;
        if run.archived || run.workspace_id != entry.id || run.phase == RunPhase::Completed
            || run.thread_id.is_none() || run.pending.is_some()
        {
            return Err("This saved objective cannot be resumed from the selected project.".into());
        }
        let root = Path::new(&entry.path).canonicalize().map_err(|_| "The project folder is unavailable.")?;
        if root != run.repo {
            return Err("The selected project folder differs from the saved objective.".into());
        }
        controller_repo::validate(&run)?;
        if let Some(job) = self.queue.items.iter().find(|job| job.id == id) {
            check_resume(job, &run, job.context.as_deref())?;
            if job.context != run.owner {
                return Err("Review the saved objective's workspace approval in the project queue.".into());
            }
        }
        if let Some(previous) = self.run.as_ref().filter(|previous| previous.id != id) {
            self.store.archive(previous)?;
        }
        let owner = run.owner.clone();
        resume_saved_run(&mut run, owner, now());
        self.store.save(&run)?;
        self.launch = launch;
        self.run = Some(run.clone());
        self.publish.send_replace(Some(run));
        self.reconcile_queue()
    }

    async fn steer(&self, run_id: &str, turn_id: &str, input: Vec<Value>) -> Result<(), String> {
        let run = self.run()?;
        if run.id != run_id || run.intent != RunIntent::Running || run.phase != RunPhase::Running
            || run.turn_id.as_deref() != Some(turn_id)
        {
            return Err("The active turn changed. Your message is still in the composer.".into());
        }
        let thread = run.thread_id.as_deref().ok_or("The conversation is unavailable.")?;
        let session = self.publish_usage_session.borrow().clone()
            .filter(|session| session.run_id == run_id)
            .ok_or("Waiting for the authorized Codex session.")?;
        let launch = Launch { auth_profile: run.execution_profile, ..self.launch.clone() };
        let scope = launch.identity(&session.server, &launch.home()?).await.map_err(AttachError::message)?;
        if run.execution_owner() != Some(scope.owner.as_str()) || scope.workspace != session.workspace {
            return Err("The authorized account or workspace changed before sending.".into());
        }
        check_project_context(&launch, &scope, &run.repo).map_err(AttachError::message)?;
        session.confirm_scope().await?;
        let response = rpc(&session.server, "turn/steer", json!({
            "threadId":thread,"expectedTurnId":turn_id,"input":input,
        })).await?;
        if response["turnId"] != turn_id {
            return Err("Codex did not confirm delivery. Check the conversation before resending.".into());
        }
        Ok(())
    }

    async fn adopt(&mut self, entry: WorkspaceEntry, spec: RunSpec, launch: Launch, server: &WorkspaceSession) -> Result<(), String> {
        let mut spec = spec;
        if launch.access_mode == "read-only" {
            return Err("The controller is set to read only in Settings → Codex.".into());
        }
        if self.recovery.is_some() || self.run.as_ref().is_some_and(|run| {
            run.intent == RunIntent::Running && !run.terminal()
        }) {
            return Err("Pause the active objective before adopting another conversation.".into());
        }
        if self.queue.items.len() >= 200 || self.queue.items.iter().any(|job| {
            spec.existing_thread_id.is_some() && job.spec.existing_thread_id == spec.existing_thread_id
        }) {
            return Err("This conversation is already in the queue, or the queue is full. Resume its saved objective.".into());
        }
        let path = PathBuf::from(&entry.path);
        let (repo, base) = tokio::task::spawn_blocking(move || controller_repo::inspect(&path, true))
            .await.map_err(|_| "Repository inspection stopped.")??;
        let scope = queue_identity(server, &launch).await?;
        check_project_context(&launch, &scope, &repo).map_err(|error| error.message())?;
        if spec.existing_thread_id.is_none() {
            // A new objective in the selected folder uses the same durable
            // native conversation path as an explicitly adopted chat.
            let mut validated = spec.clone();
            validated.existing_thread_id = Some(uuid::Uuid::nil().to_string());
            validated.validate()?;
            let cwd = crate::utils::normalize_windows_namespace_path(&repo.to_string_lossy());
            let response = timeout(RPC_TIMEOUT, server.send_request_for_workspace(
                &entry.id, "thread/start", json!({"cwd": cwd}),
            )).await.map_err(|_| "Codex did not respond when opening the project conversation.")??;
            let result = native_resume_result(response).map_err(AttachError::message)?;
            let thread = result["thread"]["id"].as_str().ok_or("Codex did not return a project conversation ID.")?;
            validate_adopted_thread(&repo, thread, &result)?;
            spec.existing_thread_id = Some(thread.to_owned());
        }
        spec.validate()?;
        let thread = spec.existing_thread_id.as_deref().ok_or("Select an existing Codex conversation.")?;
        let info = rpc(server, "thread/read", json!({"threadId": thread, "includeTurns": false})).await?;
        validate_adopted_thread(&repo, thread, &info)?;
        if queue_owner(server, &launch).await? != scope.owner {
            return Err("The authenticated workspace changed during review.".into());
        }
        let checkpoint = self.run.as_ref().filter(|run| {
            run.phase == RunPhase::Stopped && run.workspace_id == entry.id
                && run.repo == repo && run.spec == spec
        }).cloned();
        let checkpoint = match checkpoint {
            Some(run) => Some(run),
            None => self.store.stopped_adoption(&entry.id, &repo, &spec)?,
        };
        let job = ProjectJob {
            id: checkpoint.as_ref().map_or_else(|| uuid::Uuid::new_v4().to_string(), |run| run.id.clone()),
            repo,
            base: checkpoint.as_ref().map_or(base, |run| run.base.clone()),
            spec,
            workspace_id: Some(entry.id.clone()),
            source_revision: None,
            recovery_key: None,
            recovery: None,
            recovery_plan: None,
            retry_at: None,
            recovery_attempts: 0,
            context: checkpoint.as_ref().and_then(|run| run.owner.clone()).or(Some(scope.owner)),
            auth_profile: None,
            state: JobState::Pending,
            detail: "Waiting to resume the original conversation.".into(),
        };
        if let Some(run) = &checkpoint {
            check_resume(&job, run, job.context.as_deref())?;
        }
        // Persist the job before attaching. start_run archives the previous checkpoint.
        if self.run.as_ref().is_some_and(|run| run.phase == RunPhase::Paused) {
            self.save(|run| run.phase = RunPhase::Blocked)?;
        }
        self.save_queue(|queue| {
            queue.enabled = true;
            queue.items.insert(0, job.clone());
        })?;
        self.start_run(entry.id, job, launch).await?;
        self.reconcile_queue()
    }

    async fn follow_up(&mut self, entry: WorkspaceEntry, id: &str, mut spec: RunSpec, launch: Launch) -> Result<(), String> {
        if launch.access_mode == "read-only" {
            return Err("The controller is set to read only in Settings → Codex.".into());
        }
        if self.recovery.is_some() || self.run.as_ref().is_some_and(|run| {
            !run.terminal() && run.phase != RunPhase::Blocked
        }) {
            return Err("Finish or stop the active objective before starting a follow-up.".into());
        }
        let mut run = self.saved_run(id)?.ok_or("The completed objective could not be found.")?;
        let paused_at_verification = run.phase == RunPhase::Blocked && run.detail.starts_with("Verification could not finish.");
        let blocked_by_codex = run.phase == RunPhase::Blocked && run.detail.starts_with("Codex marked the native goal blocked.");
        if run.archived || run.workspace_id != entry.id || run.thread_id != spec.existing_thread_id
            || run.thread_id.is_none() || run.execution_owner().is_none()
            || !(run.phase == RunPhase::Completed || paused_at_verification || blocked_by_codex)
            || run.pending.is_some()
        {
            return Err("A follow-up requires a completed objective or a recorded verification or Codex block in its original project and conversation.".into());
        }
        assert_cwd(&run.repo, &json!(entry.path))?;
        controller_repo::validate(&run)?;
        // Keep the original run's checkout semantics, including an isolated worktree.
        spec.existing_thread_id = run.spec.existing_thread_id.clone();
        spec.validate()?;
        let previous_goal = saved_goal_objective(&run);
        if previous_goal == spec.goal() {
            return Err("The follow-up must have a different native objective.".into());
        }
        if let Some(active) = &self.run {
            if active.id != run.id { self.store.archive(active)?; }
        }
        self.disconnect().await;
        let owner = run.owner.clone();
        resume_saved_run(&mut run, owner, now());
        run.spec = spec;
        run.replaces_goal = Some(super::controller_store::GoalReplacement {
            objective: previous_goal,
            paused_at_verification,
            blocked_by_codex,
            clearing: false,
        });
        run.model = None;
        run.reasoning_effort = None;
        run.rejected_models.clear();
        run.tokens_used = 0;
        run.tokens_before_thread = 0;
        run.repairs = 0;
        run.evidence = None;
        run.usage_workspaces_checked = false;
        run.detail = "Preparing the follow-up in the original conversation and checkout.".into();
        self.store.save(&run)?;
        self.run = Some(run.clone());
        self.publish.send_replace(Some(run));
        self.launch = launch;
        self.reconcile_queue()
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
            head: controller_repo::inspect(&run.worktree, true)?.1,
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
            run.archived = false;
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
        let existing_thread = job.spec.existing_thread_id.clone();
        let adopted = existing_thread.is_some();
        let worktree = if adopted {
            repo.clone()
        } else {
            controller_repo::worktree_path(&repo, &job.id)
                .ok_or("Select a repository with a parent directory for the isolated worktree.")?
        };
        let run = RunRecord {
            archived: false,
            version: 1,
            worktree,
            id: job.id,
            workspace_id,
            repo,
            spec: job.spec,
            base: if adopted && !job.base.is_empty() { job.base } else { base },
            intent: RunIntent::Running,
            phase: RunPhase::Preparing,
            generation: 1,
            thread_id: existing_thread,
            prior_threads: Vec::new(),
            turn_id: None,
            model: None,
            reasoning_effort: None,
            rejected_models: Vec::new(),
            tokens_used: 0,
            tokens_before_thread: 0,
            next_retry_at: None,
            retries: 0,
            repairs: 0,
            detail: if adopted { "Preparing to resume the original conversation." } else { "Preparing an isolated worktree." }.into(),
            evidence: None,
            pending: (!adopted).then(|| "createWorktree".into()),
            owner: job.context,
            execution_owner: None,
            execution_profile: None,
            usage_workspaces_checked: false,
            auth_profile: job.auth_profile,
            context_history: Vec::new(),
            replaces_goal: None,
        };
        self.store.save(&run)?;
        self.run = Some(run.clone());
        self.publish.send_replace(Some(run));
        self.launch = launch;
        if adopted {
            return Ok(());
        }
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
            // Recover the queue if shutdown happened between the checkpoint and queue writes.
            if run.replaces_goal.is_some() && self.queue.items.iter().any(|job| job.id == run.id && job.spec != run.spec) {
                let id = run.id.clone();
                let spec = run.spec.clone();
                let detail = run.detail.clone();
                self.save_queue(|queue| {
                    if let Some(job) = queue.items.iter_mut().find(|job| job.id == id) {
                        job.spec = spec;
                        job.retry_at = None;
                        job.state = state;
                        job.detail = detail;
                    }
                })?;
                return Ok(());
            }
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
                    RunPhase::WaitingForUsage | RunPhase::WaitingForAuthentication | RunPhase::WaitingForConversation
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
            if waiting.workspace_check_due() || waiting.next_retry_at.is_some_and(|retry| retry <= at) {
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
            let workspace_id = job.workspace_id.clone().unwrap_or_else(|| id.clone());
            if let Err(error) = self.start_run(workspace_id, job, self.launch.clone()).await {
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
                Err(error) if error.starts_with(recovery_codex::USAGE_WAIT) || error == recovery_codex::IDENTITY_WAIT => {
                    job.state = JobState::Pending;
                    let reset = error.strip_prefix(recovery_codex::USAGE_WAIT)
                        .and_then(|value| value.trim().parse::<i64>().ok());
                    job.retry_at = Some(reset.unwrap_or_else(|| now() + UNKNOWN_USAGE_RECHECK_SECONDS));
                    job.detail = if reset.is_some() { recovery_codex::USAGE_WAIT.into() } else { error };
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
            || (!run.workspace_check_due() && run.next_retry_at.is_some_and(|time| now() < time))
        {
            return;
        }
        if self.server.is_none() {
            self.store.diagnostic("attach_attempt", None, Some(run));
            match self.attach().await {
                Ok(()) => {
                    if self.goal_attached {
                        self.store.diagnostic("goal_attached", None, self.run.as_ref());
                    }
                }
                Err(AttachError::Blocked(error) | AttachError::ModelUnavailable(error)) => self.block(error).await,
                Err(AttachError::Retry(error) | AttachError::WorkspaceCheck(error)) => self.retry(error).await,
                Err(AttachError::ConversationLocked) => {
                    self.store.diagnostic("attach_wait", Some("another Codex writer holds the conversation"), self.run.as_ref());
                    self.disconnect().await;
                    if let Err(error) = self.save(|run| {
                        run.phase = RunPhase::WaitingForConversation;
                        run.next_retry_at = Some(now() + UNKNOWN_USAGE_RECHECK_SECONDS);
                        run.detail = AttachError::ConversationLocked.message();
                    }) {
                        self.block(error).await;
                    }
                }
                Err(AttachError::WriterBusy) => {
                    self.disconnect().await;
                    if let Err(error) = self.save(|run| {
                        run.phase = RunPhase::Reconnecting;
                        run.next_retry_at = Some(now() + WRITER_RECHECK_SECONDS);
                        run.detail = "Waiting for Codex to finish active work before switching workspaces or resuming this conversation.".into();
                    }) {
                        self.block(error).await;
                    }
                }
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
        if self.launch.access_mode == "read-only" {
            return Err(AttachError::Blocked("The controller is set to read only in Settings → Codex.".into()));
        }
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
        if run.spec.existing_thread_id.is_some() {
            return self.attach_adopted(&run).await;
        }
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
        let events = self.profile_events(&run);
        let server = launch
            .spawn_with_access(
                entry,
                events,
                launch.full_access(),
            )
            .await
            .map_err(AttachError::Retry)?;
        self.server = Some(server.clone());
        if run.thread_id.is_some() && (run.phase == RunPhase::WaitingForUsage || run.execution_owner.is_some() || run.replaces_goal.is_some()) {
            return self.attach_saved_conversation(&run, &launch, &server).await;
        }
        let scope = launch.identity(&server, &home).await?;
        let owner = scope.owner.clone();
        if run.thread_id.is_some() && run.owner.as_ref().is_some_and(|previous| previous != &owner) {
            return self.attach_saved_conversation(&run, &launch, &server).await;
        }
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
        let usage = scoped_usage(&server, &scope)
            .await
            .map_err(|error| {
                if requires_sign_in(&error) {
                    AttachError::AuthenticationRequired
                } else {
                    AttachError::Retry(error)
                }
            })?;
        if !usage.as_ref().is_some_and(usage_allowed) {
            self.wait_for_usage(usage.as_ref()).await.map_err(AttachError::Blocked)?;
            return Ok(());
        }
        let mut params = thread_params(&run, launch.full_access());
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
        if !launch.full_access() {
            disable_worktree_mcp(&config, &mut params);
        }
        let current = launch.identity(&server, &home).await?;
        if current.owner != scope.owner {
            return Err(AttachError::ScopeChanged);
        }
        let model = apply_eligible_model(
            &server,
            &config,
            preferred.as_deref(),
            &run.rejected_models,
            run.spec.model_settings.as_ref(),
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
            run_id: run.id.clone(),
            server: server.clone(),
            login: confirmed.login.clone(),
            workspace: confirmed.workspace.clone(),
        }));
        // Persist only confirmed execution settings. Keep the requested settings in RunSpec.
        let expected_effort = requested_effective_effort(&run.spec, &params);
        self.save(|run| {
            run.model = None;
            run.reasoning_effort = None;
        }).map_err(AttachError::Blocked)?;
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
                Some("complete" | "usageLimited" | "paused" | "blocked") => {}
                _ => {
                    return Err(AttachError::Blocked(
                        "The saved goal is missing, blocked or out of budget.".into(),
                    ))
                }
            }
            params["threadId"] = json!(thread);
            params["excludeTurns"] = json!(true);
            let resumed = rpc(&server, "thread/resume", params)
                .await
                .map_err(saved_thread_error)?;
            assert_execution_scope(&run.worktree, &resumed, launch.full_access()).map_err(AttachError::Blocked)?;
            confirm_model(&resumed, &model).map_err(AttachError::Blocked)?;
            confirm_requested_effort(&resumed, expected_effort.as_deref()).map_err(AttachError::Blocked)?;
            self.save(|run| {
                run.model = Some(model.clone());
                run.reasoning_effort = resumed["reasoningEffort"].as_str().map(str::to_owned);
            }).map_err(AttachError::Blocked)?;
            if !launch.full_access() {
                confirm_mcp_scope(&server, thread).await.map_err(AttachError::Blocked)?;
            }
            self.goal_attached = true;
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
            let remaining = run.spec.token_budget.saturating_sub(run.tokens_used);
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
            assert_execution_scope(&run.worktree, &result, launch.full_access()).map_err(AttachError::Blocked)?;
            confirm_model(&result, &model).map_err(AttachError::Blocked)?;
            confirm_requested_effort(&result, expected_effort.as_deref()).map_err(AttachError::Blocked)?;
            self.save(|run| {
                run.model = Some(model.clone());
                run.reasoning_effort = result["reasoningEffort"].as_str().map(str::to_owned);
            }).map_err(AttachError::Blocked)?;
            let thread = result
                .pointer("/thread/id")
                .and_then(Value::as_str)
                .ok_or_else(|| AttachError::Blocked("Codex did not return a thread ID.".into()))?
                .to_owned();
            if !launch.full_access() {
                confirm_mcp_scope(&server, &thread).await.map_err(AttachError::Blocked)?;
            }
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
            self.goal_attached = true;
            goal_status(&server, &thread, "active", "user")
                .await
                .map_err(AttachError::Retry)?;
        }
        let current = self
            .run
            .as_ref()
            .ok_or_else(|| AttachError::Blocked("The run checkpoint disappeared.".into()))?;
        let switched = current
            .execution_owner()
            .is_some_and(|owner| owner != confirmed.owner.as_str());
        let thread_id = current.thread_id.clone();
        let usage_record = context_use(
            current,
            &confirmed,
            launch.auth_profile,
            thread_id,
            &model,
            switched,
        );
        self.save(|run| {
            run.execution_profile = launch.auth_profile;
            run.record_context_use(usage_record);
            run.phase = RunPhase::Running;
            run.turn_id = None;
            run.next_retry_at = None;
            run.detail = "Codex is working toward the objective.".into();
        })
        .map_err(AttachError::Blocked)
    }

    async fn attach_adopted(&mut self, run: &RunRecord) -> Result<(), AttachError> {
        let thread = run.thread_id.as_deref().ok_or_else(|| AttachError::Blocked("The adopted checkpoint has no conversation ID.".into()))?;
        let connect = self.shared_session.as_ref().ok_or_else(|| AttachError::Blocked("The original desktop Codex session is unavailable.".into()))?;
        let server = connect(run.workspace_id.clone()).await.map_err(AttachError::Retry)?;
        let mut events = server.controller_events.subscribe();
        let thread_id = thread.to_owned();
        let workspace_id = run.workspace_id.clone();
        self.connection = self.connection.wrapping_add(1);
        let sink = ControllerEvents(self.events.clone(), self.connection);
        self.borrowed_events = Some(tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(message) => {
                        if message.pointer("/params/threadId").and_then(Value::as_str) == Some(thread_id.as_str())
                            || message["method"] == "account/updated"
                        {
                            sink.emit_app_server_event(AppServerEvent { workspace_id: workspace_id.clone(), message });
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }));
        self.server = Some(server.clone());
        let mut launch = self.launch.clone();
        launch.auth_profile = None;
        self.attach_saved_conversation(run, &launch, &server).await
    }

    async fn attach_saved_conversation(
        &mut self,
        run: &RunRecord,
        launch: &Launch,
        server: &Arc<WorkspaceSession>,
    ) -> Result<(), AttachError> {
        let thread = run.thread_id.as_deref().ok_or(AttachError::ScopeChanged)?;
        let mut checked = std::collections::BTreeSet::new();
        let mut unavailable = AttachError::ScopeChanged;
        let mut resume_error = None;
        let mut profile_notes = Vec::new();
        let mut next_retry = match self.try_saved_profile(run, launch, server, thread, &mut checked, false).await {
            Ok(AdoptedProfile::Attached) => return Ok(()),
            Ok(AdoptedProfile::Wait(at)) => {
                profile_notes.push("Original profile: included usage exhausted".to_owned());
                Some(at)
            }
            Ok(AdoptedProfile::Selected(_)) => return Err(AttachError::ScopeChanged),
            Err(error @ (AttachError::WorkspaceCheck(_) | AttachError::ModelUnavailable(_) | AttachError::WriterBusy)) => {
                resume_error = Some(error);
                None
            }
            Err(error) if can_continue_profile_failover(&error) => {
                profile_notes.push(format!("Original profile: {}", error.summary()));
                unavailable = error;
                None
            }
            Err(error) => return Err(error),
        };
        let mut profiles = match launch.preferences.as_deref() {
            Some(path) => super::controller_store::read_preferences(path).map_err(AttachError::Blocked)?
                .profile_labels.into_iter().map(|(id, label)| (Some(id), label)).collect::<Vec<_>>(),
            None => Vec::new(),
        };
        if launch.auth_profile.is_some() {
            profiles.push((None, "Shared Codex home".into()));
        }
        profiles.retain(|(id, _)| *id != launch.auth_profile);
        profiles.sort_by_key(|(id, _)| *id != run.execution_profile);
        if !profiles.is_empty() {
            // Only a materialized goal can move to another process. Use the
            // original server's source and config, never paths from the prompt.
            let primary_home = launch.home().map_err(AttachError::Blocked)?;
            let info = adopted_thread_request(server, "thread/read", json!({"threadId":thread,"includeTurns":false})).await?;
            validate_adopted_thread(&run.worktree, thread, &info).map_err(AttachError::Blocked)?;
            let saved = adopted_thread_request(server, "thread/goal/get", json!({"threadId":thread})).await?;
            let goal = &saved["goal"];
            let resumable = goal["objective"].as_str() == Some(saved_goal_objective(run).as_str())
                && matches!(goal["status"].as_str(), Some("paused" | "blocked" | "usageLimited"));
            let pending_replacement = run.replaces_goal.as_ref().is_some_and(|replacement|
                replacement.matches_previous(goal) || replacement.clearing && goal.is_null());
            if resumable || pending_replacement
            {
                let source = info["thread"]["path"].as_str().ok_or(AttachError::ScopeChanged)?;
                let config = rpc(&server, "config/read", json!({
                    "cwd":crate::utils::normalize_windows_namespace_path(&run.worktree.to_string_lossy()), "includeLayers":false
                })).await.map_err(AttachError::Retry)?;
                self.disconnect().await;
                for (profile, label) in profiles {
                    let other = Launch { auth_profile: profile, ..launch.clone() };
                    let Ok(private) = other.home() else {
                        profile_notes.push(format!("{label}: profile unavailable or archived"));
                        continue;
                    };
                    // Probe at the private home without project data or the shared index.
                    let entry = WorkspaceEntry {
                        id: run.workspace_id.clone(), name: "Controller profile".into(),
                        path: crate::utils::normalize_windows_namespace_path(&private.to_string_lossy()),
                        parent_id: None, kind: WorkspaceKind::Main, settings: Default::default(), worktree: None,
                    };
                    // A profile may have several permitted memberships. If its first
                    // writer is rejected, continue with its remaining unchecked ones.
                    loop {
                        let Ok(probe) = other.spawn(entry.clone(), recovery_codex::SilentEvents).await else {
                            profile_notes.push(format!("{label}: Codex could not open this profile"));
                            break;
                        };
                        let result = self.try_saved_profile(run, &other, &probe, thread, &mut checked, true).await;
                        probe.close_owned().await;
                        match result {
                            Ok(AdoptedProfile::Selected(selected)) => {
                                match self.attach_profile_writer(run, &other, entry.clone(), selected, source, &primary_home, &config).await {
                                    Ok(()) => return Ok(()),
                                    Err(error) if can_continue_profile_failover(&error) => {
                                        profile_notes.push(format!("{label}: {}", error.summary()));
                                        resume_error = Some(error);
                                        self.disconnect().await;
                                    }
                                    Err(error) => return Err(error),
                                }
                            }
                            Ok(AdoptedProfile::Wait(reset)) => {
                                profile_notes.push(format!("{label}: included usage exhausted"));
                                next_retry = Some(next_retry.map_or(reset, |at| at.min(reset)));
                                break;
                            }
                            Err(error @ (AttachError::WriterBusy | AttachError::WorkspaceCheck(_))) => {
                                profile_notes.push(format!("{label}: {}", error.summary()));
                                resume_error.get_or_insert(error);
                                break;
                            }
                            Err(error) => {
                                profile_notes.push(format!("{label}: {}", error.summary()));
                                break;
                            }
                            Ok(AdoptedProfile::Attached) => break,
                        }
                    }
                }
            } else if goal["status"] == "active" {
                return Err(AttachError::WriterBusy);
            }
        }
        if let Some(error) = resume_error {
            return Err(match error {
                AttachError::WorkspaceCheck(message) if !profile_notes.is_empty() => {
                    AttachError::WorkspaceCheck(format!("{message}. {}", profile_notes.join(" · ")))
                }
                error => error,
            });
        }
        if let Some(retry) = next_retry {
            self.save(|record| {
                record.phase = RunPhase::WaitingForUsage;
                record.next_retry_at = Some(retry.min(now() + UNKNOWN_USAGE_RECHECK_SECONDS));
                record.usage_workspaces_checked = true;
                record.detail = format!("Checked {} authorized account/workspace combinations. {}.", checked.len(), profile_notes.join(" · "));
            }).map_err(AttachError::Blocked)?;
            self.disconnect().await;
            return Ok(());
        }
        Err(unavailable)
    }

    async fn attach_profile_writer(
        &mut self, run: &RunRecord, launch: &Launch, mut entry: WorkspaceEntry,
        selected: WorkspaceIdentity, source: &str, source_home: &Path, config: &Value,
    ) -> Result<(), AttachError> {
        let thread = run.thread_id.as_deref().ok_or(AttachError::ScopeChanged)?;
        let private = launch.home().map_err(AttachError::Blocked)?;
        check_project_context(launch, &selected, &run.repo)?;
        let args = adopted_profile_arguments(launch, source_home, &private, config)?;
        entry.path = crate::utils::normalize_windows_namespace_path(&run.worktree.to_string_lossy());
        self.connection = self.connection.wrapping_add(1);
        let events = self.profile_events(run);
        let child = spawn_isolated_workspace_session(
            entry, launch.bin.clone(), Some(args), Some(private.clone()), env!("CARGO_PKG_VERSION").into(), events
        ).await.map_err(AttachError::Retry)?;
        self.server = Some(child.clone());
        let scope = launch.identity(&child, &private).await?;
        if scope.owner != selected.owner {
            return Err(AttachError::ScopeChanged);
        }
        check_project_context(launch, &scope, &run.repo)?;
        let usage = scoped_usage(&child, &scope).await.map_err(AttachError::Retry)?;
        if !usage.as_ref().is_some_and(usage_allowed) {
            return Err(AttachError::ScopeChanged);
        }
        self.resume_saved_goal(run, launch, &private, &child, thread, scope, Some((source, config))).await
    }

    async fn try_saved_profile(
        &mut self, run: &RunRecord, launch: &Launch, server: &Arc<WorkspaceSession>, thread: &str,
        checked: &mut std::collections::BTreeSet<(String, String)>,
        probe_only: bool,
    ) -> Result<AdoptedProfile, AttachError> {
        let home = launch.home().map_err(AttachError::Blocked)?;
        let mut initial = launch.identity(server, &home).await.map_err(|error| match error {
            AttachError::Retry(message) => AttachError::WorkspaceCheck(message),
            error => error,
        })?;
        let list = match live_memberships(server).await {
            Err(AttachError::AuthenticationRequired) => {
                // Codex owns credential reload and renewal. A successful account/read
                // alone does not prove that the workspace service accepts the login.
                let current = read_identity(
                    server, &home, launch.args.as_deref(), launch.auth_profile.is_some(), true,
                ).await.map_err(|error| match error {
                    AttachError::Retry(message) => AttachError::WorkspaceCheck(message),
                    error => error,
                })?;
                if current.user != initial.user || current.workspace != initial.workspace {
                    return Err(AttachError::ScopeChanged);
                }
                initial = current;
                live_memberships(server).await?
            }
            result => result.map_err(|error| match error {
                AttachError::Retry(message) => AttachError::WorkspaceCheck(message),
                error => error,
            })?,
        };
        let candidates = saved_workspace_candidates(run, launch, &home, &initial, &list, probe_only)?;
        let mut next_retry = None;
        let mut last_error = None;
        let mut fatal_error = None;
        let mut selected = initial.workspace.clone();
        let mut switch_error = None;
        for workspace in candidates {
            let key = (initial.user.clone(), workspace.clone());
            if checked.contains(&key) { continue; }
            if workspace != selected {
                let switch = if probe_only {
                    switch_verified_workspace(server, &initial.login, &workspace).await.map_err(AttachError::Retry)
                } else {
                    switch_idle_workspace(server, &initial.login, thread, &workspace).await
                };
                if let Err(error) = switch {
                    let actual = launch.identity(server, &home).await?;
                    if actual.login != initial.login || actual.user != initial.user || actual.workspace != selected {
                        return Err(AttachError::ScopeChanged);
                    }
                    if matches!(error, AttachError::WriterBusy) {
                        switch_error = Some(error);
                        break;
                    }
                    // Codex can reject a reported membership due to a current policy or login requirement.
                    switch_error = Some(AttachError::WorkspaceCheck(error.message()));
                    continue;
                }
                selected = workspace.clone();
            }
            let checked_scope = async {
                let scope = launch.identity(server, &home).await?;
                if scope.login != initial.login || scope.user != initial.user || scope.workspace != workspace {
                    return Err(AttachError::ScopeChanged);
                }
                check_project_context(launch, &scope, &run.repo)?;
                let usage = scoped_usage(server, &scope).await.map_err(AttachError::WorkspaceCheck)?;
                Ok::<_, AttachError>((scope, usage))
            }.await;
            let (scope, usage) = match checked_scope {
                Ok(result) => result,
                Err(error @ AttachError::WorkspaceCheck(_)) => {
                    switch_error = Some(error);
                    continue;
                }
                Err(error) => {
                    fatal_error = Some(error);
                    break;
                }
            };
            let Some(allowed) = usage.as_ref().and_then(|u| u["ordinaryUsageAllowed"].as_bool()) else {
                switch_error = Some(AttachError::WorkspaceCheck("Could not verify usage for an authorized workspace.".into()));
                continue;
            };
            checked.insert(key);
            if !allowed {
                if !probe_only && run.execution_owner() == Some(scope.owner.as_str()) {
                    pause_exhausted_saved_goal(server, run, launch, &home, thread, &scope).await?;
                }
                let retry = next_usage_check(usage.as_ref(), now());
                next_retry = Some(next_retry.map_or(retry, |earliest: i64| earliest.min(retry)));
                continue;
            }
            if probe_only { return Ok(AdoptedProfile::Selected(scope)); }
            match self.resume_saved_goal(run, launch, &home, server, thread, scope, None).await {
                Ok(()) => return Ok(AdoptedProfile::Attached),
                Err(error) if can_continue_profile_failover(&error) => last_error = Some(error),
                Err(error) => {
                    fatal_error = Some(error);
                    break;
                }
            }
        }
        // Keep the starting context when no candidate could continue. Codex
        // controls credential changes and verifies the restored workspace too.
        let current = launch.identity(server, &home).await?;
        if current.login != initial.login || current.user != initial.user {
            return Err(AttachError::ScopeChanged);
        }
        if current.workspace != initial.workspace {
            let restored = if probe_only {
                switch_verified_workspace(server, &initial.login, &initial.workspace).await.map_err(AttachError::WorkspaceCheck)
            } else {
                switch_idle_workspace(server, &initial.login, thread, &initial.workspace).await.map_err(|error| match error {
                    AttachError::Retry(message) => AttachError::WorkspaceCheck(message),
                    error => error,
                })
            };
            if let Err(error) = restored {
                // A failed switch-back must not prevent the independent profile
                // scan. Never attach a writer using an unverified scope.
                switch_error.get_or_insert(error);
            }
        }
        if let Some(error) = fatal_error {
            return Err(error);
        }
        // A failed switch or a rejected writer needs its own recovery path.
        // An exhausted earlier candidate does not explain that failure.
        if let Some(error) = last_error.or(switch_error) {
            return Err(error);
        }
        if let Some(retry) = next_retry {
            return Ok(AdoptedProfile::Wait(retry));
        }
        Err(AttachError::ScopeChanged)
    }

    fn profile_events(&self, run: &RunRecord) -> ProfileEvents {
        ProfileEvents {
            run_id: run.id.clone(),
            workspace_id: run.workspace_id.clone(),
            run: self.publish.subscribe(),
            desktop: self.thread_events.clone(),
            supervisor: ControllerEvents(self.events.clone(), self.connection),
        }
    }

    async fn resume_saved_goal(
        &mut self,
        run: &RunRecord,
        launch: &Launch,
        home: &Path,
        server: &Arc<WorkspaceSession>,
        thread: &str,
        scope: WorkspaceIdentity,
        original: Option<(&str, &Value)>,
    ) -> Result<(), AttachError> {
        let is_worktree = run.spec.existing_thread_id.is_none();
        let switched = run.execution_owner() != Some(scope.owner.as_str());
        let info = adopted_thread_request(server, "thread/read", json!({"threadId": thread,"includeTurns":false})).await?;
        validate_adopted_thread(&run.worktree, thread, &info).map_err(AttachError::Blocked)?;
        if let Some((source, _)) = original {
            assert_cwd(Path::new(source), &info["thread"]["path"]).map_err(|_| AttachError::ScopeChanged)?;
        }
        let earlier = adopted_thread_request(server, "thread/goal/get", json!({"threadId":thread})).await?;
        let objective = saved_goal_objective(run);
        let existing = &earlier["goal"];
        let same_goal = existing["objective"].as_str() == Some(objective.as_str());
        if run.replaces_goal.is_some() {
            validate_follow_up_goal(run, existing, same_goal, switched)?;
        } else if !existing.is_null() && !same_goal && existing["status"] != "complete" {
            return Err(AttachError::Blocked("This conversation has a different unfinished native goal. Review it before assigning another objective.".into()));
        }
        if switched || is_worktree {
            if !same_goal && run.replaces_goal.is_none() {
                return Err(AttachError::ScopeChanged);
            }
            match existing["status"].as_str() {
                Some("paused" | "usageLimited" | "blocked" | "complete") => {}
                // A restart in the same execution context can reconnect to its
                // active goal. Codex still arbitrates the native thread writer.
                Some("active") if !switched => {}
                Some("active") => return Err(AttachError::WriterBusy),
                Some("budgetLimited") => return Err(AttachError::Blocked("The native goal reached this project's token budget.".into())),
                None if run.replaces_goal.as_ref().is_some_and(|replacement| replacement.clearing) => {},
                _ => return Err(AttachError::ScopeChanged),
            }
        }
        if info.pointer("/thread/status/type").and_then(Value::as_str) == Some("active")
            && !same_goal
        {
            return Err(AttachError::WriterBusy);
        }

        // Full access is an explicit desktop preference for approved execution.
        // Probe and discovery processes never receive this override.
        let mut params = json!({"threadId":thread,"excludeTurns":true});
        if is_worktree || original.is_some() || launch.full_access() {
            params.as_object_mut().unwrap().extend(thread_params(run, launch.full_access()).as_object().unwrap().clone());
        } else if launch.access_mode == "current" {
            params["approvalPolicy"] = json!("on-request");
        }
        let desktop_config;
        let config = if let Some((_, config)) = original {
            config
        } else {
            desktop_config = rpc(server, "config/read", json!({
                "cwd":crate::utils::normalize_windows_namespace_path(&run.worktree.to_string_lossy()), "includeLayers":false
            })).await.map_err(AttachError::Retry)?;
            &desktop_config
        };
        if is_worktree {
            // The destination may configure a stricter sandbox or different
            // MCP servers. Apply repository-only restrictions when requested.
            let destination_config;
            let destination = if original.is_some() {
                destination_config = rpc(server, "config/read", json!({"cwd":params["cwd"],"includeLayers":false}))
                    .await.map_err(AttachError::Retry)?;
                &destination_config
            } else {
                config
            };
            if destination.pointer("/config/sandbox_mode").and_then(Value::as_str) == Some("read-only") {
                return Err(AttachError::ContextDisabled("The Codex profile is configured for read-only access."));
            }
            if !launch.full_access() {
                disable_worktree_mcp(destination, &mut params);
            }
        }
        let preferred = preferred_model(launch, &scope, false)?;
        let rejected = if switched { &[][..] } else { &run.rejected_models[..] };
        let model = apply_eligible_model(server, config, preferred.as_deref(), rejected, run.spec.model_settings.as_ref(), &mut params).await?;
        let expected_effort = requested_effective_effort(&run.spec, &params);
        let response = timeout(Duration::from_secs(120), server.send_request_for_workspace(&run.workspace_id,"thread/resume",params.clone()))
            .await.map_err(|_| AttachError::Retry("The original conversation is still loading.".into()))?
            .map_err(AttachError::Retry)?;
        let mut resumed = native_resume_result(response)?;
        validate_adopted_thread(&run.worktree, thread, &resumed).map_err(AttachError::Blocked)?;
        assert_cwd(&run.worktree, &resumed["cwd"]).map_err(AttachError::Blocked)?;
        if let Some((source, _)) = original {
            assert_cwd(Path::new(source), &resumed["thread"]["path"]).map_err(|_| AttachError::ScopeChanged)?;
        }
        // Codex can return an already-loaded thread with the previous settings.
        // Update the idle thread in place and verify before activating its goal.
        let settings_mismatch = (is_worktree || run.spec.model_settings.is_some())
            && (resumed["model"].as_str() != Some(model.as_str())
                || confirm_requested_effort(&resumed, expected_effort.as_deref()).is_err());
        if settings_mismatch || (launch.full_access() && !matches_execution_settings(&params, &resumed)) {
            if resumed.pointer("/thread/status/type").and_then(Value::as_str) == Some("active") {
                return Err(AttachError::WriterBusy);
            }
            if launch.identity(server, home).await?.owner != scope.owner {
                return Err(AttachError::ScopeChanged);
            }
            check_project_context(launch, &scope, &run.repo)?;
            let mut update = json!({"threadId":thread, "model":model});
            if launch.full_access() {
                update["approvalPolicy"] = json!("never");
                update["sandboxPolicy"] = json!({"type":"dangerFullAccess"});
            }
            if let Some(effort) = params.pointer("/config/model_reasoning_effort") {
                update["effort"] = effort.clone();
            }
            adopted_thread_request(server, "thread/settings/update", update).await?;
            resumed = adopted_thread_request(server, "thread/resume", params.clone()).await?;
            validate_adopted_thread(&run.worktree, thread, &resumed).map_err(AttachError::Blocked)?;
            assert_cwd(&run.worktree, &resumed["cwd"]).map_err(AttachError::Blocked)?;
            if let Some((source, _)) = original {
                assert_cwd(Path::new(source), &resumed["thread"]["path"]).map_err(|_| AttachError::ScopeChanged)?;
            }
        }
        if launch.full_access() && !matches_execution_settings(&params, &resumed) {
            return Err(AttachError::ContextDisabled("Codex did not confirm the requested model, effort or access mode for this workspace."));
        }
        if is_worktree || original.is_some() || launch.full_access() {
            assert_execution_scope(&run.worktree, &resumed, launch.full_access())
                .map_err(|_| AttachError::ContextDisabled("Codex did not confirm the required project sandbox policy for this workspace."))?;
        }
        if is_worktree && !launch.full_access() {
            confirm_mcp_scope(server, thread).await
                .map_err(|_| AttachError::ContextDisabled("Codex did not confirm repository-only MCP access for this workspace."))?;
        }
        if is_worktree || run.spec.model_settings.is_some() {
            confirm_model(&resumed, &model).map_err(AttachError::ModelUnavailable)?;
            confirm_requested_effort(&resumed, expected_effort.as_deref()).map_err(AttachError::ModelUnavailable)?;
        }
        let actual_model = resumed["model"].as_str().ok_or_else(|| AttachError::Blocked("Codex did not report the resumed model.".into()))?;
        if actual_model != model {
            // A loaded native thread can retain its current eligible model.
            let catalog = model_catalog(&server).await.map_err(AttachError::Retry)?;
            if !catalog["data"].as_array().is_some_and(|models| models.iter().any(|row| {
                row["model"].as_str() == Some(actual_model) && row["hidden"].as_bool() != Some(true)
                    && !rejected.iter().any(|name| name == actual_model)
            })) {
                return Err(AttachError::Blocked("The loaded conversation's model is unavailable in this workspace.".into()));
            }
        }
        if launch.identity(server, home).await?.owner != scope.owner {
            return Err(AttachError::ScopeChanged);
        }
        // The native goal is durable and compared by exact objective on restart. A lost
        // acknowledgement can be reconciled by reading it instead of creating another thread.
        let current = rpc(&server, "thread/goal/get", json!({"threadId":thread}))
            .await.map_err(saved_thread_error)?;
        let goal = &current["goal"];
        let same = goal["objective"].as_str() == Some(objective.as_str());
        if run.replaces_goal.is_some() {
            validate_follow_up_goal(run, goal, same, switched)?;
            if !same && resumed.pointer("/thread/status/type").and_then(Value::as_str) == Some("active") {
                return Err(AttachError::WriterBusy);
            }
        } else if !same {
            if switched || is_worktree {
                return Err(AttachError::ScopeChanged);
            }
            if !goal.is_null() && goal["status"] != "complete" {
                return Err(AttachError::Blocked("The conversation's native goal changed during adoption.".into()));
            }
        }
        check_project_context(launch, &scope, &run.repo)?;
        self.publish_usage_session.send_replace(Some(UsageSession {
            run_id: run.id.clone(),
            server: server.clone(),
            login: scope.login.clone(),
            workspace: scope.workspace.clone(),
        }));
        self.save(|record| {
            record.execution_owner = (record.owner.as_ref() != Some(&scope.owner))
                .then_some(scope.owner.clone());
            record.execution_profile = launch.auth_profile;
            if switched { record.rejected_models.clear(); }
            record.model = Some(actual_model.into());
            record.reasoning_effort = resumed["reasoningEffort"].as_str().map(str::to_owned);
            record.phase = RunPhase::Running;
            record.turn_id = None;
            record.next_retry_at = None;
            record.usage_workspaces_checked = false;
            record.detail = "Resumed the original Codex conversation. Activating its persistent goal.".into();
        }).map_err(AttachError::Blocked)?;
        if run.replaces_goal.is_none() { self.goal_attached = true; }
        if !same {
            let budget = (run.spec.token_budget != 0).then_some(run.spec.token_budget);
            if run.replaces_goal.is_some() && !goal.is_null() {
                self.save(|record| {
                    if let Some(replacement) = record.replaces_goal.as_mut() { replacement.clearing = true; }
                }).map_err(AttachError::Blocked)?;
                let cleared = rpc(&server, "thread/goal/clear", json!({
                    "threadId":thread, "origin":"user"
                })).await.map_err(saved_thread_error)?;
                if cleared["cleared"] != true {
                    return Err(AttachError::Retry("Codex did not confirm removal of the completed native goal.".into()));
                }
                if launch.identity(server, home).await?.owner != scope.owner {
                    return Err(AttachError::ScopeChanged);
                }
                let after = rpc(&server, "thread/goal/get", json!({"threadId":thread}))
                    .await.map_err(saved_thread_error)?;
                if !after["goal"].is_null() {
                    return Err(AttachError::Blocked("Another native goal appeared during the follow-up. The conversation was kept.".into()));
                }
            }
            let result = rpc(&server, "thread/goal/set", json!({
                "threadId":thread, "origin":"user", "objective":objective,
                "status":"active", "tokenBudget":budget
            })).await.map_err(saved_thread_error)?;
            if result.pointer("/goal/objective").and_then(Value::as_str) != Some(objective.as_str()) {
                return Err(AttachError::Blocked("Codex did not acknowledge the adopted goal.".into()));
            }
        } else if matches!(goal["status"].as_str(), Some("paused" | "blocked" | "usageLimited")) {
            goal_status(&server, thread, "active", "user").await.map_err(AttachError::Retry)?;
        }
        self.goal_attached = true;
        let usage_record = context_use(
            run,
            &scope,
            launch.auth_profile,
            Some(thread.into()),
            actual_model,
            switched,
        );
        self.save(|record| {
            record.replaces_goal = None;
            record.record_context_use(usage_record);
            record.detail = "Codex is pursuing the persistent objective in the original conversation.".into();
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
        let scope = if run.spec.existing_thread_id.is_some()
            || run.execution_owner.is_some()
            || (run.turn_id.is_none() && run.owner.is_some())
        {
            let mut launch = self.launch.clone();
            launch.auth_profile = run.execution_profile;
            let home = launch.home()?;
            let scope = match launch.identity(&server, &home).await {
                Ok(scope) => scope,
                Err(AttachError::Retry(error)) if is_identity_timeout(&error) => {
                    if run.detail != error {
                        self.store.diagnostic("identity_check_delayed", Some("Codex identity request timed out"), Some(&run));
                        self.save(|record| record.detail = error)?;
                    }
                    return Ok(());
                }
                Err(error) => return Err(error.message()),
            };
            if run.execution_owner() != Some(scope.owner.as_str()) {
                self.wait_for_context("Waiting for the original authorized Codex workspace.").await;
                return Ok(());
            }
            if let Err(error) = check_project_context(&launch, &scope, &run.repo) {
                self.wait_for_context(&error.message()).await;
                return Ok(());
            }
            Some(scope)
        } else {
            None
        };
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
            Some("active") if run.turn_id.is_none() => {
                // A finished turn can reach its allowance without returning a
                // structured quota error or changing the native goal status.
                if let Some(scope) = scope {
                    if let Ok(Some(usage)) = scoped_usage(&server, &scope).await {
                        if usage["ordinaryUsageAllowed"].as_bool() == Some(false) {
                            let mut launch = self.launch.clone();
                            launch.auth_profile = run.execution_profile;
                            let home = launch.home()?;
                            match pause_exhausted_saved_goal(&server, &run, &launch, &home, thread, &scope).await {
                                Ok(true) => {
                                    self.store.diagnostic("usage_confirmed", Some("allowance exhausted after turn completion"), Some(&run));
                                    self.save_usage_wait(Some(&usage))?;
                                    self.disconnect().await;
                                }
                                Ok(false) | Err(AttachError::WriterBusy) => {}
                                Err(error) => return Err(error.message()),
                            }
                        }
                    }
                }
            }
            Some("active") => self.check_turn_model(),
            Some("complete") if run.turn_id.is_none() => {
                let info = rpc(
                    &server,
                    "thread/read",
                    json!({"threadId": thread, "includeTurns": false}),
                )
                .await?;
                if info.pointer("/thread/status/type").and_then(Value::as_str) == Some("active")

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
            Some("usageLimited") => self.refresh_usage_wait().await?,
            Some("budgetLimited") => {
                self.block("The native goal reached this project's token budget.".into())
                    .await
            }
            Some("paused") => self.recover_paused_goal().await,
            Some("blocked") => {
                let still_active = if run.turn_id.is_some() {
                    let info = rpc(
                        &server,
                        "thread/read",
                        json!({"threadId": thread, "includeTurns": false}),
                    )
                    .await?;
                    info.pointer("/thread/status/type").and_then(Value::as_str) == Some("active")
                } else {
                    false
                };
                if still_active {
                    self.save(|run| {
                        run.detail = "Codex marked the goal blocked and is still finishing its explanation. Waiting without interrupting the turn.".into();
                    })?;
                } else {
                    if run.turn_id.is_some() {
                        self.save(|run| run.turn_id = None)?;
                    }
                    self.block("Codex marked the native goal blocked. This was not a usage-limit event. Its complete explanation is preserved in the original conversation; review that explanation and resume the same goal when the blocker is addressed.".into()).await;
                }
            }
            Some(status) => {
                self.block(format!(
                    "Codex returned unrecognized native goal status '{status}'. This was not classified as a usage-limit event. The original conversation and checkpoint are preserved for review."
                )).await
            }
            None => {
                self.block("Codex returned no native goal status. This was not classified as a usage-limit event. The original conversation and checkpoint are preserved for review.".into()).await
            }
        }
        Ok(())
    }

    async fn recover_paused_goal(&mut self) {
        // The native goal may become paused before turn/completed delivers its
        // structured quota error. Keep controller intent authoritative and
        // reconnect through the normal attach path to check authorized
        // workspaces and retain the original thread ID.
        let detail = "Codex paused the goal. Rechecking authorized accounts and workspaces for the same conversation.";
        self.retry(detail.into()).await;
    }

    fn check_turn_model(&mut self) {
        if self.turn_model_check.is_some() {
            return;
        }
        let Some(run) = self.run.as_ref().filter(|run| run.spec.model_settings.is_some()) else {
            return;
        };
        let (Some(thread), Some(id), Some(server)) =
            (run.thread_id.clone(), run.turn_id.clone(), self.server.clone())
        else {
            return;
        };
        let events = self.events.clone();
        let connection = self.connection;
        self.turn_model_check = Some(tokio::spawn(async move {
            let result = timeout(RPC_TIMEOUT, server.request_result("thread/read", json!({
                "threadId": thread, "includeTurns": false,
            }))).await.ok();
            let _ = events.send((connection, Notice::TurnModel { id, result })).await;
        }));
    }

    fn cancel_turn_model_check(&mut self) {
        if let Some(check) = self.turn_model_check.take() {
            check.abort();
        }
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
            Notice::TurnStarted { thread, id } if run.thread_id.as_deref() == Some(thread.as_str()) => {
                self.cancel_turn_model_check();
                self.save(|run| {
                    run.turn_id = Some(id);
                    run.retries = 0;
                    run.detail = "Codex started a goal turn.".into();
                })?;
                self.check_turn_model();
            }
            Notice::TurnModel { id, result } if run.turn_id.as_deref() == Some(id.as_str()) => {
                let Some(read) = result else {
                    // A delayed metadata read does not prove that the model
                    // changed. Keep reading lifecycle events while the next
                    // successful goal heartbeat schedules another check.
                    let show_delay = run.detail != TURN_MODEL_CHECK_DELAYED;
                    self.store.diagnostic("model_check_delayed", Some("thread/read timeout"), Some(run));
                    self.cancel_turn_model_check();
                    if show_delay {
                        self.save(|run| run.detail = TURN_MODEL_CHECK_DELAYED.into())?;
                    }
                    return Ok(());
                };
                let read = read?;
                let current = &read["thread"];
                if current["id"].as_str() != run.thread_id.as_deref()
                    || current["model"].as_str() != run.model.as_deref()
                    || current["reasoningEffort"].as_str() != run.reasoning_effort.as_deref()
                {
                    self.save(|run| {
                        run.model = None;
                        run.reasoning_effort = None;
                    })?;
                    return Err("The active conversation no longer confirms the selected model and reasoning effort. Resume to reapply the objective preferences.".into());
                }
                if run.detail == TURN_MODEL_CHECK_DELAYED {
                    self.save(|run| run.detail = "Codex is working toward the objective.".into())?;
                }
            }
            Notice::TurnEnded { thread, id, status, quota, model_unavailable }
                if run.thread_id.as_deref() == Some(thread.as_str())
                    && run.turn_id.as_deref().is_none_or(|active| active == id) => {
                self.cancel_turn_model_check();
                self.save(|run| run.turn_id = None)?;
                if quota {
                    self.refresh_usage_wait().await?;
                } else if model_unavailable {
                    if self.run()?.spec.model_settings.as_ref().is_some_and(|s| s.require_selection() && s.model.is_some()) {
                        self.block("The workspace rejected the required model. Resume when that selection is available.".into()).await;
                    } else if let Some(model) = self.run()?.model.clone() {
                        self.save(|run| run.rejected_models.push(model))?;
                        self.retry("The workspace rejected the selected model. Checking for an eligible alternative.".into()).await;
                    } else {
                        self.block("The workspace rejected the selected Codex model.".into()).await;
                    }
                } else if status == "failed" {
                    self.retry("The Codex turn failed.".into()).await;
                } else if status == "interrupted" {
                    self.retry("The Codex turn was interrupted. Reconnecting to its saved conversation.".into()).await;
                }
            }
            Notice::Activity(detail) => {
                let mut status = run.clone();
                status.detail = detail.into();
                self.publish.send_replace(Some(status));
            }
            Notice::AccountChanged => {
                let owner = run.execution_owner().map(str::to_owned);
                let mut launch = self.launch.clone();
                launch.auth_profile = run.execution_profile;
                let home = launch.home()?;
                let server = self.server.clone().ok_or("Codex session closed.")?;
                let result = async {
                    let scope = launch.identity(&server, &home).await?;
                    let usage = scoped_usage(&server, &scope).await.map_err(AttachError::Retry)?;
                    Ok::<_, AttachError>((scope.owner, usage))
                }.await;
                match result {
                    Ok((current, usage)) if owner.as_ref() == Some(&current) => {
                        if !usage.as_ref().is_some_and(usage_allowed) {
                            self.wait_for_usage(usage.as_ref()).await?;
                        }
                    }
                    Err(AttachError::AuthenticationRequired) => self.wait_for_context("Waiting for the approved Codex profile to sign in again.").await,
                    Err(AttachError::Retry(error)) => {
                        self.disconnect().await;
                        self.retry(error).await;
                    }
                    _ => self.wait_for_context("Waiting for the original authorized Codex profile and workspace.").await,
                }
            }
            Notice::ToolApproval if self.borrowed_events.is_some() => {
                self.save(|record| record.detail = "Waiting for a tool decision in the controller. The turn is still open.".into())?;
            }
            Notice::Interaction | Notice::ToolApproval => self.block("Execution blocked. Codex requested an approval or input. Review the thread and worktree before continuing.".into()).await,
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
        let budget = run.spec.token_budget.saturating_sub(run.tokens_used);
        let adopted = run.spec.existing_thread_id.is_some();
        let same_failure = run.evidence.as_ref().is_some_and(|previous| {
            previous.exit_code == evidence.exit_code && previous.fingerprint == evidence.fingerprint
        });
        self.save(|run| {
            run.evidence = Some(evidence);
            if adopted && !same_failure { run.repairs = 0; }
        })?;
        if (!adopted && run.repairs >= MAX_REPAIRS) || (adopted && same_failure && run.repairs >= 3)
            || (run.spec.token_budget != 0 && budget < 1_000) {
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
            run.repairs = run.repairs.saturating_add(1);
            run.pending = (!adopted).then(|| "repairGoal".into());
            run.phase = RunPhase::Running;
            run.detail =
                format!("Verification exited with code {exit}. Codex will correct the failure.");
        })?;
        rpc(&server, "thread/goal/set", json!({
            "threadId": run.thread_id, "origin": "user", "status": "active",
            "objective": repair_goal(&run, exit),
        })).await?;
        self.save(|run| run.pending = None)
    }

    async fn retry(&mut self, detail: String) {
        let reason = match detail.as_str() {
            THREAD_METADATA_TIMEOUT => "thread/read timeout",
            "thread/goal/get did not respond." => "thread/goal/get timeout",
            "account/read did not respond." => "account/read timeout",
            "The Codex child process exited." => "Codex process exited",
            _ => "Codex request or turn needs recovery",
        };
        let fresh_session = self.recover_stalled_shared_session(&detail).await;
        self.quiesce().await;
        let Ok(run) = self.run() else { return };
        if run.pending.is_some() {
            self.block(detail).await;
            return;
        }
        let result = self.save(|run| {
            run.retries = run.retries.saturating_add(1).min(MAX_RETRIES);
            let jitter = i64::from(uuid::Uuid::new_v4().as_bytes()[0] % 5);
            let delay = if fresh_session { 1 } else { (10 << (run.retries - 1)) + jitter };
            run.next_retry_at = Some(now() + delay);
            run.phase = RunPhase::Reconnecting;
            run.detail = if fresh_session {
                run.turn_id = None;
                "The controller restarted its stalled Codex session and will reopen the original conversation.".into()
            } else {
                detail
            };
        });
        if let Err(error) = result {
            self.block(error).await;
        } else {
            self.store.diagnostic("retry_scheduled", Some(reason), self.run.as_ref());
        }
    }

    async fn recover_stalled_shared_session(&self, detail: &str) -> bool {
        let (Some(server), Ok(run)) = (&self.server, self.run()) else {
            return false;
        };
        let Some(thread) = run.thread_id.as_deref() else {
            return false;
        };
        if self.borrowed_events.is_none() || run.pending.is_some() || run.retries < 2
            || detail != THREAD_METADATA_TIMEOUT || run.detail != THREAD_METADATA_TIMEOUT
        {
            return false;
        }
        let mut launch = self.launch.clone();
        launch.auth_profile = None;
        let Ok(home) = launch.home() else { return false };
        let Ok(scope) = launch.identity(server, &home).await else { return false };
        if run.execution_owner() != Some(scope.owner.as_str())
            || check_project_context(&launch, &scope, &run.repo).is_err()
        {
            self.store.diagnostic("session_retained", Some("execution context did not match"), Some(run));
            return false;
        }
        let Ok(turns) = rpc(server, "thread/turns/list", json!({
            "threadId": thread, "limit": 1, "sortDirection": "desc", "itemsView": "summary",
        })).await else {
            self.store.diagnostic("session_retained", Some("latest native turn could not be verified"), Some(run));
            return false;
        };
        let Ok(loaded) = rpc(server, "thread/loaded/list", json!({"limit": 2})).await else {
            self.store.diagnostic("session_retained", Some("loaded conversations could not be verified"), Some(run));
            return false;
        };
        // This is the controller's own app-server. Only recycle it if the
        // exact objective is its sole loaded thread and the latest turn ended.
        if !can_recycle_shared_session(thread, &turns, &loaded) {
            self.store.diagnostic("session_retained", Some("the objective was active or was not confirmed to be the only loaded conversation"), Some(run));
            return false;
        }
        server.close_owned().await;
        self.store.diagnostic("session_restarted", Some("repeated thread/read timeout with no active turn"), Some(run));
        true
    }

    async fn refresh_usage_wait(&mut self) -> Result<(), String> {
        let usage = if let (Some(server), Ok(run)) = (&self.server, self.run()) {
            let mut launch = self.launch.clone();
            launch.auth_profile = run.execution_profile.or(run.auth_profile);
            if let Ok(home) = launch.home() {
                if let Ok(scope) = launch.identity(server, &home).await {
                    if run.execution_owner() == Some(scope.owner.as_str()) {
                        scoped_usage(server, &scope).await.ok().flatten()
                    } else { None }
                } else { None }
            } else { None }
        } else { None };
        self.wait_for_usage(usage.as_ref()).await
    }

    async fn wait_for_usage(&mut self, usage: Option<&Value>) -> Result<(), String> {
        self.save_usage_wait(usage)?;
        self.quiesce().await;
        Ok(())
    }

    fn save_usage_wait(&mut self, usage: Option<&Value>) -> Result<(), String> {
        let retry = next_usage_check(usage, now());
        self.save(|run| {
            run.phase = RunPhase::WaitingForUsage;
            run.next_retry_at = Some(retry);
            run.usage_workspaces_checked = false;
            run.detail = if run.thread_id.is_some() {
                "Checking authorized Codex workspaces for the original conversation."
            } else {
                "Waiting for confirmed usage capacity in the same Codex workspace."
            }.into();
        })
    }

    async fn wait_for_context(&mut self, detail: &str) {
        // The app-server may already be using a different account.
        self.disconnect().await;
        if let Err(error) = self.save(|run| {
            run.phase = RunPhase::WaitingForAuthentication;
            run.next_retry_at = Some(now() + UNKNOWN_USAGE_RECHECK_SECONDS);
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
            if !self.goal_attached {
                self.disconnect().await;
                return;
            }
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
        self.cancel_turn_model_check();
        self.publish_usage_session.send_replace(None);
        if let Some(verification) = self.verification.take() {
            verification.abort();
        }
        if let Some(task) = self.borrowed_events.take() {
            task.abort();
            if self.goal_attached {
                if let (Some(server), Ok(run)) = (&self.server, self.run()) {
                    let _ = rpc(server, "thread/unsubscribe", json!({"threadId": run.thread_id})).await;
                }
            }
            self.server.take();
        } else if let Some(server) = self.server.take() {
            server.close_owned().await;
        }
        self.goal_attached = false;
        self.connection = self.connection.wrapping_add(1);
    }
}

fn can_recycle_shared_session(thread: &str, turns: &Value, loaded: &Value) -> bool {
    let only_objective = loaded.get("nextCursor").is_some_and(Value::is_null)
        && loaded["data"].as_array().is_some_and(|ids| {
            ids.len() == 1 && ids[0].as_str() == Some(thread)
        });
    let turn = &turns["data"][0];
    let turn = turn.get("turn").unwrap_or(turn);
    only_objective
        && turn["id"].as_str().is_some_and(|id| !id.is_empty())
        && matches!(turn["status"].as_str(), Some("completed" | "interrupted" | "failed"))
}

fn is_tool_approval(message: &Value) -> bool {
    let params = &message["params"];
    let meta = &params["_meta"];
    let schema = &params["requestedSchema"];
    (message["id"].is_number() || message["id"].is_string())
        && params["mode"] == "form" && params["serverName"].is_string() && params["threadId"].is_string()
        && meta["codex_approval_kind"] == "mcp_tool_call" && meta["tool_name"].is_string()
        && meta["codex_requires_user_input"] != true
        && schema["type"] == "object" && schema["properties"].as_object().is_some_and(|fields| fields.is_empty())
}

enum AdoptedProfile {
    Attached,
    Selected(WorkspaceIdentity),
    Wait(i64),
}

pub(crate) enum AttachError {
    Blocked(String),
    ModelUnavailable(String),
    Retry(String),
    ScopeChanged,
    WriterBusy,
    ConversationLocked,
    WorkspaceCheck(String),
    AuthenticationRequired,
    ContextDisabled(&'static str),
}

impl AttachError {
    fn summary(&self) -> &str {
        match self {
            Self::Blocked(message) | Self::ModelUnavailable(message) | Self::Retry(message)
            | Self::WorkspaceCheck(message) => message,
            Self::ContextDisabled(message) => message,
            Self::WriterBusy => "Codex is busy",
            Self::ConversationLocked => "Conversation open elsewhere",
            Self::ScopeChanged => "Codex could not confirm access to this conversation or workspace",
            Self::AuthenticationRequired => "Sign-in required",
        }
    }

    pub(crate) fn message(self) -> String {
        match self {
            Self::Blocked(message) | Self::ModelUnavailable(message) | Self::Retry(message) | Self::WorkspaceCheck(message) => message,
            Self::ContextDisabled(message) => message.into(),
            Self::WriterBusy => "The conversation has another active writer.".into(),
            Self::ConversationLocked => "Another Codex session has this conversation open for writing. Close the conversation in that session and check again. If it stays locked, finish any active work and quit that Codex app.".into(),
            Self::ScopeChanged => "The authenticated Codex workspace changed.".into(),
            Self::AuthenticationRequired => "Sign in to the authorized Codex workspace.".into(),
        }
    }
}

fn can_continue_profile_failover(error: &AttachError) -> bool {
    matches!(
        error,
        AttachError::ContextDisabled(_)
            | AttachError::AuthenticationRequired
            | AttachError::ScopeChanged
            | AttachError::WriterBusy
            | AttachError::ModelUnavailable(_)
    )
}

fn repair_goal(run: &RunRecord, exit: i64) -> String {
    format!("{}\n\nIndependent verification exited with code {exit}. Reproduce the failure, correct it and recheck the same acceptance criteria.", run.spec.goal())
}

fn saved_goal_objective(run: &RunRecord) -> String {
    run.evidence.as_ref().filter(|evidence| evidence.exit_code != 0)
        .map_or_else(|| run.spec.goal(), |evidence| repair_goal(run, evidence.exit_code))
}

// A lost completion or pause acknowledgement can leave an exhausted goal
// marked active. Confirm the original idle conversation and goal before
// pausing it. The workspace switch still checks all loaded conversations.
async fn pause_exhausted_saved_goal(
    server: &WorkspaceSession,
    run: &RunRecord,
    launch: &Launch,
    home: &Path,
    thread: &str,
    scope: &WorkspaceIdentity,
) -> Result<bool, AttachError> {
    let result = adopted_thread_request(server, "thread/goal/get", json!({"threadId":thread})).await?;
    let goal = &result["goal"];
    if goal["status"] != "active" || goal["objective"].as_str() != Some(saved_goal_objective(run).as_str()) {
        return Ok(false);
    }
    let info = adopted_thread_request(server, "thread/read", json!({"threadId":thread,"includeTurns":false})).await?;
    validate_adopted_thread(&run.worktree, thread, &info).map_err(AttachError::Blocked)?;
    if !matches!(info.pointer("/thread/status/type").and_then(Value::as_str), Some("idle" | "notLoaded" | "systemError")) {
        return Err(AttachError::WriterBusy);
    }
    if launch.identity(server, home).await?.owner != scope.owner {
        return Err(AttachError::ScopeChanged);
    }
    check_project_context(launch, scope, &run.repo)?;
    goal_status(server, thread, "paused", "automatic").await.map_err(AttachError::WorkspaceCheck)?;
    Ok(true)
}

fn validate_follow_up_goal(run: &RunRecord, goal: &Value, same_goal: bool, switched: bool) -> Result<(), AttachError> {
    if same_goal {
        // Codex already accepted the follow-up before the last checkpoint write.
        return Ok(());
    }
    let Some(replacement) = &run.replaces_goal else { return Err(AttachError::ScopeChanged) };
    if replacement.clearing && goal.is_null() {
        // A missing goal is enough to recover a prior clear only in the
        // execution scope that recorded the operation.
        return if switched { Err(AttachError::ScopeChanged) } else { Ok(()) };
    }
    // Both native reads, resumption and the mutation itself still require
    // access to the exact thread under the permitted destination workspace.
    // A changed but readable previous goal must match the saved checkpoint.
    if !replacement.matches_previous(goal) {
        return Err(AttachError::Blocked("The previous native goal changed or is still running. The conversation was kept.".into()));
    }
    Ok(())
}

pub(crate) fn validate_adopted_thread(repo: &Path, id: &str, response: &Value) -> Result<(), String> {
    let thread = &response["thread"];
    if thread["id"].as_str() != Some(id)
        || thread["ephemeral"].as_bool() != Some(false)
        || thread["modelProvider"].as_str() != Some("openai")
    {
        return Err("Codex did not resolve the selected persistent OpenAI conversation.".into());
    }
    assert_cwd(repo, &thread["cwd"])
}

async fn adopted_thread_request(server: &WorkspaceSession, method: &str, params: Value) -> Result<Value, AttachError> {
    let response = timeout(RPC_TIMEOUT, server.send_request(method, params)).await
        .map_err(|_| AttachError::Retry(format!("{method} did not respond.")))?
        .map_err(AttachError::Retry)?;
    native_resume_result(response)
}

fn native_resume_result(response: Value) -> Result<Value, AttachError> {
    if let Some(error) = response.get("error") {
        let message = error["message"].as_str().unwrap_or_default();
        if message.contains("already has an active writer") {
            return Err(AttachError::ConversationLocked);
        }
        if message.contains("different ChatGPT account or workspace") {
            return Err(AttachError::ScopeChanged);
        }
        let code = error["code"].as_i64().unwrap_or_default();
        let error_type = error.pointer("/data/type").and_then(Value::as_str);
        let reason = error.pointer("/data/reason").and_then(Value::as_str);
        let detail = rpc_error_detail(message);

        // A provider mismatch is specific to the current account/workspace. Let
        // the saved-conversation scheduler try other already-authorized contexts
        // instead of retrying the same rejected request forever.
        if matches!(error_type, Some("modelProviderMismatch" | "modelProviderNotConfigured")) {
            let explanation = if detail.is_empty() {
                "Codex requires the conversation's saved model provider.".into()
            } else {
                detail
            };
            return Err(AttachError::ModelUnavailable(format!(
                "Codex could not resume the original conversation in this workspace (RPC code {code}, {}): {explanation} The existing scheduler checks other authorized workspaces before reporting a block; the conversation and project checkpoint are preserved.",
                error_type.unwrap_or("unknown provider error")
            )));
        }
        if reason == Some("serverShuttingDown") {
            return Err(AttachError::Retry(format!(
                "Codex is shutting down and rejected the resume request. Reconnecting to the original conversation.{}",
                if detail.is_empty() { String::new() } else { format!(" {detail}") }
            )));
        }
        if code == -32600 {
            // JSON-RPC invalid-request responses can depend on the active
            // workspace's provider configuration. Give the existing saved-run
            // failover one pass over authorized contexts, then block with the
            // original diagnostic instead of scheduling an endless retry.
            return Err(AttachError::ModelUnavailable(format!(
                "Codex rejected the original conversation resume request (RPC code -32600){}{}. The saved conversation, objective and project files are preserved. The scheduler checks other authorized workspaces before reporting this error.",
                error_type.map_or_else(String::new, |kind| format!(", {kind}")),
                if detail.is_empty() { String::new() } else { format!(": {detail}") }
            )));
        }
        return Err(AttachError::Retry(format!(
            "Native conversation resume failed (RPC code {code}){}.{}",
            error_type.map_or_else(String::new, |kind| format!(", {kind}")),
            if detail.is_empty() { String::new() } else { format!(" {detail}") }
        )));
    }
    response.get("result").cloned().ok_or_else(|| AttachError::Retry("Codex returned no native conversation.".into()))
}

fn rpc_error_detail(message: &str) -> String {
    let detail: String = message
        .chars()
        .map(|character| if character.is_control() { ' ' } else { character })
        .take(400)
        .collect();
    detail.trim().to_owned()
}

pub(crate) fn usage_allowed(usage: &Value) -> bool {
    usage["ordinaryUsageAllowed"].as_bool() == Some(true)
}

pub(super) fn next_usage_check(usage: Option<&Value>, at: i64) -> i64 {
    let limit = usage.and_then(|report| {
        report.get("rateLimits").filter(|limit| limit.is_object())
            .or_else(|| report.pointer("/rateLimitsByLimitId/codex"))
    });
    let reset = limit.and_then(|limit| {
        ["primary", "secondary"].into_iter()
            .filter_map(|key| limit.get(key))
            .filter(|window| window["usedPercent"].as_f64().is_some_and(|percent| percent >= 100.0))
            .filter_map(|window| window["resetsAt"].as_i64())
            .filter(|reset| *reset > at)
            .max()
    });
    reset.unwrap_or(at + UNKNOWN_USAGE_RECHECK_SECONDS)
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

fn is_identity_timeout(error: &str) -> bool {
    matches!(error, "account/read did not respond." | "accountSession/list did not respond.")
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
    settings: Option<&ObjectiveModelSettings>,
    params: &mut Value,
) -> Result<String, AttachError> {
    let catalog = model_catalog(server).await.map_err(AttachError::Retry)?;
    let (name, effort) = resolve_model_settings(&catalog, config, preferred, rejected, settings)
        .map_err(AttachError::ModelUnavailable)?;
    params["model"] = json!(name);
    if let Some(effort) = effort {
        params["config"]["model_reasoning_effort"] = json!(effort);
    }
    Ok(name)
}

fn effort_supported(model: &Value, effort: &str) -> bool {
    model["defaultReasoningEffort"].as_str() == Some(effort)
        || model["supportedReasoningEfforts"].as_array().into_iter().flatten()
            .any(|option| option["reasoningEffort"].as_str() == Some(effort))
}

fn resolve_model_settings(
    catalog: &Value,
    config: &Value,
    preferred: Option<&str>,
    rejected: &[String],
    settings: Option<&ObjectiveModelSettings>,
) -> Result<(String, Option<String>), String> {
    let strict = settings.is_some_and(ObjectiveModelSettings::require_selection);
    let requested = settings.and_then(|settings| settings.model.as_deref());
    let configured = config.pointer("/config/model").and_then(Value::as_str);
    // Prefer the project's explicit eligible model, otherwise retain the existing
    // account/workspace -> config -> catalog default ordering.
    let requested_row = requested.and_then(|name| {
        eligible_model(catalog, Some(name), None, rejected, None)
            .filter(|row| row["model"].as_str() == Some(name))
    });
    if strict && requested.is_some() && requested_row.is_none() {
        return Err("The required model is unavailable in this workspace. Resume when it is available.".into());
    }
    let requested_effort = settings.and_then(|settings| settings.reasoning_effort.as_deref());
    // Effort alone can be selected from the union of supported levels. Prefer
    // models that support it before considering a different effort.
    let model = requested_row.or_else(|| eligible_model(catalog, preferred, configured, rejected, requested_effort))
        .or_else(|| eligible_model(catalog, preferred, configured, rejected, None))
        .ok_or("Codex did not list an eligible model for this workspace. Check the workspace and model configuration.")?;
    let name = model["model"].as_str().expect("eligible model requires a name");
    if let Some(effort) = requested_effort {
        if effort_supported(model, effort) {
            return Ok((name.into(), Some(effort.into())));
        }
        if strict {
            return Err("The required reasoning effort is unavailable for the selected model. Resume when it is available.".into());
        }
    }
    let configured_effort = config.pointer("/config/model_reasoning_effort").and_then(Value::as_str);
    let effort = configured_effort.filter(|effort| effort_supported(model, effort))
        .or_else(|| model["defaultReasoningEffort"].as_str()).map(str::to_owned);
    if requested_effort.is_some() && effort.is_none() {
        return Err("Codex did not report a supported alternative reasoning effort for this model.".into());
    }
    Ok((name.into(), effort))
}

fn requested_effective_effort(spec: &RunSpec, params: &Value) -> Option<String> {
    spec.model_settings.as_ref()
        .and_then(|_| params.pointer("/config/model_reasoning_effort").and_then(Value::as_str))
        .map(str::to_owned)
}

fn confirm_requested_effort(result: &Value, expected: Option<&str>) -> Result<(), String> {
    if expected.is_some_and(|effort| result["reasoningEffort"].as_str() != Some(effort)) {
        return Err("Codex did not confirm the requested effective reasoning effort.".into());
    }
    Ok(())
}

fn eligible_model<'a>(
    catalog: &'a Value,
    preferred: Option<&str>,
    configured: Option<&str>,
    rejected: &[String],
    effort: Option<&str>,
) -> Option<&'a Value> {
    catalog["data"]
        .as_array()?
        .iter()
        .filter_map(|row| {
            let name = row["model"].as_str().filter(|name| !name.is_empty())?;
            if effort.is_some_and(|level| !effort_supported(row, level))
                || rejected.iter().any(|rejected| rejected == name)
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
) -> Result<(String, Option<i64>), AttachError> {
    let identity = identity(server, home, profile).await?;
    let usage = scoped_usage(server, &identity)
        .await
        .map_err(|error| {
            if requires_sign_in(&error) {
                AttachError::AuthenticationRequired
            } else {
                AttachError::Retry(error)
            }
        })?;
    let retry = (!usage.as_ref().is_some_and(usage_allowed))
        .then(|| next_usage_check(usage.as_ref(), now()));
    Ok((identity.owner, retry))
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
            AttachError::Blocked(s) | AttachError::ModelUnavailable(s) | AttachError::Retry(s) | AttachError::WorkspaceCheck(s) => s,
            AttachError::ContextDisabled(reason) => reason.into(),
            error @ (AttachError::WriterBusy | AttachError::ConversationLocked) => error.message(),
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
    pub workspace_name: String,
    pub email: Option<String>,
}

pub(crate) async fn scoped_usage(server: &WorkspaceSession, scope: &WorkspaceIdentity) -> Result<Option<Value>, String> {
    let usage = timeout(Duration::from_secs(30), super::codex_core::verified_rate_limits(server, Some((&scope.login, &scope.workspace)), false))
        .await.map_err(|_| "Usage refresh did not respond.")??;
    let result = usage.get("result").cloned().unwrap_or(usage);
    Ok((result["accountId"].as_str() == Some(&scope.workspace)).then_some(result))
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
    let mut params = json!({"modelProvider":"openai", "includeHidden":false});
    let mut seen = std::collections::HashSet::new();
    let mut data = Vec::new();
    loop {
        let page = rpc(server, "model/list", params.clone()).await?;
        let rows = page["data"].as_array().ok_or("Codex returned an invalid model catalog.")?;
        data.extend(rows.iter().cloned());
        let Some(cursor) = page["nextCursor"].as_str().filter(|s| !s.is_empty()) else {
            return Ok(json!({"data":data}));
        };
        if !seen.insert(cursor.to_owned()) {
            return Err("Codex repeated a model catalog page.".into());
        }
        params["cursor"] = json!(cursor);
    }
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
    read_identity(server, home, profile, false, false).await
}

async fn read_identity(
    server: &WorkspaceSession,
    home: &Path,
    profile: Option<&str>,
    isolated: bool,
    refresh_token: bool,
) -> Result<WorkspaceIdentity, AttachError> {
    let account = rpc(server, "account/read", json!({"refreshToken": refresh_token}))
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
        .map_err(|error| if requires_sign_in(&error) {
            AttachError::AuthenticationRequired
        } else if is_identity_timeout(&error) {
            AttachError::Retry(error)
        } else {
            AttachError::Blocked(error)
        })?;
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
    let owner = workspace_owner(owner_login, &session["userId"], workspace, home, profile);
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
        |email| format!("{workspace_name} Â· {email}"),
    );
    Ok(WorkspaceIdentity {
        owner,
        label,
        login: active.into(),
        user: user.into(),
        workspace: workspace.into(),
        workspace_name: workspace_name.into(),
        email: email.map(str::to_owned),
    })
}

fn workspace_owner(login: &str, user: &Value, workspace: &str, home: &Path, profile: Option<&str>) -> String {
    format!("{:x}", Sha256::digest(json!([login, user, workspace, home, profile, "openai"]).to_string().as_bytes()))
}

pub(crate) fn workspace_eligible(workspace: &Value) -> bool {
    workspace["canAccessWithSession"].as_bool() == Some(true)
        && workspace["isDeactivated"].as_bool() != Some(true)
}

// Keep app-server messages out of checkpoints. Only an authentication failure
// warrants a forced refresh. A login in progress or a policy rejection must
// leave that profile alone and allow other authorized profiles to be checked.
async fn live_memberships(server: &WorkspaceSession) -> Result<Value, AttachError> {
    let response = timeout(RPC_TIMEOUT, server.send_request(
        "accountSession/list", json!({"refreshWorkspaceMetadata":true}),
    )).await.map_err(|_| AttachError::Retry("Workspace discovery timed out.".into()))?
        .map_err(AttachError::Retry)?;
    if let Some(error) = response.get("error") {
        let message = error["message"].as_str().unwrap_or_default();
        if message == "This account needs to sign in again" || requires_sign_in(message) {
            return Err(AttachError::AuthenticationRequired);
        }
        if error["code"] == -32600 {
            return Err(AttachError::ContextDisabled("Codex declined workspace discovery for this profile. Waiting to retry."));
        }
        return Err(AttachError::Retry("Codex could not refresh workspace membership.".into()));
    }
    response.get("result").cloned().ok_or_else(|| AttachError::Retry("Codex returned no workspace list.".into()))
}

fn saved_workspace_candidates(
    run: &RunRecord,
    launch: &Launch,
    home: &Path,
    active: &WorkspaceIdentity,
    list: &Value,
    probe_only: bool,
) -> Result<Vec<String>, AttachError> {
    if list["activeSessionId"].as_str() != Some(active.login.as_str()) {
        return Err(AttachError::ScopeChanged);
    }
    let row = list["sessions"].as_array().into_iter().flatten()
        .find(|row| row["sessionId"].as_str() == Some(active.login.as_str())
            && row["selectedWorkspaceAccountId"].as_str() == Some(active.workspace.as_str()))
        .ok_or(AttachError::ScopeChanged)?;
    let memberships = row["workspaces"].as_array().into_iter().flatten();
    let same_login = run.execution_owner() == Some(active.owner.as_str())
        || (row["userId"].as_str() == Some(active.user.as_str()) && memberships.clone()
            .filter_map(|workspace| workspace["accountId"].as_str())
            .any(|id| {
                let owner_login = if launch.auth_profile.is_some() { &active.user } else { &active.login };
                let owner = workspace_owner(owner_login, &row["userId"], id, home, launch.args.as_deref());
                run.owner.as_deref() == Some(owner.as_str())
                    || run.execution_owner() == Some(owner.as_str())
            }));
    let preferences = launch.preferences.as_deref()
        .map(super::controller_store::read_preferences).transpose().map_err(AttachError::Blocked)?;
    // A changed login must be positively identified, known to the controller
    // and enabled for this *existing* project. Never adopt a goal under a
    // different login on its first dispatch.
    let alternate = !same_login || probe_only;
    if alternate && (run.owner.is_none() || run.thread_id.is_none()
        || row["userId"].as_str() != Some(&active.user))
    {
        return Err(AttachError::ScopeChanged);
    }
    let permitted = |id: &str| {
        if alternate && (!preferences.as_ref().is_some_and(|prefs|
            prefs.accounts.get(&active.user).is_some_and(|account| account.workspaces.contains_key(id)))
            || !memberships.clone().any(|w| w["accountId"] == id && workspace_eligible(w)))
        {
            return false;
        }
        preferences.as_ref().is_none_or(|prefs| prefs.check_access(&active.user, id, &run.repo).is_ok())
    };
    let mut candidates = Vec::new();
    if permitted(&active.workspace) {
        candidates.push(active.workspace.clone());
    }
    if row["userId"].as_str() == Some(active.user.as_str()) {
        for workspace in memberships.clone().filter(|workspace| workspace_eligible(workspace)) {
            if let Some(id) = workspace["accountId"].as_str() {
                if id != active.workspace && permitted(id) && !candidates.iter().any(|candidate| candidate == id) {
                    candidates.push(id.into());
                }
            }
        }
    }
    if candidates.is_empty() {
        return Err(AttachError::ContextDisabled("No workspace for this Codex login is enabled for the project."));
    }
    Ok(candidates)
}

pub(crate) async fn switch_verified_workspace(server: &WorkspaceSession, login: &str, workspace: &str) -> Result<(), String> {
    let result = timeout(Duration::from_secs(30), server.request_result("accountSession/switch", json!({
        "sessionId": login, "accountId": workspace, "allowBrowserLogin": false
    }))).await.map_err(|_| "Codex workspace switching did not respond.")??;
    if result["authUrl"].is_string() {
        return Err("Codex requires browser sign-in for this session.".into());
    }
    let after = rpc(server, "accountSession/list", json!({})).await?;
    if after["activeSessionId"].as_str() != Some(login)
        || !after["sessions"].as_array().into_iter().flatten().any(|session|
            session["sessionId"].as_str() == Some(login)
                && session["selectedWorkspaceAccountId"].as_str() == Some(workspace))
    {
        return Err("Codex did not confirm the requested session and workspace.".into());
    }
    Ok(())
}

pub(crate) async fn ensure_idle_for_workspace_switch(server: &WorkspaceSession, thread: &str) -> Result<(), AttachError> {
    let loaded = rpc(server, "thread/loaded/list", json!({"limit":100})).await.map_err(AttachError::Retry)?;
    let threads = loaded["data"].as_array().filter(|_| loaded["nextCursor"].is_null())
        .ok_or_else(|| AttachError::Retry("Could not verify that the Codex session is idle.".into()))?;
    for id in threads {
        let info = rpc(server, "thread/read", json!({"threadId":id,"includeTurns":false})).await.map_err(AttachError::Retry)?;
        if !matches!(info.pointer("/thread/status/type").and_then(Value::as_str), Some("idle" | "notLoaded" | "systemError")) {
            return Err(AttachError::WriterBusy);
        }
    }
    match adopted_thread_request(server, "thread/goal/get", json!({"threadId":thread})).await {
        Ok(value) if value["goal"]["status"] == "active" => return Err(AttachError::WriterBusy),
        Ok(_) | Err(AttachError::ScopeChanged) => {}
        Err(error) => return Err(error),
    }
    Ok(())
}

async fn switch_idle_workspace(server: &WorkspaceSession, login: &str, thread: &str, workspace: &str) -> Result<(), AttachError> {
    ensure_idle_for_workspace_switch(server, thread).await?;
    switch_verified_workspace(server, login, workspace).await.map_err(AttachError::Retry)
}

pub(crate) fn scoped_arguments(launch: &Launch) -> Result<String, String> {
    launch_arguments(launch, false)
}

fn launch_arguments(launch: &Launch, full_access: bool) -> Result<String, String> {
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
    if launch.auth_profile.is_some() {
        args.extend(["-c".into(), "cli_auth_credentials_store=\"keyring\"".into()]);
    }
    if full_access {
        return Ok(shell_words::join(args));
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
    Ok(shell_words::join(args))
}

// Codex resolves paginated history and native goals through sqlite_home.
// Only this writer uses the shared index. Its credentials, logs, configuration
// and generated memories remain isolated from the desktop home.
fn adopted_profile_arguments(
    launch: &Launch, shared: &Path, private: &Path, config: &Value,
) -> Result<String, AttachError> {
    let source = &config["config"];
    if !matches!(source["sandbox_mode"].as_str(), Some("workspace-write" | "danger-full-access"))
        || !matches!(source["approval_policy"].as_str(), Some("on-request" | "never"))
        || !source["default_permissions"].is_null()
    {
        return Err(AttachError::ContextDisabled("Cannot confirm the original project's execution policy for another profile."));
    }
    let base = launch_arguments(launch, launch.full_access()).map_err(AttachError::Blocked)?;
    let mut args = parse_codex_args(Some(&base)).map_err(AttachError::Blocked)?;
    let index = source["sqlite_home"].as_str().map(Path::new).unwrap_or(shared);
    if !index.is_absolute() { return Err(AttachError::ScopeChanged); }
    for option in [
        format!("sqlite_home={}", json!(index)),
        format!("log_dir={}", json!(private.join("log"))),
        "memories.generate_memories=false".into(),
    ] {
        args.extend(["-c".into(), option]);
    }
    if let Some(mode @ ("elevated" | "unelevated")) = source.pointer("/windows/sandbox").and_then(Value::as_str) {
        args.extend(["-c".into(), format!("windows.sandbox={}", json!(mode))]);
    }
    Ok(shell_words::join(args))
}

fn disable_worktree_mcp(config: &Value, params: &mut Value) {
    let disabled: serde_json::Map<String, Value> = config
        .pointer("/config/mcp_servers")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|servers| servers.keys())
        .map(|name| (name.clone(), json!({"enabled": false})))
        .collect();
    params["config"]["mcp_servers"] = json!(disabled);
}

fn thread_params(run: &RunRecord, full_access: bool) -> Value {
    let cwd = crate::utils::normalize_windows_namespace_path(&run.worktree.to_string_lossy());
    json!({
        "cwd": cwd,
        "runtimeWorkspaceRoots": [cwd],
        "modelProvider": "openai",
        "sandbox": if full_access { "danger-full-access" } else { "workspace-write" },
        "approvalPolicy": if full_access { "never" } else { "on-request" },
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

fn matches_execution_settings(params: &Value, result: &Value) -> bool {
    result["approvalPolicy"] == "never" && result["sandbox"]["type"] == "dangerFullAccess"
        && result["model"] == params["model"]
        && params.pointer("/config/model_reasoning_effort").is_none_or(|effort| &result["reasoningEffort"] == effort)
}

fn assert_execution_scope(cwd: &Path, result: &Value, full_access: bool) -> Result<(), String> {
    if !full_access {
        return assert_scope(cwd, result);
    }
    assert_cwd(cwd, &result["cwd"])?;
    if result["modelProvider"] != "openai" || result["approvalPolicy"] != "never"
        || result["sandbox"]["type"] != "dangerFullAccess"
    {
        return Err("Codex did not confirm Full access for this project.".into());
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
        head: controller_repo::inspect(&run.worktree, true)?.1,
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
    fn shared_session_recovery_requires_a_finished_turn_and_no_other_loaded_thread() {
        let loaded = json!({"data":["audit"],"nextCursor":null});
        let idle = json!({"data":[{"id":"turn-1","status":"completed"}]});
        let busy = json!({"data":[{"id":"turn-2","status":"inProgress"}]});
        assert!(can_recycle_shared_session("audit", &idle, &loaded));
        assert!(!can_recycle_shared_session("audit", &busy, &loaded));
        assert!(!can_recycle_shared_session("audit", &json!({"data":[]}), &loaded));
        assert!(!can_recycle_shared_session("audit", &idle, &json!({"data":["audit","chat"],"nextCursor":null})));
        assert!(!can_recycle_shared_session("audit", &idle, &json!({"data":["audit"],"nextCursor":"more"})));
    }

    #[test]
    fn usage_checks_wait_for_both_exhausted_windows_and_use_provider_reset() {
        let at = 1000;
        let report = |five, week| json!({"rateLimits": {
            "primary": {"usedPercent":five,"resetsAt":at+600},
            "secondary":{"usedPercent":week,"resetsAt":at+10000}
        }});
        assert_eq!(next_usage_check(Some(&report(100, 25)), at), at + 600);
        assert_eq!(next_usage_check(Some(&report(50, 100)), at), at + 10000);
        assert_eq!(next_usage_check(Some(&report(100, 100)), at), at + 10000);
        assert_eq!(next_usage_check(Some(&report(100, 100)), at + 10001), at + 10001 + UNKNOWN_USAGE_RECHECK_SECONDS);
        assert!(matches!(native_resume_result(json!({"error":{"code":-32600,"message":"thread x already has an active writer"}})), Err(AttachError::ConversationLocked)));
        assert!(!can_continue_profile_failover(&AttachError::ConversationLocked));
    }

    #[test]
    fn active_writer_conflict_allows_authorized_profile_failover() {
        assert!(can_continue_profile_failover(&AttachError::WriterBusy));
        assert!(can_continue_profile_failover(&AttachError::ScopeChanged));
        assert!(can_continue_profile_failover(&AttachError::AuthenticationRequired));
        assert!(can_continue_profile_failover(&AttachError::ContextDisabled("disabled")));
        assert!(!can_continue_profile_failover(&AttachError::Blocked("unsafe".into())));
        assert!(!can_continue_profile_failover(&AttachError::Retry("offline".into())));
    }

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

    #[test]
    fn reapproves_exact_adopted_thread_across_saved_codex_homes_only() {
        let root = std::env::temp_dir().join(format!(
            "controller-adopt-reapprove-{}",
            uuid::Uuid::new_v4()
        ));
        let repo = root.join("project");
        std::fs::create_dir_all(&repo).unwrap();
        let git = git2::Repository::init(&repo).unwrap();
        std::fs::write(repo.join("readme.txt"), "saved project").unwrap();
        let mut index = git.index().unwrap();
        index.add_path(Path::new("readme.txt")).unwrap();
        index.write().unwrap();
        let tree = git.find_tree(index.write_tree().unwrap()).unwrap();
        let signature = git2::Signature::now("Fixture", "test@example.invalid").unwrap();
        let base = git
            .commit(Some("HEAD"), &signature, &signature, "Initial", &tree, &[])
            .unwrap()
            .to_string();
        drop(tree);
        drop(index);
        drop(git);
        // On Windows, the temporary directory can include a short or redirected
        // path. Adopted runs require a canonical project path, so make the test
        // fixture match a real saved checkpoint before calling check_resume.
        let repo = repo.canonicalize().unwrap();

        let thread = "5cf834db-d7fa-4976-aea5-563bc85fdcec";
        let spec = RunSpec {
            objective: "Continue the existing project".into(),
            criteria: "Finish its remaining work".into(),
            verification_command: vec!["check".into()],
            token_budget: 0,
            attachment_folder: None,
            model_settings: None,
            existing_thread_id: Some(thread.into()),
        };
        let run = RunRecord {
            archived: false,
            version: 1,
            id: uuid::Uuid::new_v4().to_string(),
            workspace_id: "fixture".into(),
            repo: repo.clone(),
            worktree: repo.clone(),
            base: base.clone(),
            spec: spec.clone(),
            intent: RunIntent::Stopped,
            phase: RunPhase::Stopped,
            generation: 1,
            thread_id: Some(thread.into()),
            prior_threads: Vec::new(),
            turn_id: None,
            model: Some("fixture-model".into()),
            reasoning_effort: None,
            rejected_models: Vec::new(),
            tokens_used: 1234,
            tokens_before_thread: 0,
            next_retry_at: None,
            retries: 0,
            repairs: 0,
            detail: "Stopped".into(),
            evidence: None,
            pending: None,
            owner: Some("original-home-owner".into()),
            execution_owner: None,
            execution_profile: None,
            usage_workspaces_checked: false,
            auth_profile: None,
            context_history: Vec::new(),
            replaces_goal: None,
        };
        let job = ProjectJob {
            id: run.id.clone(),
            repo: repo.clone(),
            base: base.clone(),
            spec: spec.clone(),
            workspace_id: Some("fixture".into()),
            source_revision: None,
            recovery_key: None,
            recovery: None,
            recovery_plan: None,
            retry_at: None,
            recovery_attempts: 0,
            context: Some("same-account-new-home".into()),
            auth_profile: None,
            state: JobState::Cancelled,
            detail: "Stopped".into(),
        };

        check_resume(&job, &run, Some("same-account-new-home"))
            .expect("exact adopted thread should be reapproved");

        let mut unrelated = run;
        unrelated.spec.existing_thread_id = None;
        let unrelated_job = ProjectJob {
            spec: unrelated.spec.clone(),
            ..job
        };
        assert!(check_resume(&unrelated_job, &unrelated, Some("same-account-new-home"))
            .unwrap_err()
            .contains("original authorized profile and workspace"));

        drop(unrelated);
        std::fs::remove_dir_all(root).unwrap();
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
                    access_mode: "current".into(),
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
                shared_session: None,
                thread_events: Arc::new(|_| {}),
                borrowed_events: None,
                goal_attached: false,
                publish_usage_session: watch::channel(None).0,
                verification: None,
                turn_model_check: None,
                recovery: None,
            },
            rx,
        )
    }

    #[tokio::test]
    async fn starts_a_new_goal_in_the_selected_repository_and_reloads_its_checkpoint() {
        let root = std::env::temp_dir().join(format!("controller-project-folder-{}", uuid::Uuid::new_v4()));
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        {
            let git = git2::Repository::init(&project).unwrap();
            let tree = git.find_tree(git.index().unwrap().write_tree().unwrap()).unwrap();
            let user = git2::Signature::now("Fixture", "test@example.invalid").unwrap();
            git.commit(Some("HEAD"), &user, &user, "Initialize fixture", &tree, &[]).unwrap();
        }
        std::fs::write(project.join("uncommitted.txt"), "keep this edit").unwrap();
        let entry = WorkspaceEntry {
            id: "original-workspace".into(),
            name: "Fixture".into(),
            path: project.to_string_lossy().into_owned(),
            kind: WorkspaceKind::Main,
            parent_id: None,
            settings: Default::default(),
            worktree: None,
        };
        let state_root = root.join("state");
        let (mut controller, _) = fixture_controller(state_root.clone());
        let launch = controller.launch.clone();
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/fixtures/controller-app-server.mjs");
        let args = shell_words::join([script.to_string_lossy().into_owned(), "--adopt-fixture".into(), "--start-in-project".into()]);
        let server = spawn_workspace_session(entry.clone(), Some("node".into()), Some(args), None,
            "fixture".into(), ControllerEvents(controller.events.clone(), 0)).await.unwrap();
        let spec = RunSpec {
            objective: "Finish the fixture".into(),
            criteria: "Verify the existing project".into(),
            verification_command: vec!["check-fixture".into()],
            token_budget: 50000,
            attachment_folder: None,
            model_settings: None,
            existing_thread_id: None,
        };
        controller.apply(RunCommand::Adopt(entry.clone(), spec.clone(), launch.clone(), server.clone())).await.unwrap();
        let first = controller.run().unwrap().clone();
        drop(controller);
        let store = RunStore::open(state_root.clone()).unwrap();
        let restored = store.load().unwrap().unwrap();
        assert_eq!(restored.id, first.id);
        assert_eq!(restored.spec.objective, spec.objective);
        assert_eq!(restored.spec.existing_thread_id, restored.thread_id);
        assert!(restored.thread_id.is_some());
        assert_eq!(restored.worktree, project.canonicalize().unwrap());
        assert_eq!(restored.worktree, restored.repo);
        assert!(!root.join(".codex-agent-worktrees").exists());
        assert_eq!(std::fs::read_to_string(project.join("uncommitted.txt")).unwrap(), "keep this edit");
        drop(store);

        let (mut second, _) = fixture_controller(state_root.clone());
        let original_id = first.thread_id.clone().unwrap();
        let old_goal = first.spec.goal();
        rpc(&server, "thread/goal/set", json!({
            "threadId": original_id, "status": "complete", "objective": old_goal
        })).await.unwrap();
        second.save(|run| {
            run.phase = RunPhase::Completed;
            run.intent = RunIntent::Stopped;
            run.tokens_used = 80_000;
        }).unwrap();
        second.reconcile_queue().unwrap();
        let mut follow_up = spec;
        follow_up.existing_thread_id = Some(original_id.clone());
        follow_up.objective = "Finish a new milestone".into();
        follow_up.criteria = "The new verification passes".into();
        follow_up.token_budget = 1_000_000_000_000;
        second.apply(RunCommand::FollowUp(entry, first.id.clone(), follow_up.clone(), launch)).await.unwrap();
        let pending = second.run().unwrap();
        assert_eq!(pending.id, first.id);
        assert_eq!(pending.worktree, first.worktree);
        assert_eq!(pending.tokens_used, 0);
        assert_eq!(second.queue.items[0].spec, follow_up);
        assert!(validate_follow_up_goal(pending, &json!({"status":"active","objective":old_goal}), false, false).is_err());
        assert!(validate_follow_up_goal(pending, &json!({"status":"complete","objective":old_goal}), false, true).is_ok());

        // Simulate shutdown after the native clear, before installing the new goal.
        second.save(|run| run.replaces_goal.as_mut().unwrap().clearing = true).unwrap();
        assert!(validate_follow_up_goal(second.run().unwrap(), &Value::Null, false, true).is_err());
        rpc(&server, "thread/goal/clear", json!({"threadId":original_id,"origin":"user"})).await.unwrap();
        drop(second);
        let (mut third, _) = fixture_controller(state_root);
        let shared = server.clone();
        third.shared_session = Some(Arc::new(move |_| {
            let session = shared.clone();
            Box::pin(async move { Ok(session) })
        }));
        third.attach().await.map_err(AttachError::message).unwrap();
        let resumed = third.run().unwrap();
        assert!(resumed.replaces_goal.is_none());
        assert_eq!(resumed.thread_id, Some(original_id.clone()));
        assert_eq!(resumed.phase, RunPhase::Running);
        assert_eq!(resumed.spec, follow_up);
        let actual = rpc(&server, "thread/goal/get", json!({"threadId":original_id})).await.unwrap();
        assert_eq!(actual["goal"]["objective"], follow_up.goal());
        third.disconnect().await;

        rpc(&server, "thread/goal/set", json!({
            "threadId": original_id, "status": "paused", "objective": follow_up.goal()
        })).await.unwrap();
        third.save(|run| {
            run.phase = RunPhase::Blocked;
            run.intent = RunIntent::Paused;
            run.detail = "Verification could not finish. Fixture command unavailable.".into();
            run.execution_owner = Some("previously-authorized-workspace".into());
        }).unwrap();
        follow_up.objective = "Continue under an eligible workspace".into();
        let entry = WorkspaceEntry {
            id: first.workspace_id.clone(), name: "Fixture".into(), path: project.to_string_lossy().into(),
            kind: WorkspaceKind::Main, parent_id: None, settings: Default::default(), worktree: None,
        };
        let launch = third.launch.clone();
        third.follow_up(entry, &first.id, follow_up.clone(), launch.clone()).await.unwrap();
        let next = third.run().unwrap().clone();
        let home = launch.home().unwrap();
        let authorized = launch.identity(&server, &home).await.map_err(AttachError::message).unwrap();
        assert_ne!(next.execution_owner(), Some(authorized.owner.as_str()));
        third.resume_saved_goal(&next, &launch, &home, &server, &original_id, authorized, None)
            .await.map_err(AttachError::message).unwrap();
        assert_eq!(third.run().unwrap().thread_id.as_deref(), Some(original_id.as_str()));
        let actual = rpc(&server, "thread/goal/get", json!({"threadId":original_id})).await.unwrap();
        assert_eq!(actual["goal"]["objective"], follow_up.goal());
        let blocked_goal = follow_up.goal();
        rpc(&server, "thread/goal/set", json!({
            "threadId":original_id, "status":"blocked", "objective":blocked_goal
        })).await.unwrap();
        third.save(|run| {
            run.phase = RunPhase::Blocked;
            run.intent = RunIntent::Paused;
            run.detail = "Codex marked the native goal blocked. Review the conversation.".into();
        }).unwrap();
        let mut next_spec = follow_up.clone();
        next_spec.objective = "Continue with the newly approved milestone".into();
        let entry = WorkspaceEntry {
            id: first.workspace_id.clone(), name: "Fixture".into(), path: project.to_string_lossy().into(),
            kind: WorkspaceKind::Main, parent_id: None, settings: Default::default(), worktree: None,
        };
        // The fixture owns the server independently of the controller.
        // Keep it alive while follow_up disconnects the controller's session.
        third.server.take();
        third.follow_up(entry, &first.id, next_spec.clone(), launch.clone()).await.unwrap();
        let next = third.run().unwrap().clone();
        assert!(validate_follow_up_goal(&next, &json!({"status":"blocked","objective":blocked_goal}), false, false).is_ok());
        assert!(validate_follow_up_goal(&next, &json!({"status":"paused","objective":blocked_goal}), false, false).is_ok());
        assert!(validate_follow_up_goal(&next, &json!({"status":"active","objective":blocked_goal}), false, false).is_err());
        assert!(validate_follow_up_goal(&next, &json!({"status":"blocked","objective":"different"}), false, false).is_err());
        server.close_owned().await;
        drop(third);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn adopts_existing_thread_in_dirty_checkout_and_reuses_shared_server() {
        let root = std::env::temp_dir().join(format!("controller-adopt-{}", uuid::Uuid::new_v4()));
        let repo = root.join("project");
        std::fs::create_dir_all(&repo).unwrap();
        let git = git2::Repository::init(&repo).unwrap();
        let mut index = git.index().unwrap();
        std::fs::write(repo.join("value.txt"), "base").unwrap();
        index.add_path(Path::new("value.txt")).unwrap();
        index.write().unwrap();
        let tree = git.find_tree(index.write_tree().unwrap()).unwrap();
        let user = git2::Signature::now("Fixture", "test@example.invalid").unwrap();
        git.commit(Some("HEAD"), &user, &user, "Initialize fixture", &tree, &[]).unwrap();
        std::fs::write(repo.join("value.txt"), "uncommitted edit").unwrap();
        let entry = WorkspaceEntry {
            id: "original-workspace".into(),
            name: "Fixture".into(),
            path: repo.to_string_lossy().into_owned(),
            kind: WorkspaceKind::Main,
            parent_id: None,
            settings: Default::default(),
            worktree: None,
        };
        let (mut controller, mut notices) = fixture_controller(root.join("state"));
        let launch = controller.launch.clone();
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/fixtures/controller-app-server.mjs");
        let args = shell_words::join([script.to_string_lossy().into_owned(), "--adopt-fixture".into()]);
        let server = spawn_workspace_session(entry.clone(), Some("node".into()), Some(args), None, "fixture".into(), ControllerEvents(controller.events.clone(), 0)).await.unwrap();
        let shared = server.clone();
        controller.shared_session = Some(Arc::new(move |_| {
            let session = shared.clone();
            Box::pin(async move { Ok(session) })
        }));
        let original_id = "5cf834db-d7fa-4976-aea5-563bc85fdcec";
        let spec = RunSpec {
            objective: "Complete all fixture phases".into(),
            criteria: "Verify the existing project".into(),
            verification_command: vec!["check-fixture".into()],
            token_budget: 0,
            attachment_folder: None,
            model_settings: Some(ObjectiveModelSettings {
                model: Some("project-model".into()),
                reasoning_effort: Some("high".into()),
                ..Default::default()
            }),
            existing_thread_id: Some(original_id.into()),
        };
        controller.apply(RunCommand::Adopt(entry.clone(), spec.clone(), launch.clone(), server.clone())).await.unwrap();
        controller.attach().await.map_err(AttachError::message).unwrap();
        assert!(Arc::ptr_eq(controller.server.as_ref().unwrap(), &server));
        let run = controller.run().unwrap();
        assert_eq!(run.thread_id.as_deref(), Some(original_id));
        assert_eq!(run.model.as_deref(), Some("project-model"));
        assert_eq!(run.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(run.repo, run.worktree);
        assert_eq!(run.spec, spec);
        assert!(controller.queue.enabled);
        let persisted = controller.store.load().unwrap().unwrap();
        assert_eq!(persisted.thread_id, run.thread_id);
        assert!(!root.join(".codex-agent-worktrees").exists());
        assert_eq!(std::fs::read_to_string(repo.join("value.txt")).unwrap(), "uncommitted edit");
        let notice = timeout(Duration::from_secs(5), async {
            while let Some((connection, notice)) = notices.recv().await {
                if connection == controller.connection && matches!(notice, Notice::TurnStarted { .. }) { return notice; }
            }
            panic!("The adopted native goal did not start a turn");
        }).await.unwrap();
        rpc(&server, "fixture/thread-read-unavailable", json!({"enabled":true})).await.unwrap();
        controller.notice(notice).await.unwrap();
        assert_eq!(controller.run().unwrap().turn_id.as_deref(), Some("adopted-turn"));
        async fn next_model_check(receiver: &mut mpsc::Receiver<(u64, Notice)>) -> Notice {
            while let Some((_, notice)) = receiver.recv().await {
                if matches!(notice, Notice::TurnModel { .. }) {
                    return notice;
                }
            }
            panic!("The turn model check did not publish its result");
        }
        let failed_check = timeout(RPC_TIMEOUT + Duration::from_secs(5), next_model_check(&mut notices)).await.unwrap();
        assert!(matches!(failed_check, Notice::TurnModel { result: None, .. }));
        controller.notice(failed_check).await.unwrap();
        let waiting = controller.store.load().unwrap().unwrap();
        assert_eq!(waiting.intent, RunIntent::Running);
        assert_eq!(waiting.phase, RunPhase::Running);
        assert_eq!(waiting.detail, TURN_MODEL_CHECK_DELAYED);
        assert_eq!(waiting.thread_id.as_deref(), Some(original_id));
        assert_eq!(waiting.turn_id.as_deref(), Some("adopted-turn"));
        rpc(&server, "fixture/thread-read-unavailable", json!({"enabled":false})).await.unwrap();
        controller.observe().await.unwrap();
        let fresh_check = timeout(Duration::from_secs(5), next_model_check(&mut notices)).await.unwrap();
        controller.notice(fresh_check).await.unwrap();
        assert_eq!(controller.run().unwrap().model.as_deref(), Some("project-model"));
        assert_ne!(controller.run().unwrap().detail, TURN_MODEL_CHECK_DELAYED);
        let approved_owner = controller.run().unwrap().owner.clone();
        let params = thread_params(controller.run().unwrap(), true);
        assert_eq!(params["approvalPolicy"], "never");
        assert_eq!(params["sandbox"], "danger-full-access");
        let mut full = controller.launch.clone();
        full.access_mode = "full-access".into();
        assert!(launch_arguments(&full, full.full_access()).unwrap().is_empty());
        assert!(scoped_arguments(&full).unwrap().contains("--disable"));
        let prompt = json!({"method":"mcpServer/elicitation/request","id":9,"params":{
            "mode":"form","serverName":"Studio","threadId":original_id,
            "requestedSchema":{"type":"object","properties":{}},
            "_meta":{"codex_approval_kind":"mcp_tool_call","tool_name":"run_script"}
        }});
        assert!(is_tool_approval(&prompt));
        controller.notice(Notice::ToolApproval).await.unwrap();
        assert_eq!(controller.run().unwrap().intent, RunIntent::Running);
        assert_eq!(controller.run().unwrap().turn_id.as_deref(), Some("adopted-turn"));
        let mut challenge = prompt;
        challenge["params"]["mode"] = json!("openai/userVerification");
        assert!(!is_tool_approval(&challenge));
        rpc(&server, "fixture/finish-turn-at-limit", json!({})).await.unwrap();
        let completed = timeout(Duration::from_secs(5), async {
            while let Some((connection, notice)) = notices.recv().await {
                if connection == controller.connection && matches!(notice, Notice::TurnEnded { quota: false, .. }) {
                    return notice;
                }
            }
            panic!("The controller did not receive the completed turn");
        }).await.unwrap();
        controller.notice(completed).await.unwrap();
        rpc(&server, "fixture/account-read-unavailable", json!({"enabled":true})).await.unwrap();
        controller.observe().await.unwrap();
        assert_eq!(controller.run().unwrap().phase, RunPhase::Running);
        assert_eq!(controller.run().unwrap().detail, "account/read did not respond.");
        assert_eq!(rpc(&server, "thread/goal/get", json!({"threadId":original_id})).await.unwrap()["goal"]["status"], "active");
        rpc(&server, "fixture/account-read-unavailable", json!({"enabled":false})).await.unwrap();
        rpc(&server, "fixture/membership-failure", json!({"kind":"stale"})).await.unwrap();
        controller.observe().await.unwrap();
        let checkpoint = controller.store.load().unwrap().unwrap();
        assert!(checkpoint.workspace_check_due());
        assert!(checkpoint.next_retry_at.unwrap() > now());
        controller.tick().await;
        let switched = controller.run().unwrap();
        assert_eq!(rpc(&server, "fixture/renewals", json!({})).await.unwrap()["renewals"], 1);
        assert_eq!(switched.phase, RunPhase::Running);
        assert_eq!(switched.model.as_deref(), Some("fixture-model"));
        assert_eq!(switched.reasoning_effort.as_deref(), Some("low"));
        assert_eq!(switched.thread_id.as_deref(), Some(original_id));
        assert_eq!(switched.owner, approved_owner);
        assert!(switched.execution_owner.is_some());
        assert_eq!(controller.queue.items[0].context, approved_owner);
        assert_eq!(controller.publish_usage_session.borrow().as_ref().unwrap().workspace, "business");
        assert_eq!(controller.store.load().unwrap().unwrap().execution_owner, switched.execution_owner);
        assert_eq!(switched.spec, spec);
        // A shared-login change is usable only with a known, enabled membership
        // and the same durable goal. An isolated login must also match the file.
        controller.refresh_usage_wait().await.unwrap();
        rpc(&server, "fixture/membership-failure", json!({"kind":"expired"})).await.unwrap();
        controller.tick().await;
        let waiting = controller.store.load().unwrap().unwrap();
        assert_eq!(waiting.phase, RunPhase::WaitingForAuthentication);
        assert_eq!(waiting.intent, RunIntent::Running);
        assert_eq!(waiting.thread_id, checkpoint.thread_id);
        assert_eq!(waiting.spec, checkpoint.spec);
        assert!(waiting.next_retry_at.is_some());
        assert_eq!(rpc(&server, "fixture/renewals", json!({})).await.unwrap()["renewals"], 1);
        for (kind, renewals) in [("busy", 0), ("changed", 1)] {
            rpc(&server, "fixture/membership-failure", json!({"kind":kind})).await.unwrap();
            let saved = controller.run().unwrap().clone();
            let mut checked = std::collections::BTreeSet::new();
            let result = controller.try_saved_profile(
                &saved, &controller.launch.clone(), &server, original_id, &mut checked, false,
            ).await;
            match kind {
                "busy" => assert!(matches!(result, Err(AttachError::ContextDisabled(_)))),
                _ => assert!(matches!(result, Err(AttachError::ScopeChanged))),
            }
            assert!(checked.is_empty());
            assert_eq!(rpc(&server, "fixture/renewals", json!({})).await.unwrap()["renewals"], renewals);
        }
        rpc(&server, "fixture/change-login", json!({})).await.unwrap();
        let preferences = root.join("preferences.json");
        controller.launch.preferences = Some(preferences.clone());
        let profile = uuid::Uuid::new_v4();
        let private = root.join(profile.to_string());
        std::fs::create_dir(&private).unwrap();
        let other = Launch { auth_profile: Some(profile), account_homes: Some(root.clone()), ..controller.launch.clone() };
        let saved = controller.run().unwrap().clone();
        let probe = |disabled: bool| {
            std::fs::write(&preferences, json!({
                "another-user":{"models":{},"workspaces":{"business":{"disabled":disabled}}}
            }).to_string()).unwrap();
        };
        let mut checked = std::collections::BTreeSet::new();
        assert!(controller.try_saved_profile(&saved, &other, &server, original_id, &mut checked, true).await.is_err());
        probe(true);
        assert!(controller.try_saved_profile(&saved, &other, &server, original_id, &mut checked, true).await.is_err());
        assert!(checked.is_empty());
        probe(false);
        let config = json!({"config":{"sandbox_mode":"workspace-write","approval_policy":"on-request","model":"fixture-model"}});
        let args = adopted_profile_arguments(&other, &root, &private, &config).map_err(AttachError::message).unwrap();
        let tokens = parse_codex_args(Some(&args)).unwrap();
        assert!(tokens.contains(&format!("sqlite_home={}", json!(root))));
        assert!(tokens.contains(&"cli_auth_credentials_store=\"keyring\"".to_string()));
        assert!(adopted_profile_arguments(&other, &root, &private, &json!({})).is_err());
        let AdoptedProfile::Selected(candidate) = controller.try_saved_profile(
            &saved, &other, &server, original_id, &mut checked, true
        ).await.map_err(AttachError::message).unwrap() else { panic!("expected an authorized candidate") };
        assert_eq!(checked.len(), 1);
        assert!(matches!(controller.resume_saved_goal(
            &saved, &other, &private, &server, original_id, candidate, Some((preferences.to_str().unwrap(), &config))
        ).await, Err(AttachError::ScopeChanged)));
        let scope = other.identity(&server, &private).await.map_err(AttachError::message).unwrap();
        controller.resume_saved_goal(
            &saved, &other, &private, &server, original_id, scope, Some((repo.join("value.txt").to_str().unwrap(), &config))
        ).await.map_err(AttachError::message).unwrap();
        let resumed = controller.store.load().unwrap().unwrap();
        assert_eq!(resumed.execution_profile, Some(profile));
        assert_eq!(resumed.owner, approved_owner);
        assert_eq!(resumed.thread_id, saved.thread_id);
        assert_eq!(resumed.spec, saved.spec);
        goal_status(&server, original_id, "paused", "automatic").await.unwrap();
        controller.attach().await.map_err(AttachError::message).unwrap();
        assert_eq!(controller.run().unwrap().execution_profile, None);
        assert_eq!(controller.run().unwrap().thread_id, saved.thread_id);
        controller.apply(RunCommand::Quit).await.unwrap();
        assert_eq!(controller.store.load().unwrap().unwrap().intent, RunIntent::Running);
        assert!(matches!(server.child.lock().await.try_wait(), Ok(None)));

        controller.save(|run| run.tokens_used = 1234).unwrap();
        controller.apply(RunCommand::Stop).await.unwrap();
        let stopped = controller.run().unwrap().clone();
        controller.apply(RunCommand::ArchiveFinished(stopped.id.clone())).await.unwrap();
        controller.run = None;
        controller.apply(RunCommand::Adopt(entry.clone(), spec, launch.clone(), server.clone())).await.unwrap();
        let restored = controller.store.load().unwrap().unwrap();
        assert_eq!(restored.id, stopped.id);
        assert_eq!(restored.thread_id, stopped.thread_id);
        assert_eq!(restored.worktree, stopped.worktree);
        assert_eq!(restored.owner, stopped.owner);
        assert_eq!(restored.tokens_used, 1234);
        assert_eq!(restored.spec, stopped.spec);
        assert_eq!(restored.phase, RunPhase::Reconnecting);
        assert_eq!(controller.queue.items[0].id, stopped.id);

        controller.save(|run| {
            run.phase = RunPhase::Blocked;
            run.intent = RunIntent::Paused;
        }).unwrap();
        let blocked = controller.run().unwrap().clone();
        controller.store.archive(&blocked).unwrap();
        controller.run = None;
        controller.publish.send_replace(None);
        let (commands, _) = mpsc::channel(1);
        let handle = ControllerHandle {
            root: root.join("state"),
            commands,
            view: controller.publish.subscribe(),
            queue: controller.publish_queue.subscribe(),
            usage_session: controller.publish_usage_session.subscribe(),
            last_run_usage: Arc::default(),
        };
        assert!(handle.project_runs(Some("unrelated-project")).is_empty());
        assert_eq!(handle.conversation_run(&entry.id, original_id).unwrap().id, blocked.id);
        let mut wrong_project = entry.clone();
        wrong_project.id = "unrelated-project".into();
        assert!(controller.apply(RunCommand::ResumeSaved(blocked.id.clone(), wrong_project, launch.clone())).await.is_err());
        controller.apply(RunCommand::ResumeSaved(blocked.id.clone(), entry, launch)).await.unwrap();
        let reopened = controller.run().unwrap();
        assert_eq!(reopened.id, blocked.id);
        assert_eq!(reopened.spec, blocked.spec);
        assert_eq!(reopened.thread_id, blocked.thread_id);
        assert_eq!(reopened.execution_owner, blocked.execution_owner);
        assert_eq!(reopened.tokens_used, blocked.tokens_used);
        assert_eq!(handle.project_runs(None).len(), 1);
        server.close_owned().await;
        drop(controller);
        drop(tree);
        drop(index);
        drop(git);
        std::fs::remove_dir_all(root).unwrap();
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
                        workspace_id: None,
                        spec: RunSpec {
                            objective: "Finish the fixture".into(),
                            criteria: "The fixture check succeeds".into(),
                            verification_command: vec!["check-fixture".into()],
                            token_budget: 5000,
                            attachment_folder: None,
                            model_settings: None,
                            existing_thread_id: None,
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
        let reset = now() + 600;
        let usage = json!({"ordinaryUsageAllowed":false,"rateLimits":{"primary":{"usedPercent":100,"resetsAt":reset}}});
        original.wait_for_usage(Some(&usage)).await.unwrap();
        drop(original);
        let (mut resumed, _) = fixture_controller(private);
        resumed.advance_queue().await.unwrap();
        assert_eq!(resumed.run().unwrap().id, ids[0]);
        assert_eq!(resumed.run().unwrap().phase, RunPhase::WaitingForUsage);
        assert_eq!(resumed.run().unwrap().next_retry_at, Some(reset));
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
        assert_eq!(resumed.run().unwrap().id, ids[0], "check workspace alternatives before advancing");
        resumed.save(|run| run.usage_workspaces_checked = true).unwrap();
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

    #[tokio::test]
    async fn saved_worktree_fails_over_without_replacing_its_goal() {
        let root = std::env::temp_dir().join(format!("controller-worktree-failover-{}", uuid::Uuid::new_v4()));
        let repo = root.join("project");
        std::fs::create_dir_all(&repo).unwrap();
        let git = git2::Repository::init(&repo).unwrap();
        let mut index = git.index().unwrap();
        std::fs::write(repo.join("value.txt"), "base").unwrap();
        index.add_path(Path::new("value.txt")).unwrap();
        index.write().unwrap();
        let tree = git.find_tree(index.write_tree().unwrap()).unwrap();
        let user = git2::Signature::now("Fixture", "test@example.invalid").unwrap();
        git.commit(Some("HEAD"), &user, &user, "Initialize fixture", &tree, &[]).unwrap();
        let mut entry = WorkspaceEntry {
            id: "fixture".into(), name: "Fixture".into(), path: repo.to_string_lossy().into_owned(),
            kind: WorkspaceKind::Main, parent_id: None, settings: Default::default(), worktree: None,
        };
        let (mut controller, mut notices) = fixture_controller(root.join("state"));
        let mut launch = controller.launch.clone();
        let prefs = root.join("account-prefs.json");
        launch.preferences = Some(prefs.clone());
        controller.apply(RunCommand::Start(entry.clone(), RunSpec {
            objective: "Finish the fixture".into(),
            criteria: "Verify the fixture".into(),
            verification_command: vec!["check-fixture".into()],
            token_budget: 1_000_000_000_000,
            attachment_folder: None,
            model_settings: Some(ObjectiveModelSettings {
                model: Some("fixture-model".into()),
                reasoning_effort: Some("low".into()),
                fallback: super::super::controller_store::ModelFallback::RequireSelection,
            }),
            existing_thread_id: None,
        }, launch.clone())).await.unwrap();

        let worktree = controller.run().unwrap().worktree.clone();
        std::fs::write(worktree.join("value.txt"), "saved work").unwrap();
        entry.path = crate::utils::normalize_windows_namespace_path(&worktree.to_string_lossy());
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/fixtures/controller-app-server.mjs");
        let args = shell_words::join([fixture.to_string_lossy().into_owned(), "--saved-worktree-fixture".into()]);
        let server = spawn_workspace_session(entry, Some("node".into()), Some(args), None, "fixture".into(),
            ControllerEvents(controller.events.clone(), controller.connection)).await.unwrap();
        let initial = queue_identity(&server, &launch).await.unwrap();
        let thread = "5cf834db-d7fa-4976-aea5-563bc85fdcec";
        controller.save(|run| {
            run.owner = Some(initial.owner.clone());
            run.thread_id = Some(thread.into());
            run.tokens_used = 130;
        }).unwrap();
        let before = controller.run().unwrap().clone();
        rpc(&server, "thread/goal/set", json!({
            "threadId":thread,"objective":before.spec.goal(),"status":"active","origin":"user",
        })).await.unwrap();
        rpc(&server, "fixture/exhaust", json!({})).await.unwrap();
        controller.wait_for_usage(Some(&json!({"rateLimits":{"primary":{"usedPercent":100,"resetsAt":now()+3600}}}))).await.unwrap();
        let saved = controller.run().unwrap().clone();
        assert!(saved.workspace_check_due(), "a saved worktree must check alternatives before the reset");

        // An explicitly excluded workspace cannot be used even if it has quota.
        std::fs::write(&prefs, json!({"projectContexts":{(saved.repo.to_string_lossy().into_owned()):[
            {"user":"fixture-user","workspace":"fixture-account"}
        ]}}).to_string()).unwrap();
        let mut checked = std::collections::BTreeSet::new();
        assert!(matches!(controller.try_saved_profile(&saved, &launch, &server, thread, &mut checked, false)
            .await.map_err(AttachError::message).unwrap(), AdoptedProfile::Wait(_)));
        assert_eq!(checked.len(), 1);
        assert_eq!(queue_identity(&server, &launch).await.unwrap().workspace, initial.workspace);

        std::fs::write(&prefs, "{}").unwrap();
        rpc(&server, "fixture/deny-workspace-resume", json!({"denied":true})).await.unwrap();
        checked.clear();
        assert!(matches!(controller.try_saved_profile(&saved, &launch, &server, thread, &mut checked, false)
            .await, Err(AttachError::ScopeChanged)));
        assert_eq!(checked.len(), 2);
        assert_eq!(queue_identity(&server, &launch).await.unwrap().workspace, initial.workspace);
        assert_eq!(rpc(&server, "thread/goal/get", json!({"threadId":thread})).await.unwrap()["goal"]["status"], "paused");

        rpc(&server, "fixture/fail-switch-back", json!({"enabled":true})).await.unwrap();
        checked.clear();
        let result = controller.try_saved_profile(&saved, &launch, &server, thread, &mut checked, false).await;
        // A rejected restore must not replace the candidate failure and
        // prevent the outer scheduler from checking independent profiles.
        assert!(matches!(result, Err(AttachError::ScopeChanged)));
        assert_eq!(queue_identity(&server, &launch).await.unwrap().workspace, "business");
        assert_eq!(rpc(&server, "thread/goal/get", json!({"threadId":thread})).await.unwrap()["goal"]["status"], "paused");
        rpc(&server, "fixture/fail-switch-back", json!({"enabled":false})).await.unwrap();
        switch_verified_workspace(&server, &initial.login, &initial.workspace).await.unwrap();

        rpc(&server, "fixture/deny-workspace-resume", json!({"denied":false})).await.unwrap();
        rpc(&server, "fixture/read-only-workspace", json!({"enabled":true})).await.unwrap();
        checked.clear();
        let result = controller.try_saved_profile(&saved, &launch, &server, thread, &mut checked, false).await;
        assert!(matches!(result, Err(AttachError::ContextDisabled(_))));
        assert_eq!(queue_identity(&server, &launch).await.unwrap().workspace, initial.workspace);
        assert_eq!(rpc(&server, "thread/goal/get", json!({"threadId":thread})).await.unwrap()["goal"]["status"], "paused");

        rpc(&server, "fixture/read-only-workspace", json!({"enabled":false})).await.unwrap();
        controller.server = Some(server.clone());
        controller.attach_saved_conversation(&saved, &launch, &server).await.map_err(AttachError::message).unwrap();
        let after = controller.store.load().unwrap().unwrap();
        assert_eq!(after.phase, RunPhase::Running);
        assert_eq!(after.id, before.id);
        assert_eq!(after.owner, before.owner);
        assert_ne!(after.execution_owner(), before.execution_owner());
        assert_eq!(after.thread_id, before.thread_id);
        assert_eq!(after.spec, before.spec);
        assert_eq!(after.tokens_used, before.tokens_used);
        assert_eq!(after.model.as_deref(), Some("fixture-model"));
        assert_eq!(after.reasoning_effort.as_deref(), Some("low"));
        assert_eq!(std::fs::read_to_string(after.worktree.join("value.txt")).unwrap(), "saved work");
        assert_eq!(queue_identity(&server, &launch).await.unwrap().workspace, "business");
        let notice = timeout(Duration::from_secs(3), async {
            loop {
                let (_, notice) = notices.recv().await.unwrap();
                if matches!(notice, Notice::TurnStarted { .. }) { return notice; }
            }
        }).await.unwrap();
        controller.notice(notice).await.unwrap();
        assert_eq!(controller.run().unwrap().turn_id.as_deref(), Some("adopted-turn"));
        let (commands, _) = mpsc::channel(1);
        let handle = ControllerHandle {
            root: root.join("state"),
            commands,
            view: controller.publish.subscribe(),
            queue: controller.publish_queue.subscribe(),
            usage_session: controller.publish_usage_session.subscribe(),
            last_run_usage: Arc::default(),
        };
        assert!(handle.conversation_run("unrelated-project", thread).is_none());
        let selected = handle.conversation_run(&before.workspace_id, thread).unwrap();
        let input = vec![json!({"type":"text","text":"Check the saved work"})];
        assert!(controller.steer(&before.id, "old-turn", input.clone()).await.is_err());
        controller.steer(&before.id, "adopted-turn", input).await.unwrap();
        let chat = handle.conversation(selected, launch, true, None).await.unwrap();
        assert_eq!(chat["result"]["thread"]["id"], thread);
        assert_eq!(chat["result"]["thread"]["activeTurnId"], "adopted-turn");
        assert_eq!(chat["result"]["thread"]["turns"][0]["items"][0]["content"][0]["text"], "Check the saved work");
        assert!(controller.apply(RunCommand::ArchiveFinished(before.id.clone())).await.is_err());
        controller.apply(RunCommand::Stop).await.unwrap();
        controller.apply(RunCommand::ArchiveFinished(before.id.clone())).await.unwrap();
        assert!(controller.store.load().unwrap().unwrap().archived);
        assert_eq!(controller.store.load_archived(&before.id).unwrap().unwrap().thread_id.as_deref(), Some(thread));
        assert!(after.worktree.join("value.txt").is_file());
    }

    #[test]
    fn worktree_checkpoint_repair_and_verification_across_restart() {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let root =
                std::env::temp_dir().join(format!("controller-objective-{}", uuid::Uuid::new_v4()));
            let repo = root.join("numeric project Ã¼");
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
                        attachment_folder: None,
                        model_settings: None,
                        existing_thread_id: None,
                    },
                    launch,
                ))
                .await
                .unwrap();
            original
                .save(|run| run.thread_id = Some("fixture-thread".into()))
                .unwrap();
            original.wait_for_usage(None).await.unwrap();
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

    #[tokio::test]
    async fn observed_paused_goal_keeps_controller_running_and_schedules_same_thread_recovery() {
        // A usage-limited turn can leave the native goal paused before the
        // quota notification is observed. This must not become a controller
        // pause, or account/workspace failover will never run.
        let root = std::env::temp_dir().join(format!(
            "controller-paused-goal-{}",
            uuid::Uuid::new_v4()
        ));
        let repo = root.join("project");
        std::fs::create_dir_all(&repo).unwrap();
        let entry = WorkspaceEntry {
            id: "fixture".into(),
            name: "Fixture".into(),
            path: repo.to_string_lossy().into_owned(),
            kind: WorkspaceKind::Main,
            parent_id: None,
            settings: Default::default(),
            worktree: None,
        };
        let (mut controller, _) = fixture_controller(root.clone());
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../scripts/fixtures/controller-app-server.mjs");
        let args = shell_words::join([
            script.to_string_lossy().into_owned(),
            "--adopt-fixture".into(),
        ]);
        let server = spawn_workspace_session(
            entry,
            Some("node".into()),
            Some(args),
            None,
            "fixture".into(),
            ControllerEvents(controller.events.clone(), 0),
        ).await.unwrap();
        let thread_id = "5cf834db-d7fa-4976-aea5-563bc85fdcec";
        rpc(&server, "thread/goal/set", json!({
            "threadId": thread_id,
            "objective": "Continue the project",
            "status": "paused"
        })).await.unwrap();
        let home = controller.launch.home().unwrap();
        let scope = match controller.launch.identity(&server, &home).await {
            Ok(scope) => scope,
            Err(_) => panic!("the fixture app-server should report its active identity"),
        };
        let run = RunRecord {
            archived: false,
            version: 1,
            id: uuid::Uuid::new_v4().to_string(),
            workspace_id: "fixture".into(),
            repo: repo.clone(),
            worktree: repo,
            base: String::new(),
            spec: RunSpec {
                objective: "Continue the project".into(),
                criteria: "Finish its remaining work".into(),
                verification_command: vec!["check".into()],
                token_budget: 0,
                attachment_folder: None,
                model_settings: None,
                existing_thread_id: Some(thread_id.into()),
            },
            intent: RunIntent::Running,
            phase: RunPhase::Running,
            generation: 1,
            thread_id: Some(thread_id.into()),
            prior_threads: Vec::new(),
            turn_id: None,
            model: Some("fixture-model".into()),
            reasoning_effort: None,
            rejected_models: Vec::new(),
            tokens_used: 0,
            tokens_before_thread: 0,
            next_retry_at: None,
            retries: 0,
            repairs: 0,
            detail: "Running".into(),
            evidence: None,
            pending: None,
            owner: Some(scope.owner.clone()),
            execution_owner: Some(scope.owner),
            execution_profile: None,
            usage_workspaces_checked: false,
            auth_profile: None,
            context_history: Vec::new(),
            replaces_goal: None,
        };
        controller.store.save(&run).unwrap();
        controller.run = Some(run.clone());
        controller.server = Some(server);
        controller.goal_attached = true;
        controller.observe().await.unwrap();
        let recovered = controller.store.load().unwrap().unwrap();
        assert_eq!(recovered.intent, RunIntent::Running);
        assert_eq!(recovered.phase, RunPhase::Reconnecting);
        assert_eq!(recovered.thread_id.as_deref(), Some(thread_id));
        assert!(recovered.next_retry_at.is_some_and(|at| at > now()));
        assert!(recovered.detail.contains("authorized accounts and workspaces"));
        drop(controller);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn blocked_goal_waits_for_the_turn_explanation_before_pausing() {
        let root = std::env::temp_dir().join(format!(
            "controller-blocked-goal-{}",
            uuid::Uuid::new_v4()
        ));
        let repo = root.join("project");
        std::fs::create_dir_all(&repo).unwrap();
        let entry = WorkspaceEntry {
            id: "fixture".into(),
            name: "Fixture".into(),
            path: repo.to_string_lossy().into_owned(),
            kind: WorkspaceKind::Main,
            parent_id: None,
            settings: Default::default(),
            worktree: None,
        };
        let (mut controller, _) = fixture_controller(root.clone());
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../scripts/fixtures/controller-app-server.mjs");
        let args = shell_words::join([
            script.to_string_lossy().into_owned(),
            "--adopt-fixture".into(),
        ]);
        let server = spawn_workspace_session(
            entry,
            Some("node".into()),
            Some(args),
            None,
            "fixture".into(),
            ControllerEvents(controller.events.clone(), 0),
        )
        .await
        .unwrap();
        let thread_id = "5cf834db-d7fa-4976-aea5-563bc85fdcec";
        rpc(
            &server,
            "thread/goal/set",
            json!({
                "threadId": thread_id,
                "objective": "Continue the project",
                "status": "blocked"
            }),
        )
        .await
        .unwrap();
        rpc(&server, "fixture/thread-active", json!({"active": true}))
            .await
            .unwrap();
        let home = controller.launch.home().unwrap();
        let scope = controller
            .launch
            .identity(&server, &home)
            .await
            .unwrap_or_else(|error| panic!("{}", error.message()));
        let run = RunRecord {
            archived: false,
            version: 1,
            id: uuid::Uuid::new_v4().to_string(),
            workspace_id: "fixture".into(),
            repo: repo.clone(),
            worktree: repo,
            base: String::new(),
            spec: RunSpec {
                objective: "Continue the project".into(),
                criteria: "Finish its remaining work".into(),
                verification_command: vec!["check".into()],
                token_budget: 0,
                attachment_folder: None,
                model_settings: None,
                existing_thread_id: Some(thread_id.into()),
            },
            intent: RunIntent::Running,
            phase: RunPhase::Running,
            generation: 1,
            thread_id: Some(thread_id.into()),
            prior_threads: Vec::new(),
            turn_id: Some("blocked-explanation-turn".into()),
            model: Some("fixture-model".into()),
            reasoning_effort: None,
            rejected_models: Vec::new(),
            tokens_used: 0,
            tokens_before_thread: 0,
            next_retry_at: None,
            retries: 0,
            repairs: 0,
            detail: "Running".into(),
            evidence: None,
            pending: None,
            owner: Some(scope.owner.clone()),
            execution_owner: Some(scope.owner),
            execution_profile: None,
            usage_workspaces_checked: false,
            auth_profile: None,
            context_history: Vec::new(),
            replaces_goal: None,
        };
        controller.store.save(&run).unwrap();
        controller.run = Some(run.clone());
        controller.server = Some(server.clone());
        controller.goal_attached = true;

        controller.observe().await.unwrap();
        let waiting = controller.store.load().unwrap().unwrap();
        assert_eq!(waiting.intent, RunIntent::Running);
        assert_eq!(waiting.phase, RunPhase::Running);
        assert_eq!(waiting.turn_id.as_deref(), Some("blocked-explanation-turn"));
        assert!(waiting.detail.contains("without interrupting"));
        let goal = rpc(&server, "thread/goal/get", json!({"threadId": thread_id}))
            .await
            .unwrap();
        assert_eq!(goal.pointer("/goal/status").and_then(Value::as_str), Some("blocked"));

        rpc(&server, "fixture/thread-active", json!({"active": false}))
            .await
            .unwrap();
        controller
            .notice(Notice::TurnEnded {
                thread: thread_id.into(),
                id: "blocked-explanation-turn".into(),
                status: "completed".into(),
                quota: false,
                model_unavailable: false,
            })
            .await
            .unwrap();
        controller.observe().await.unwrap();

        let blocked = controller.store.load().unwrap().unwrap();
        assert_eq!(blocked.intent, RunIntent::Paused);
        assert_eq!(blocked.phase, RunPhase::Blocked);
        assert_eq!(blocked.thread_id.as_deref(), Some(thread_id));
        assert!(blocked.detail.contains("not a usage-limit event"));
        assert!(blocked.detail.contains("complete explanation"));
        drop(controller);
        std::fs::remove_dir_all(root).unwrap();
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
            eligible_model(&catalog, preferred, configured, rejected, None)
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
    fn objective_model_and_effort_take_precedence_and_obey_fallback() {
        use super::super::controller_store::ModelFallback;
        let catalog = json!({"data":[
            {"model":"workspace-model","isDefault":true,"defaultReasoningEffort":"medium","supportedReasoningEfforts":[{"reasoningEffort":"medium"}]},
            {"model":"project-model","defaultReasoningEffort":"high","supportedReasoningEfforts":[{"reasoningEffort":"high"},{"reasoningEffort":"xhigh"}]},
            {"model":"hidden","hidden":true,"defaultReasoningEffort":"xhigh"}
        ]});
        let config = json!({"config":{"model":"workspace-model","model_reasoning_effort":"medium"}});
        let mut settings = ObjectiveModelSettings {
            model: Some("project-model".into()), reasoning_effort: Some("xhigh".into()),
            fallback: ModelFallback::RequireSelection,
        };
        let resolve = |settings: &ObjectiveModelSettings, rejected: &[String]| {
            resolve_model_settings(&catalog, &config, Some("workspace-model"), rejected, Some(settings))
        };
        assert_eq!(resolve(&settings, &[]).unwrap(), ("project-model".into(), Some("xhigh".into())));
        assert!(resolve(&settings, &["project-model".into()]).is_err());
        settings.fallback = ModelFallback::EligibleAlternative;
        assert_eq!(resolve(&settings, &["project-model".into()]).unwrap(), ("workspace-model".into(), Some("medium".into())));
        settings.model = Some("hidden".into());
        // An eligible alternative can preserve the requested effort.
        assert_eq!(resolve(&settings, &[]).unwrap(), ("project-model".into(), Some("xhigh".into())));
        settings.reasoning_effort = None;
        assert_eq!(resolve(&settings, &[]).unwrap(), ("workspace-model".into(), Some("medium".into())));
        settings.reasoning_effort = Some("xhigh".into());
        settings.model = Some("workspace-model".into());
        settings.fallback = ModelFallback::RequireSelection;
        assert!(resolve(&settings, &[]).is_err());
        settings.model = None;
        assert_eq!(resolve(&settings, &[]).unwrap(), ("project-model".into(), Some("xhigh".into())));
        assert!(resolve(&settings, &["project-model".into()]).is_err());
        assert!(confirm_requested_effort(&json!({"reasoningEffort":"high"}), Some("xhigh")).is_err());
        assert!(confirm_requested_effort(&json!({"reasoningEffort":"xhigh"}), Some("xhigh")).is_ok());
    }

    #[test]
    fn full_access_must_be_confirmed_and_cannot_pass_as_sandboxed() {
        let cwd = std::env::temp_dir().canonicalize().unwrap();
        let expected = json!({"model":"model", "config":{"model_reasoning_effort":"high"}});
        let mut actual = json!({"modelProvider":"openai","model":"model","reasoningEffort":"medium",
            "cwd":cwd,"approvalPolicy":"never","sandbox":{"type":"dangerFullAccess"}});
        assert!(assert_execution_scope(&cwd, &actual, true).is_ok());
        assert!(assert_execution_scope(&cwd, &actual, false).is_err());
        assert!(!matches_execution_settings(&expected, &actual));
        actual["reasoningEffort"] = json!("high");
        assert!(matches_execution_settings(&expected, &actual));
        actual["approvalPolicy"] = json!("on-request");
        assert!(assert_execution_scope(&cwd, &actual, true).is_err());
    }

    #[test]
    fn a_profile_argument_cannot_widen_run_permissions() {
        let launch = |args: &str| Launch {
            access_mode: "current".into(),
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
