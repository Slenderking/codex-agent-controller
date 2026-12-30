use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;

use crate::backend::app_server::WorkspaceSession;
use crate::backend::events::EventSink;
use crate::shared::controller_core::{
    model_catalog, queue_identity, queue_owner, rpc, ControllerHandle, Launch, RunCommand,
};
use crate::shared::controller_store::{
    read_preferences, replace, ProjectContext, RunIntent, RunPhase, RunRecord, RunSpec,
};
use crate::shared::integration_registry::{ObservationScope, Registry, RememberedIntegration};
use crate::shared::project_catalog::{ProjectAsset, ProjectSource, RecoveryDraft, SourceKind};
use crate::shared::project_queue::{JobState, ProjectJob, ProjectQueue, RecoveryInput};
use crate::shared::recovery_batch::{self, LocatedAsset, ProjectGroup};
use crate::shared::recovery_codex::{ConnectedDiscovery, SilentEvents};
use crate::shared::{controller_repo, integrations, project_catalog};
use crate::state::AppState;
use crate::types::{WorkspaceEntry, WorkspaceKind};

pub(crate) mod accounts;
pub(crate) mod chat;
pub(crate) mod profiles;

pub(crate) struct ControllerState {
    handle: Result<ControllerHandle, String>,
    pub(crate) gate: tokio::sync::Mutex<()>,
    catalog_root: Option<PathBuf>,
    integration_registry: tokio::sync::Mutex<()>,
    drafts: tokio::sync::Mutex<HashMap<String, ApprovedDraft>>,
    provider_edit: tokio::sync::Mutex<()>,
    grouped: tokio::sync::Mutex<Option<(String, Vec<ProjectGroup>)>>,
    batch_epoch: AtomicU64,
    profile_login: std::sync::Arc<tokio::sync::Mutex<Option<profiles::ProfileLogin>>>,
}

impl ControllerState {
    pub(crate) async fn active_run_usage(&self) -> Option<Result<Value, String>> {
        self.handle.as_ref().ok()?.active_run_usage().await
    }
}

#[derive(Clone)]
struct ApprovedDraft {
    repository: PathBuf,
    owner: String,
    baseline: String,
    source_revision: String,
}

fn project_view(record: Option<RunRecord>) -> Value {
    let mut value = serde_json::to_value(record.filter(|run| !run.archived)).unwrap_or(Value::Null);
    if let Some(record) = value.as_object_mut() {
        record.remove("owner");
        record.remove("executionOwner");
        record.remove("executionProfile");
        record.remove("usageWorkspacesChecked");
        record.remove("priorThreads");
        record.remove("contextHistory");
        if let Some(path) = record.get("worktree").and_then(Value::as_str) {
            let path = crate::utils::normalize_windows_namespace_path(path);
            record.insert("worktree".into(), Value::String(path));
        }
    }
    value
}

pub(crate) fn setup(app: &AppHandle) {
    let state = app.state::<AppState>();
    let launch = tauri::async_runtime::block_on(launch(&state));
    let catalog_root = app
        .path()
        .app_local_data_dir()
        .ok()
        .map(|path| path.join("controller"));
    let reconnect_app = app.clone();
    let shared_session: crate::shared::controller_core::SharedSessionProvider = std::sync::Arc::new(move |id| {
        let app = reconnect_app.clone();
        Box::pin(async move {
            let state = app.state::<AppState>();
            crate::workspaces::connect_workspace(id.clone(), state, app.clone()).await?;
            let state = app.state::<AppState>();
            workspace_session(&state, &id).await.map(|(_, server)| server)
        })
    });
    let desktop = crate::event_sink::TauriEventSink::new(app.clone());
    let handle = app
        .path()
        .app_local_data_dir()
        .map_err(|error| error.to_string())
        .and_then(|path| ControllerHandle::spawn(path.join("controller"), launch, shared_session,
            std::sync::Arc::new(move |event| desktop.emit_app_server_event(event))));
    if let Ok(handle) = &handle {
        let mut view = handle.subscribe();
        let run_app = app.clone();
        tauri::async_runtime::spawn(async move {
            let mut last_run = None;
            let mut notices = HashSet::new();
            loop {
                let state = view.borrow_and_update().clone();
                if let Some(run) = state.as_ref().filter(|run| !run.archived) {
                    if last_run.as_ref() != Some(&run.id) || (run.phase == RunPhase::Running && run.turn_id.is_some()) {
                        last_run = Some(run.id.clone());
                        notices.clear();
                    }
                    if let Some((reason, guidance)) = run_attention_notice(run) {
                        if notices.insert(reason) {
                            let project = run.repo.file_name().unwrap_or_default().to_string_lossy();
                            let _ = run_app.notification().builder()
                                .title(format!("{project} · {reason}"))
                                .body(guidance)
                                .show();
                        }
                    }
                }
                let _ = run_app.emit("controller-run", project_view(state));
                if view.changed().await.is_err() { break; }
            }
        });
        let mut queue = handle.subscribe_queue();
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            while queue.changed().await.is_ok() {
                let state = queue.borrow_and_update().clone();
                let _ = app.emit("controller-queue", queue_view(state));
            }
        });
    }
    app.manage(ControllerState {
        handle,
        gate: tokio::sync::Mutex::new(()),
        catalog_root,
        integration_registry: tokio::sync::Mutex::new(()),
        drafts: tokio::sync::Mutex::new(HashMap::new()),
        provider_edit: tokio::sync::Mutex::new(()),
        grouped: tokio::sync::Mutex::new(None),
        batch_epoch: AtomicU64::new(0),
        profile_login: Default::default(),
    });
}

