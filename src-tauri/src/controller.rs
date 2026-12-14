use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager, State};

use crate::shared::controller_core::{rpc, ControllerHandle, Launch, RunCommand};
use crate::shared::controller_store::{RunIntent, RunRecord, RunSpec};
use crate::state::AppState;

pub(crate) struct ControllerState {
    handle: Result<ControllerHandle, String>,
    gate: tokio::sync::Mutex<()>,
}

fn project_view(record: Option<RunRecord>) -> Value {
    let mut value = serde_json::to_value(record).unwrap_or(Value::Null);
    if let Some(record) = value.as_object_mut() {
        record.remove("owner");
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
    let handle = app
        .path()
        .app_local_data_dir()
        .map_err(|error| error.to_string())
        .and_then(|path| ControllerHandle::spawn(path.join("controller"), launch));
    if let Ok(handle) = &handle {
        let mut view = handle.subscribe();
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            while view.changed().await.is_ok() {
                let state = view.borrow_and_update().clone();
                let _ = app.emit("controller-run", project_view(state));
            }
        });
    }
    app.manage(ControllerState {
        handle,
        gate: tokio::sync::Mutex::new(()),
    });
}

async fn launch(state: &AppState) -> Launch {
    let settings = state.app_settings.lock().await;
    Launch {
        bin: settings.codex_bin.clone(),
        args: settings.codex_args.clone(),
    }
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
        .and_then(|state| state.handle.as_ref().ok().and_then(ControllerHandle::state))
        .is_some_and(|run| run.intent == RunIntent::Running && !run.terminal())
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

#[tauri::command]
pub(crate) fn controller_state(controller: State<'_, ControllerState>) -> Result<Value, String> {
    Ok(project_view(
        controller.handle.as_ref().map_err(Clone::clone)?.state(),
    ))
}

#[tauri::command]
pub(crate) async fn controller_start(
    workspace_id: String,
    spec: RunSpec,
    state: State<'_, AppState>,
    controller: State<'_, ControllerState>,
) -> Result<(), String> {
    let _guard = controller.gate.lock().await;
    let workspace = state
        .workspaces
        .lock()
        .await
        .get(&workspace_id)
        .cloned()
        .ok_or("Select a repository first.")?;
    controller
        .handle
        .as_ref()
        .map_err(Clone::clone)?
        .command(RunCommand::Start(workspace, spec, launch(&state).await))
        .await
}

#[tauri::command]
pub(crate) async fn controller_control(
    action: String,
    state: State<'_, AppState>,
    controller: State<'_, ControllerState>,
) -> Result<(), String> {
    let _guard = controller.gate.lock().await;
    let command = match action.as_str() {
        "pause" => RunCommand::Pause,
        "stop" => RunCommand::Stop,
        "resume" => RunCommand::Resume(launch(&state).await),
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
    state: State<'_, AppState>,
) -> Result<Value, String> {
    let cwd = state
        .workspaces
        .lock()
        .await
        .get(&workspace_id)
        .map(|entry| entry.path.clone())
        .ok_or("Select a repository first.")?;
    let server = state
        .sessions
        .lock()
        .await
        .get(&workspace_id)
        .cloned()
        .ok_or("Connect the repository to Codex first.")?;
    let (accounts, rate_limits, plugins) = tokio::join!(
        rpc(&server, "accountSession/list", json!({})),
        rpc(&server, "account/rateLimits/read", Value::Null),
        rpc(&server, "plugin/installed", json!({ "cwds": [cwd] }))
    );
    let accounts = accounts.map(|value| {
        let sessions: Vec<_> = value["sessions"].as_array().into_iter().flatten().map(|session| {
            let workspaces: Vec<_> = session["workspaces"].as_array().into_iter().flatten().map(|workspace| {
                json!({"accountId": workspace["accountId"], "name": workspace["name"]})
            }).collect();
            json!({
                "sessionId": session["sessionId"], "email": session["email"],
                "selectedWorkspaceAccountId": session["selectedWorkspaceAccountId"], "workspaces": workspaces
            })
        }).collect();
        json!({"activeSessionId": value["activeSessionId"], "sessions": sessions})
    });
    Ok(json!({
        "accounts": accounts.ok(),
        "usage": rate_limits.ok().map(|usage| json!({
            "ordinaryUsageAllowed": usage["ordinaryUsageAllowed"],
            "rateLimits": usage["rateLimits"],
            "rateLimitsByLimitId": usage["rateLimitsByLimitId"]
        })),
        "installedPlugins": plugins.ok().map(|plugins| plugin_names(&plugins)),
    }))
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
    workspace_id: String,
    session_id: String,
    account_id: String,
    app: AppHandle,
    state: State<'_, AppState>,
    controller: State<'_, ControllerState>,
) -> Result<(), String> {
    let _guard = controller.gate.lock().await;
    check_shared_account(&app)?;
    let server = state
        .sessions
        .lock()
        .await
        .get(&workspace_id)
        .cloned()
        .ok_or("Connect the repository to Codex first.")?;
    rpc(
        &server,
        "accountSession/switch",
        json!({
            "sessionId": session_id, "accountId": account_id, "allowBrowserLogin": false
        }),
    )
    .await?;
    Ok(())
}