fn run_attention_notice(run: &RunRecord) -> Option<(&'static str, &'static str)> {
    match run.phase {
        RunPhase::WaitingForUsage if run.usage_workspaces_checked => Some((
            "Waiting for usage",
            "The available execution profiles could not continue. Open the saved objective for usage and sign-in details.",
        )),
        RunPhase::WaitingForAuthentication => Some((
            "Account or workspace unavailable",
            "Open the saved objective to see which account needs sign-in or permission.",
        )),
        RunPhase::WaitingForConversation => Some((
            "Conversation open elsewhere",
            "Close this conversation in the other Codex session so the controller can resume.",
        )),
        RunPhase::Reconnecting if run.retries >= 2 => Some((
            "Automatic resume is retrying",
            "Open the saved objective for the workspace or connection error.",
        )),
        RunPhase::Blocked => Some((
            "Objective needs attention",
            "Open the saved objective to see what prevented it from continuing.",
        )),
        _ => None,
    }
}

fn queue_view(queue: ProjectQueue) -> Value {
    let items = queue
        .items
        .into_iter()
        .map(|mut job| {
            let recovery_review_required = job.recovery.is_some()
                || job
                    .recovery_plan
                    .as_ref()
                    .is_some_and(|plan| plan.human_review);
            let worktree = matches!(job.state, JobState::NeedsAttention | JobState::Cancelled)
                .then(|| if job.spec.existing_thread_id.is_some() {
                    Some(job.repo.clone())
                } else {
                    controller_repo::worktree_path(&job.repo, &job.id)
                })
                .flatten()
                .filter(|path| path.is_dir())
                .map(|path| {
                    crate::utils::normalize_windows_namespace_path(&path.to_string_lossy())
                });
            job.context = None;
            job.recovery = None;
            job.recovery_key = None;
            job.repo =
                crate::utils::normalize_windows_namespace_path(&job.repo.to_string_lossy()).into();
            let mut item = json!(job);
            item["recoveryReviewRequired"] = json!(recovery_review_required);
            item["worktree"] = json!(worktree);
            item
        })
        .collect::<Vec<_>>();
    json!({ "enabled": queue.enabled, "items": items })
}

#[derive(serde::Serialize)]
pub(crate) struct GroupCatalog {
    groups: Vec<ProjectGroup>,
    errors: Vec<String>,
}

#[tauri::command]
pub(crate) async fn controller_group_projects(
    workspace_id: String,
    controller: State<'_, ControllerState>,
    state: State<'_, AppState>,
) -> Result<GroupCatalog, String> {
    let _provider = controller
        .provider_edit
        .try_lock()
        .map_err(|_| "Another discovery operation is active.")?;
    let _gate = controller
        .gate
        .try_lock()
        .map_err(|_| "Another Codex operation is active.")?;
    let (cwd, server) = workspace_session(&state, &workspace_id).await?;
    let launch = launch(&state).await;
    let owner = queue_owner(&server, &launch).await?;
    let sources = read_sources(&controller)?;
    let mut assets = Vec::new();
    let mut errors = Vec::new();
    let native = if sources
        .iter()
        .any(|source| source.kind == SourceKind::Github)
    {
        ConnectedDiscovery::open(&server, &cwd).await.ok()
    } else {
        None
    };
    for source in sources {
        if source.connected_history() {
            continue;
        }
        let result = if source.kind == SourceKind::Github {
            let connected = if let Some(native) = &native {
                native.list(&source).await
            } else {
                Err("The connected GitHub app is unavailable. Select an independent account if needed.".into())
            };
            match connected {
                Ok(items) if !items.is_empty() || source.account.is_none() => Ok(items),
                Err(error) if source.account.is_none() => Err(error),
                _ => project_catalog::discover(&source).await,
            }
        } else {
            project_catalog::discover(&source).await
        };
        match result {
            Ok(items) => assets.extend(items.into_iter().map(|asset| LocatedAsset {
                source: source.clone(),
                asset,
            })),
            Err(error) => errors.push(format!("{} · {error}", source.location)),
        }
    }
    if let Some(native) = native {
        native.close().await;
    }
    if queue_owner(&server, &launch).await? != owner {
        return Err("The workspace changed during discovery. Scan again.".into());
    }
    let groups = tokio::task::spawn_blocking(move || recovery_batch::group_assets(assets))
        .await
        .map_err(|_| "Project grouping stopped.")?;
    *controller.grouped.lock().await = Some((owner, groups.clone()));
    Ok(GroupCatalog { groups, errors })
}

#[derive(serde::Serialize)]
pub(crate) struct GroupOutcome {
    name: String,
    queued: bool,
    detail: String,
}

#[tauri::command]
pub(crate) async fn controller_recover_groups(
    workspace_id: String,
    projects: Vec<String>,
    verification_command: Vec<String>,
    token_budget: u64,
    controller: State<'_, ControllerState>,
    state: State<'_, AppState>,
) -> Result<Vec<GroupOutcome>, String> {
    let _provider = controller
        .provider_edit
        .try_lock()
        .map_err(|_| "Another discovery operation is active.")?;
    let _gate = controller
        .gate
        .try_lock()
        .map_err(|_| "Another Codex operation is active.")?;
    if projects.is_empty() || projects.len() > 25 {
        return Err("Select one to twenty-five project groups.".into());
    }
    let (cwd, server) = workspace_session(&state, &workspace_id).await?;
    let launch = launch(&state).await;
    let owner = queue_owner(&server, &launch).await?;
    let approved = read_sources(&controller)?;
    let groups: Vec<_> = controller
        .grouped
        .lock()
        .await
        .as_ref()
        .filter(|(context, _)| context == &owner)
        .ok_or("Discover project groups in the current Codex workspace first.")?
        .1
        .iter()
        .filter(|group| projects.contains(&group.id))
        .cloned()
        .collect();
    if groups.len() != projects.len()
        || groups.iter().any(|group| {
            group
                .snapshots
                .iter()
                .chain(&group.histories)
                .any(|item| !approved.contains(&item.source))
        })
    {
        return Err("The selected groups or their authorized sources changed. Scan again.".into());
    }
    let folder = PathBuf::from(&cwd)
        .canonicalize()
        .map_err(|_| "The staging workspace is unavailable.")?;
    let parent = folder
        .parent()
        .ok_or("Choose a staging workspace with a parent folder.")?;
    let handle = controller.handle.as_ref().map_err(Clone::clone)?;
    let batch_epoch = controller.batch_epoch.load(Ordering::Acquire);
    let mut outcomes = Vec::new();
    let use_native = groups.iter().any(|group| {
        group
            .snapshots
            .iter()
            .any(|item| item.asset.reference.starts_with("codex:"))
    });
    let native = if use_native {
        ConnectedDiscovery::open(&server, &cwd).await.ok()
    } else {
        None
    };
    for mut group in groups {
        if controller.batch_epoch.load(Ordering::Acquire) != batch_epoch {
            break;
        }
        let name = group.name.clone();
        let result = async {
            let spec = RunSpec { objective: format!("Recover {name}"), criteria: "Codex will reconstruct the acceptance criteria.".into(),
                verification_command: verification_command.clone(), token_budget, attachment_folder: None, model_settings: None, existing_thread_id: None };
            spec.validate()?;
            if queue_owner(&server, &launch).await? != owner { return Err("The Codex workspace changed. Review source permissions.".into()); }
            let mut public = HashSet::new();
            for item in &mut group.snapshots {
                if item.asset.reference.starts_with("codex:") {
                    let codex = native.as_ref().ok_or("The connected GitHub app is unavailable.")?;
                    if codex.pin(&mut item.asset).await? {
                        public.insert(item.asset.reference.clone());
                    } else if item.source.account.is_none() {
                        return Err("This private repository needs an approved GitHub CLI account for archive retrieval.".into());
                    }
                }
            }
            group.snapshots.sort_by(|a, b| b.asset.modified.cmp(&a.asset.modified).then_with(|| a.asset.reference.cmp(&b.asset.reference)));
            let identity = serde_json::to_vec(&group).map_err(|_| "Cannot identify this set of backups.")?;
            let recovery_key = format!("{:x}", Sha256::digest(identity));
            if handle.queue().items.iter().any(|job| job.context.as_deref() == Some(&owner)
                && job.recovery_key.as_deref() == Some(&recovery_key)
                && !matches!(job.state, JobState::NeedsAttention | JobState::Cancelled)) {
                return Err("This set of source revisions is already in the project queue.".into());
            }
            let snapshot = recovery_batch::reconstruct(&group, parent, &public).await?;
            if controller.batch_epoch.load(Ordering::Acquire) != batch_epoch {
                return Err("Recovery paused. The staged project was preserved.".into());
            }
            if queue_owner(&server, &launch).await? != owner { return Err("The Codex workspace changed. Review source permissions.".into()); }
            let detail = format!("{} files recovered. {} unique older files preserved.", snapshot.files, snapshot.retained);
            let source_revision = group.snapshots.first().and_then(|item| item.asset.revision.clone()).unwrap_or_else(|| snapshot.revision.clone());
            handle.command(RunCommand::Enqueue(ProjectJob {
                id: uuid::Uuid::new_v4().to_string(), repo: snapshot.repository.clone(), base: snapshot.revision.clone(),
                spec, workspace_id: None, source_revision: Some(source_revision), recovery_key: Some(recovery_key), context: Some(owner.clone()), auth_profile: None,
                state: JobState::Pending, detail: detail.clone(), recovery: Some(RecoveryInput { group, snapshot }),
                recovery_plan: None, retry_at: None, recovery_attempts: 0,
            }, launch.clone())).await?;
            Ok::<_, String>(detail)
        }.await;
        outcomes.push(match result {
            Ok(detail) => GroupOutcome {
                name,
                queued: true,
                detail,
            },
            Err(detail) => GroupOutcome {
                name,
                queued: false,
                detail,
            },
        });
    }
    if let Some(native) = native {
        native.close().await;
    }
    if controller.batch_epoch.load(Ordering::Acquire) == batch_epoch
        && outcomes.iter().any(|outcome| outcome.queued)
    {
        handle
            .command(RunCommand::QueueEnabled(true, launch))
            .await?;
    }
    Ok(outcomes)
}

#[tauri::command]
pub(crate) async fn controller_providers(
    state: State<'_, AppState>,
    controller: State<'_, ControllerState>,
) -> Result<project_catalog::ProviderStatus, String> {
    let bin = state.app_settings.lock().await.codex_bin.clone();
    let mut providers = project_catalog::providers(bin).await;
    if update_integration_registry(&controller, |registry| providers.remember(registry))
        .await
        .is_err()
    {
        providers.registry_warning = Some("The independent connection registry could not be updated.");
    }
    Ok(providers)
}

#[tauri::command]
pub(crate) async fn controller_edit_provider(
    edit: project_catalog::ProviderEdit,
    controller: State<'_, ControllerState>,
    app: AppHandle,
) -> Result<(), String> {
    let _guard = controller
        .provider_edit
        .try_lock()
        .map_err(|_| "Another provider authorization is active.")?;
    project_catalog::edit_provider(edit, |url| {
        app.opener()
            .open_url(url, None::<&str>)
            .map_err(|_| "Cannot open the provider authorization page.".into())
    })
    .await
}

async fn workspace_session(
    state: &AppState,
    workspace_id: &str,
) -> Result<
    (
        String,
        std::sync::Arc<crate::backend::app_server::WorkspaceSession>,
    ),
    String,
> {
    let cwd = state
        .workspaces
        .lock()
        .await
        .get(workspace_id)
        .map(|entry| entry.path.clone())
        .ok_or("Select a repository first.")?;
    let server = state
        .sessions
        .lock()
        .await
        .get(workspace_id)
        .cloned()
        .ok_or("Connect the repository to Codex first.")?;
    Ok((cwd, server))
}

#[derive(serde::Serialize)]
pub(crate) struct IntegrationDiscovery {
    inventory: integrations::Inventory,
    accounts: Option<Value>,
}

#[tauri::command]
pub(crate) async fn controller_integrations(
    workspace_id: String,
    state: State<'_, AppState>,
    controller: State<'_, ControllerState>,
) -> Result<IntegrationDiscovery, String> {
    let _guard = controller.gate.lock().await;
    let (cwd, server) = workspace_session(&state, &workspace_id).await?;
    let scope = || async {
        let sessions = rpc(&server, "accountSession/list", json!({})).await.ok()?;
        ObservationScope::codex(&sessions, &cwd, server.codex_args.as_deref())
    };
    let before = scope().await;
    let (mut inventory, metadata) = tokio::join!(
        integrations::inventory(&server, &cwd, true),
        rpc(
            &server,
            "accountSession/list",
            json!({"refreshWorkspaceMetadata":true}),
        )
    );
    if before != scope().await {
        return Err("The Codex account or workspace changed during discovery. Refresh again.".into());
    }
    let observed = if let Ok(metadata) = &metadata {
        let observed = ObservationScope::codex(metadata, &cwd, server.codex_args.as_deref());
        if before != observed {
            return Err("The Codex account or workspace changed during discovery. Refresh again.".into());
        }
        observed
    } else {
        before
    };
    if let Some(scope) = observed {
        if update_integration_registry(&controller, |registry| inventory.remember(registry, &scope))
            .await
            .is_err()
        {
            inventory.registry_unavailable("saved integration registry");
        }
    } else {
        inventory.registry_unavailable("confirmed account for saving this inventory");
    }
    Ok(IntegrationDiscovery {
        inventory,
        accounts: metadata.as_ref().ok().map(account_session_view),
    })
}

#[tauri::command]
pub(crate) fn controller_integration_registry(
    controller: State<'_, ControllerState>,
) -> Result<Vec<RememberedIntegration>, String> {
    let root = controller.catalog_root.as_deref().ok_or("Cannot find private app storage.")?;
    Ok(Registry::load(root)?.entries())
}

async fn update_integration_registry(
    controller: &ControllerState,
    update: impl FnOnce(&mut Registry),
) -> Result<(), String> {
    let _guard = controller.integration_registry.lock().await;
    controller.handle.as_ref().map_err(Clone::clone)?;
    let root = controller.catalog_root.as_deref().ok_or("Cannot find private app storage.")?;
    let mut registry = Registry::load(root)?;
    update(&mut registry);
    registry.save(root)
}

#[tauri::command]
pub(crate) async fn controller_edit_integration(
    workspace_id: String,
    edit: integrations::IntegrationEdit,
    state: State<'_, AppState>,
    controller: State<'_, ControllerState>,
    app: AppHandle,
) -> Result<(), String> {
    let _guard = controller.gate.lock().await;
    check_shared_account(&app)?;
    let (cwd, server) = workspace_session(&state, &workspace_id).await?;
    if let Some(link) = integrations::edit(&server, &cwd, edit).await? {
        app.opener()
            .open_url(link, None::<&str>)
            .map_err(|_| "Cannot open the provider authorization page.")?;
    }
    Ok(())
}

fn read_sources(state: &ControllerState) -> Result<Vec<ProjectSource>, String> {
    state.handle.as_ref().map_err(Clone::clone)?;
    let directory = state
        .catalog_root
        .as_ref()
        .ok_or("Cannot find private app storage.")?;
    match std::fs::read(directory.join("project-sources.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|_| "The saved discovery sources are invalid.".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(_) => Err("Cannot read the saved discovery sources.".into()),
    }
}

#[tauri::command]
pub(crate) fn controller_sources(
    controller: State<'_, ControllerState>,
) -> Result<Vec<ProjectSource>, String> {
    read_sources(&controller)
}

#[tauri::command]
pub(crate) async fn controller_save_sources(
    sources: Vec<ProjectSource>,
    controller: State<'_, ControllerState>,
) -> Result<(), String> {
    let _guard = controller.gate.lock().await;
    controller.handle.as_ref().map_err(Clone::clone)?;
    if sources.len() > 16 {
        return Err("Configure at most 16 project sources.".into());
    }
    for source in &sources {
        source.validate()?;
    }
    let directory = controller
        .catalog_root
        .as_ref()
        .ok_or("Cannot find private app storage.")?;
    let bytes =
        serde_json::to_vec(&sources).map_err(|_| "Cannot serialize the discovery sources.")?;
    crate::shared::controller_store::replace(
        directory,
        &directory.join("project-sources.json"),
        &bytes,
    )
}

#[tauri::command]
pub(crate) async fn controller_discover(
    workspace_id: Option<String>,
    source: ProjectSource,
    controller: State<'_, ControllerState>,
    state: State<'_, AppState>,
) -> Result<Vec<ProjectAsset>, String> {
    let _provider = controller
        .provider_edit
        .try_lock()
        .map_err(|_| "Another provider operation is active.")?;
    let _gate = if source.connected_history() {
        Some(controller.gate.lock().await)
    } else {
        None
    };
    if !read_sources(&controller)?.contains(&source) {
        return Err("Save the discovery source before scanning.".into());
    }
    if !source.connected_history() {
        return project_catalog::discover(&source).await;
    }
    let workspace_id = workspace_id.ok_or("Connect a Codex workspace to scan this folder.")?;
    let (cwd, server) = workspace_session(&state, &workspace_id).await?;
    let launch = launch(&state).await;
    let owner = queue_owner(&server, &launch).await?;
    let connected = ConnectedDiscovery::open(&server, &cwd).await?;
    let result = connected.list_histories(&source).await;
    connected.close().await;
    if queue_owner(&server, &launch).await? != owner {
        return Err("The workspace changed during discovery. Scan again.".into());
    }
    result
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DraftView {
    id: String,
    draft: RecoveryDraft,
}

#[tauri::command]
pub(crate) async fn controller_recover_project(
    workspace_id: String,
    source: ProjectSource,
    reference: String,
    backups: Vec<(ProjectSource, String)>,
    controller: State<'_, ControllerState>,
    state: State<'_, AppState>,
) -> Result<DraftView, String> {
    let _provider = controller
        .provider_edit
        .try_lock()
        .map_err(|_| "Another provider operation is active.")?;
    let _gate = controller.gate.lock().await;
    let approved = read_sources(&controller)?;
    if !approved.contains(&source)
        || backups.len() > 4
        || backups.iter().any(|(source, _)| !approved.contains(source))
    {
        return Err("Every source must be in the saved discovery scope. Select up to four conversation backups.".into());
    }
    let (cwd, server) = workspace_session(&state, &workspace_id).await?;
    let launch = launch(&state).await;
    let owner = queue_owner(&server, &launch).await?;
    let path = PathBuf::from(&cwd)
        .canonicalize()
        .map_err(|_| "The staging workspace is unavailable.")?;
    let parent = path
        .parent()
        .ok_or("Select a staging workspace with a parent folder.")?;
    let connected = if backups.iter().any(|(source, _)| source.connected_history()) {
        Some(ConnectedDiscovery::open(&server, &cwd).await?)
    } else {
        None
    };
    let draft =
        project_catalog::recover(&source, &reference, &backups, parent, connected.as_ref()).await;
    if let Some(connected) = connected {
        connected.close().await;
    }
    let mut draft = draft?;
    if queue_owner(&server, &launch).await? != owner {
        return Err(
            "The Codex workspace changed during recovery. Review the project before queueing it."
                .into(),
        );
    }
    let id = uuid::Uuid::new_v4().to_string();
    let mut cached = controller.drafts.lock().await;
    if cached.len() >= 16 {
        cached.clear();
    }
    cached.insert(
        id.clone(),
        ApprovedDraft {
            repository: draft.repository.clone(),
            owner,
            baseline: draft.baseline.clone(),
            source_revision: draft.source_revision.clone(),
        },
    );
    draft.repository =
        crate::utils::normalize_windows_namespace_path(&draft.repository.to_string_lossy()).into();
    Ok(DraftView { id, draft })
}

#[tauri::command]
pub(crate) fn controller_project_queue(
    controller: State<'_, ControllerState>,
) -> Result<Value, String> {
    Ok(queue_view(
        controller.handle.as_ref().map_err(Clone::clone)?.queue(),
    ))
}

#[tauri::command]
pub(crate) async fn controller_enqueue_project(
    workspace_id: String,
    draft_id: String,
    spec: RunSpec,
    controller: State<'_, ControllerState>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let _guard = controller.gate.lock().await;
    let draft = controller
        .drafts
        .lock()
        .await
        .get(&draft_id)
        .cloned()
        .ok_or("Recover and review the project before queueing it.")?;
    let (_, server) = workspace_session(&state, &workspace_id).await?;
    let launch = launch(&state).await;
    let owner = queue_owner(&server, &launch).await?;
    if owner != draft.owner {
        return Err(
            "Select the original Codex workspace before queueing this recovered project.".into(),
        );
    }
    let (repository, base) =
        tokio::task::spawn_blocking(move || controller_repo::preflight(&draft.repository))
            .await
            .map_err(|_| "Repository check stopped.")??;
    if base != draft.baseline {
        return Err(
            "The repository advanced during review. Recover and review the latest revision.".into(),
        );
    }
    controller
        .handle
        .as_ref()
        .map_err(Clone::clone)?
        .command(RunCommand::Enqueue(
            ProjectJob {
                id: uuid::Uuid::new_v4().to_string(),
                repo: repository,
                base,
                spec,
                workspace_id: None,
                source_revision: Some(draft.source_revision),
                recovery_key: None,
                recovery: None,
                recovery_plan: None,
                retry_at: None,
                recovery_attempts: 0,
                context: Some(owner),
                auth_profile: None,
                state: JobState::Pending,
                detail: "Waiting for the project queue.".into(),
            },
            launch,
        ))
        .await?;
    controller.drafts.lock().await.remove(&draft_id);
    Ok(())
}

#[tauri::command]
pub(crate) async fn controller_queue_action(
    enabled: Option<bool>,
    remove: Option<String>,
    controller: State<'_, ControllerState>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    if enabled == Some(false) {
        controller.batch_epoch.fetch_add(1, Ordering::AcqRel);
    }
    let _guard = if enabled == Some(false) {
        None
    } else {
        Some(controller.gate.lock().await)
    };
    let command = match (enabled, remove) {
        (Some(enabled), None) => RunCommand::QueueEnabled(enabled, launch(&state).await),
        (None, Some(id)) => RunCommand::CancelQueued(id),
        _ => return Err("Choose one project queue action.".into()),
    };
    controller
        .handle
        .as_ref()
        .map_err(Clone::clone)?
        .command(command)
        .await
}

#[tauri::command]
pub(crate) async fn controller_queue_scope(state: State<'_, AppState>) -> Result<Value, String> {
    let launch = execution_launch(&state).await?;
    let server = account_server(&state, &launch).await?;
    let scope = queue_identity(&server, &launch).await;
    server.close_owned().await;
    let scope = scope?;
    Ok(json!({ "authorization": scope.owner, "label": scope.label }))
}

#[tauri::command]
pub(crate) async fn controller_approve_project_queue(
    job_ids: Vec<String>,
    authorization: String,
    start: Option<bool>,
    state: State<'_, AppState>,
    controller: State<'_, ControllerState>,
) -> Result<(), String> {
    let _guard = controller.gate.lock().await;
    let handle = controller.handle.as_ref().map_err(Clone::clone)?;
    let launch = execution_launch(&state).await?;
    let server = account_server(&state, &launch).await?;
    let result = handle
        .command(RunCommand::ApproveQueue(
            job_ids,
            authorization,
            server.clone(),
            launch,
            start.unwrap_or(true),
        ))
        .await;
    server.close_owned().await;
    result
}

#[tauri::command]
pub(crate) async fn controller_record_independent_check(
    job_id: String,
    review: String,
    confirmed: bool,
    controller: State<'_, ControllerState>,
) -> Result<(), String> {
    if !confirmed {
        return Err(
            "Confirm that all acceptance criteria and applicable approvals are satisfied.".into(),
        );
    }
    controller
        .handle
        .as_ref()
        .map_err(Clone::clone)?
        .command(RunCommand::RecordIndependentCheck(job_id, review))
        .await
}

async fn launch(state: &AppState) -> Launch {
    let settings = state.app_settings.lock().await;
    Launch {
        access_mode: settings.default_access_mode.clone(),
        bin: settings.codex_bin.clone(),
        args: settings.codex_args.clone(),
        preferences: Some(preferences_path(state)),
        account_homes: state.account_homes.clone(),
        auth_profile: None,
    }
}

fn preferences_path(state: &AppState) -> PathBuf {
    state
        .settings_path
        .with_file_name("controller-workspace-preferences.json")
}

async fn execution_launch(state: &AppState) -> Result<Launch, String> {
    let mut launch = launch(state).await;
    launch.auth_profile = read_preferences(&preferences_path(state))?.execution_profile;
    Ok(launch)
}

async fn account_server(
    state: &AppState,
    launch: &Launch,
) -> Result<std::sync::Arc<WorkspaceSession>, String> {
    account_server_with_events(state, launch, SilentEvents).await
}

async fn account_server_with_events<E: EventSink>(
    state: &AppState,
    launch: &Launch,
    events: E,
) -> Result<std::sync::Arc<WorkspaceSession>, String> {
    let path = state
        .settings_path
        .parent()
        .ok_or("Cannot find private app storage.")?;
    std::fs::create_dir_all(path).map_err(|_| "Cannot open private app storage.")?;
    let path = crate::utils::normalize_windows_namespace_path(&path.to_string_lossy());
    launch
        .spawn(
            WorkspaceEntry {
                id: "controller-accounts".into(),
                name: "Accounts & Workspaces".into(),
                path,
                parent_id: None,
                kind: WorkspaceKind::Main,
                settings: Default::default(),
                worktree: None,
            },
            events,
        )
        .await
}

fn save_account_preferences(path: &std::path::Path, prefs: &impl serde::Serialize) -> Result<(), String> {
    let root = path.parent().ok_or("Cannot find private app storage.")?;
    let bytes = serde_json::to_vec(prefs).map_err(|_| "Cannot save account preferences.")?;
    if std::fs::read(path).ok().as_deref() != Some(&bytes) {
        replace(root, path, &bytes)?;
    }
    Ok(())
}

pub(crate) async fn quit(app: &AppHandle) {
    if let Some(state) = app.try_state::<ControllerState>() {
        if let Ok(handle) = &state.handle {
            let _ = handle.command(RunCommand::Quit).await;
        }
    }
}

pub(crate) fn check_shared_account(app: &AppHandle) -> Result<(), String> {
    if app
        .try_state::<ControllerState>()
        .and_then(|state| {
            state.handle.as_ref().ok().map(|handle| {
                handle.queue().queued().is_some()
                    || handle
                        .state()
                        .is_some_and(|run| run.intent == RunIntent::Running && !run.terminal())
            })
        })
        .unwrap_or(false)
    {
        return Err(
            "Pause or stop the controller before changing the shared Codex account.".into(),
        );
    }
    Ok(())
}

pub(crate) fn check_thread(app: &AppHandle, thread: &str) -> Result<(), String> {
    if app.try_state::<ControllerState>().is_some_and(|state| {
        state
            .handle
            .as_ref()
            .is_ok_and(|handle| handle.owns_thread(thread))
    }) {
        return Err("Use the controller controls while this objective owns the thread.".into());
    }
    Ok(())
}

pub(crate) fn check_chat_removal(app: &AppHandle, thread: &str) -> Result<(), String> {
    check_thread(app, thread)?;
    let path = app.path().app_local_data_dir().map_err(|error| error.to_string())?.join("controller");
    let linked = |run: &RunRecord| run.thread_id.as_deref() == Some(thread)
        || run.spec.existing_thread_id.as_deref() == Some(thread);
    if let Some(state) = app.try_state::<ControllerState>() {
        let handle = state.handle.as_ref().map_err(Clone::clone)?;
        if handle.state().as_ref().is_some_and(linked) || handle.queue().items.iter()
            .any(|job| job.spec.existing_thread_id.as_deref() == Some(thread)) {
            return Err("This conversation is linked to a saved autonomous run.".into());
        }
    }
    let archived = match std::fs::read_dir(path.join("runs")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };
    for entry in archived {
        let entry = entry.map_err(|error| error.to_string())?;
        if entry.path().extension().is_some_and(|ext| ext == "json") {
            let bytes = std::fs::read(entry.path()).map_err(|error| error.to_string())?;
            if linked(&crate::shared::controller_store::RunStore::decode_run(&bytes)?) {
                return Err("This conversation is linked to a saved autonomous run.".into());
            }
        }
    }
    Ok(())
}

pub(crate) async fn open_owned_conversation(
    app: &AppHandle,
    state: &AppState,
    workspace_id: &str,
    thread_id: &str,
    include_turns: bool,
    cursor: Option<String>,
) -> Option<Result<Value, String>> {
    let controller = app.try_state::<ControllerState>()?;
    let handle = controller.handle.as_ref().ok()?;
    let run = handle.conversation_run(workspace_id, thread_id)?;
    Some(handle.conversation(run, launch(state).await, include_turns, cursor).await)
}

pub(crate) async fn steer_owned_conversation(
    app: &AppHandle,
    workspace_id: &str,
    thread_id: &str,
    turn_id: Option<&str>,
    input: Vec<Value>,
) -> Option<Result<Value, String>> {
    let controller = app.try_state::<ControllerState>()?;
    let handle = controller.handle.as_ref().ok()?;
    if !handle.owns_thread(thread_id) {
        return None;
    }
    let Some(run) = handle.conversation_run(workspace_id, thread_id) else {
        return Some(Err("Open the conversation under its assigned project before sending.".into()));
    };
    let Some(turn_id) = turn_id.or(run.turn_id.as_deref()) else {
        return Some(Err("There is no active Codex turn. Resume the objective before sending a message.".into()));
    };
    Some(handle.command(RunCommand::Steer {
        run_id: run.id, turn_id: turn_id.into(), input,
    }).await.map(|()| json!({"result":{"turnId":turn_id}})))
}

pub(crate) fn include_conversations_in_thread_list(app: &AppHandle, workspace_id: Option<&str>, response: &mut Value) {
    let Some(controller) = app.try_state::<ControllerState>() else { return };
    let Ok(handle) = &controller.handle else { return };
    let Some(data) = response.pointer_mut("/result/data").and_then(Value::as_array_mut) else { return };
    let mut seen = HashSet::new();
    for run in handle.project_runs(workspace_id) {
        let Some(thread) = run.thread_id else { continue };
        if !seen.insert(thread.clone()) { continue; }
        if let Some(row) = data.iter_mut().find(|row| row["id"] == thread) {
            row["controllerWorkspaceId"] = json!(run.workspace_id);
        } else {
            data.push(json!({
                "id": thread,
                "cwd": crate::utils::normalize_windows_namespace_path(&run.worktree.to_string_lossy()),
                "controllerWorkspaceId": run.workspace_id,
                "preview": "Autonomous objective",
                "updatedAt": run.context_history.last().map(|entry| entry.used_at),
                "model": run.model,
                "reasoningEffort": run.reasoning_effort,
            }));
        }
    }
}

#[tauri::command]
pub(crate) fn controller_state(controller: State<'_, ControllerState>) -> Result<Value, String> {
    Ok(project_view(
        controller.handle.as_ref().map_err(Clone::clone)?.state(),
    ))
}

#[tauri::command]
pub(crate) async fn controller_saved_runs(workspace_id: String, controller: State<'_, ControllerState>) -> Result<Vec<Value>, String> {
    let handle = controller.handle.as_ref().map_err(Clone::clone)?.clone();
    tokio::task::spawn_blocking(move || {
        handle.project_runs(Some(&workspace_id)).into_iter()
            .map(|run| project_view(Some(run))).collect()
    }).await.map_err(|_| "Could not read the project's saved objectives.".into())
}

#[tauri::command]
pub(crate) async fn controller_read_objective_zip(path: String) -> Result<Option<RunSpec>, String> {
    tokio::task::spawn_blocking(move || crate::shared::objective_zip::read(std::path::Path::new(&path)))
        .await.map_err(|_| "Reading the objective ZIP was interrupted.")?
}

#[tauri::command]
pub(crate) async fn controller_start(
    workspace_id: String,
    mut spec: RunSpec,
    expected_access_mode: Option<String>,
    attachment_sources: Option<Vec<String>>,
    use_project_folder: Option<bool>,
    allow_completed_follow_up: Option<bool>,
    app: AppHandle,
    state: State<'_, AppState>,
    controller: State<'_, ControllerState>,
) -> Result<(), String> {
    if workspace_id.starts_with("chat-context:") {
        return Err("Add this folder as a project before starting a persistent objective.".into());
    }
    let _guard = controller.gate.lock().await;
    let workspace = state
        .workspaces
        .lock()
        .await
        .get(&workspace_id)
        .cloned()
        .ok_or("Select a repository first.")?;
    let handle = controller.handle.as_ref().map_err(Clone::clone)?;
    if spec.attachment_folder.is_some() {
        return Err("Choose objective attachments through the file picker.".into());
    }
    spec.validate()?;
    if let Some(sources) = attachment_sources.filter(|paths| !paths.is_empty()) {
        spec.attachment_folder = Some(crate::workspaces::copy_attachments(&app, sources).await?);
        spec.validate()?;
    }
    if spec.existing_thread_id.is_some() || use_project_folder == Some(true) {
        let launch = launch(&state).await;
        if expected_access_mode.is_some_and(|mode| mode != launch.access_mode) {
            return Err("The conversation's access level differs from the controller setting. Review Settings → Codex before starting.".into());
        }
        if allow_completed_follow_up == Some(true) {
            if let Some(thread) = spec.existing_thread_id.as_deref() {
                if let Some(run) = handle.conversation_run(&workspace_id, thread) {
                    return handle.command(RunCommand::FollowUp(workspace, run.id, spec, launch)).await;
                }
                if handle.project_runs(None).iter().any(|run| run.thread_id.as_deref() == Some(thread)) {
                    return Err("Open this conversation from its original controller project before starting a follow-up.".into());
                }
            }
        }
        if use_project_folder == Some(true) && spec.existing_thread_id.is_none() {
            crate::workspaces::connect_workspace(workspace_id.clone(), app.state::<AppState>(), app.clone()).await?;
        }
        let (_, server) = workspace_session(&state, &workspace_id).await?;
        handle.command(RunCommand::Adopt(workspace, spec, launch, server)).await
    } else {
        handle.command(RunCommand::Start(workspace, spec, execution_launch(&state).await?)).await
    }
}

#[tauri::command]
pub(crate) async fn controller_control(
    action: String,
    run_id: Option<String>,
    workspace_id: Option<String>,
    state: State<'_, AppState>,
    controller: State<'_, ControllerState>,
) -> Result<(), String> {
    if matches!(action.as_str(), "pause" | "stop") {
        controller.batch_epoch.fetch_add(1, Ordering::AcqRel);
    }
    let _guard = if matches!(action.as_str(), "resume" | "resumeSaved" | "archive") {
        Some(controller.gate.lock().await)
    } else {
        None
    };
    let command = match action.as_str() {
        "pause" => RunCommand::Pause,
        "stop" => RunCommand::Stop,
        "resume" => RunCommand::Resume(launch(&state).await),
        "resumeSaved" => {
            let id = workspace_id.ok_or("Select the saved objective's project.")?;
            let workspace = state.workspaces.lock().await.get(&id).cloned().ok_or("Select the original project.")?;
            RunCommand::ResumeSaved(run_id.ok_or("Select a saved objective.")?, workspace, launch(&state).await)
        }
        "archive" => RunCommand::ArchiveFinished(run_id.ok_or("Select the finished run to archive.")?),
        _ => return Err("Unsupported controller action.".into()),
    };
    controller
        .handle
        .as_ref()
        .map_err(Clone::clone)?
        .command(command)
        .await
}

#[tauri::command]
pub(crate) async fn controller_environment(
    workspace_id: String,
    new_objective: Option<bool>,
    state: State<'_, AppState>,
) -> Result<Value, String> {
    let cwd = state
        .workspaces
        .lock()
        .await
        .get(&workspace_id)
        .map(|entry| entry.path.clone())
        .ok_or("Select a repository first.")?;
    // Objectives in the selected folder use the project session. A separate
    // worktree uses the selected execution profile.
    let owned = new_objective == Some(true);
    let launch = if owned {
        execution_launch(&state).await?
    } else {
        launch(&state).await
    };
    let server = if owned {
        account_server(&state, &launch).await?
    } else {
        state.sessions.lock().await.get(&workspace_id).cloned()
            .ok_or("Connect the repository to Codex first.")?
    };
    let before = queue_owner(&server, &launch).await;
    let (accounts, rate_limits, plugins, models) = tokio::join!(
        rpc(
            &server,
            "accountSession/list",
            json!({ "refreshWorkspaceMetadata": true }),
        ),
        rpc(&server, "account/rateLimits/read", Value::Null),
        async {
            if launch.auth_profile.is_some() { return None; }
            rpc(&server, "plugin/installed", json!({ "cwds": [cwd] })).await.ok()
        },
        model_catalog(&server),
    );
    let after = queue_owner(&server, &launch).await;
    if owned {
        server.close_owned().await;
    }
    if before? != after? {
        return Err("The authorized workspace changed. Refresh account and usage.".into());
    }
    Ok(json!({
        "executionProfile": launch.auth_profile.is_some(),
        "accounts": accounts.as_ref().ok().map(account_session_view),
        "usage": rate_limits.ok().map(|usage| json!({
            "ordinaryUsageAllowed": usage["ordinaryUsageAllowed"],
            "rateLimits": usage["rateLimits"],
            "rateLimitsByLimitId": usage["rateLimitsByLimitId"]
        })),
        "installedPlugins": plugins.map(|plugins| plugin_names(&plugins)),
        "models": models.ok().map(|catalog| objective_models(&catalog)),
    }))
}

fn objective_models(catalog: &Value) -> Vec<Value> {
    let mut seen = HashSet::new();
    catalog["data"].as_array().into_iter().flatten().filter_map(|row| {
        let model = row["model"].as_str().filter(|model| !model.is_empty())?;
        if row["hidden"].as_bool() == Some(true)
            || row["inputModalities"].as_array().is_some_and(|modes| !modes.iter().any(|mode| mode == "text"))
            || !seen.insert(model.to_owned())
        {
            return None;
        }
        let mut efforts: Vec<_> = row["supportedReasoningEfforts"].as_array().into_iter().flatten()
            .filter_map(|effort| effort["reasoningEffort"].as_str().filter(|value| !value.is_empty())).collect();
        let default = row["defaultReasoningEffort"].as_str().filter(|value| !value.is_empty());
        if let Some(default) = default {
            if !efforts.contains(&default) { efforts.push(default); }
        }
        Some(json!({
            "model": model,
            "displayName": row["displayName"].as_str().unwrap_or(model),
            "reasoningEfforts": efforts,
            "defaultReasoningEffort": default
        }))
    }).collect()
}

fn account_session_view(value: &Value) -> Value {
    let sessions: Vec<_> = value["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|session| {
            let workspaces: Vec<_> = session["workspaces"].as_array().into_iter().flatten().map(|workspace| {
                json!({"accountId": workspace["accountId"], "name": workspace["name"]})
            }).collect();
            json!({
                "sessionId": session["sessionId"], "email": session["email"],
                "selectedWorkspaceAccountId": session["selectedWorkspaceAccountId"], "workspaces": workspaces
            })
        })
        .collect();
    json!({"activeSessionId": value["activeSessionId"], "sessions": sessions})
}

fn plugin_names(value: &Value) -> Vec<String> {
    value["marketplaces"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|marketplace| marketplace["plugins"].as_array().into_iter().flatten())
        .filter(|plugin| {
            plugin["installed"].as_bool() != Some(false)
                && plugin["enabled"].as_bool() != Some(false)
        })
        .filter_map(|plugin| plugin["name"].as_str().map(str::to_string))
        .collect()
}

#[tauri::command]
pub(crate) async fn controller_switch_workspace(
    workspace_id: Option<String>,
    session_id: String,
    account_id: String,
    app: AppHandle,
    state: State<'_, AppState>,
    controller: State<'_, ControllerState>,
) -> Result<(), String> {
    let _guard = controller.gate.lock().await;
    check_shared_account(&app)?;
    let prefs = read_preferences(&preferences_path(&state))?;
    let launch = if workspace_id.is_some() {
        launch(&state).await
    } else {
        execution_launch(&state).await?
    };
    let server = account_server(&state, &launch).await?;
    let shared = workspace_id.as_ref().and_then(|id| state.sessions.try_lock().ok()?.get(id).cloned());
    let result = async {
        let current = queue_identity(&server, &launch).await?;
        if let Some(shared) = shared.filter(|_| launch.auth_profile.is_none()) {
            if queue_identity(&shared, &launch)
                .await
                .is_ok_and(|scope| scope.owner == current.owner)
            {
                return accounts::switch_scope(&shared, &prefs, &session_id, &account_id).await;
            }
        }
        accounts::switch_scope(&server, &prefs, &session_id, &account_id).await
    }.await;
    server.close_owned().await;
    if result.is_ok() {
        let _ = app.emit("controller-context-changed", ());
    }
    result
}
