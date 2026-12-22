use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::broadcast::Receiver;

use crate::backend::{app_server::WorkspaceSession, events::AppServerEvent};
use crate::shared::codex_core::start_chat_turn;
use crate::shared::controller_core::{
    ensure_idle_for_workspace_switch, model_catalog, queue_identity, rpc, scoped_usage,
    switch_verified_workspace, usage_allowed, validate_adopted_thread, workspace_eligible,
};
use crate::state::AppState;

use super::{accounts, check_shared_account, check_thread, launch, preferences_path, read_preferences, workspace_session, ControllerState};

fn usage_limited(error: &Value) -> bool {
    error["codexErrorInfo"] == "usageLimitExceeded"
        || error.pointer("/data/codexErrorInfo").and_then(Value::as_str) == Some("usageLimitExceeded")
}

type Started = (Value, Receiver<Value>);

async fn start(server: &WorkspaceSession, workspace_id: &str, params: Value) -> Result<Started, String> {
    let events = server.controller_events.subscribe();
    let response = start_chat_turn(server, workspace_id, params).await?;
    Ok((response, events))
}

pub(crate) async fn send(
    app: AppHandle,
    state: &AppState,
    workspace_id: String,
    thread_id: String,
    mut params: Value,
) -> Result<Value, String> {
    let (_, server) = workspace_session(state, &workspace_id).await?;
    let mut tried = HashSet::new();
    let mut started = {
        let controller = app.state::<ControllerState>();
        let _guard = controller.gate.lock().await;
        start(&server, &workspace_id, params.clone()).await?
    };
    // An explicit quota rejection means no turn accepted the input.
    if usage_limited(&started.0["error"]) {
        started = handoff(&app, &server, &workspace_id, &thread_id, &params, &mut tried).await?;
    }
    let response = started.0;
    let Some(turn_id) = response.pointer("/result/turn/id").and_then(Value::as_str).map(str::to_owned) else {
        return Ok(response);
    };
    // Once a turn was accepted, its input is durable and must not be replayed.
    params["input"] = json!([{"type":"text","text":"Resume the conversation from where you left off."}]);
    let weak_server = Arc::downgrade(&server);
    tauri::async_runtime::spawn(async move {
        let mut events = started.1;
        let mut turn_id = turn_id;
        while let Ok(event) = events.recv().await {
            if event["method"] == "account/updated" {
                // A manual account change takes precedence.
                return;
            }
            if event["method"] != "turn/completed" || event["params"]["threadId"] != thread_id
                || event["params"]["turn"]["id"] != turn_id {
                continue;
            }
            if !usage_limited(&event["params"]["turn"]["error"]) {
                return;
            }
            let Some(server) = weak_server.upgrade() else { return; };
            match handoff(&app, &server, &workspace_id, &thread_id, &params, &mut tried).await {
                Ok((response, next_events)) => {
                    if let Some(id) = response.pointer("/result/turn/id").and_then(Value::as_str) {
                        turn_id = id.to_owned();
                        events = next_events;
                        continue;
                    }
                    emit_failure(&app, workspace_id, &thread_id, &turn_id, "Codex did not accept the continuation.".into());
                }
                Err(error) => emit_failure(&app, workspace_id, &thread_id, &turn_id, error),
            }
            return;
        }
    });
    Ok(response)
}

fn emit_failure(app: &AppHandle, workspace_id: String, thread: &str, turn: &str, detail: String) {
    let _ = app.emit("app-server-event", AppServerEvent {
        workspace_id,
        message: json!({"method":"error","params":{
            "threadId":thread,"turnId":turn,"willRetry":false,
            "error":{"message": format!("Automatic chat continuation paused. {detail}")}
        }}),
    });
}

async fn handoff(
    app: &AppHandle,
    server: &WorkspaceSession,
    workspace_id: &str,
    thread: &str,
    params: &Value,
    tried: &mut HashSet<(String, String)>,
) -> Result<Started, String> {
    let controller = app.state::<ControllerState>();
    let _guard = controller.gate.lock().await;
    check_shared_account(app)?;
    check_thread(app, thread)?;
    ensure_idle_for_workspace_switch(server, thread).await.map_err(|error| error.message())?;

    let state = app.state::<AppState>();
    let launch = launch(&state).await;
    let prefs = read_preferences(&preferences_path(&state))?;
    let origin = queue_identity(server, &launch).await?;
    let cwd = Path::new(params["cwd"].as_str().ok_or("The chat has no working folder.")?);
    let workdir = cwd.canonicalize().map_err(|_| "The chat's original working folder is unavailable.")?;
    let project = git2::Repository::discover(&workdir).ok()
        .and_then(|repo| repo.workdir()?.canonicalize().ok())
        .unwrap_or_else(|| workdir.clone());
    let before = rpc(server, "thread/read", json!({"threadId":thread,"includeTurns":false})).await?;
    validate_adopted_thread(&workdir, thread, &before)?;
    let config_request = json!({"cwd":params["cwd"],"includeLayers":false});
    let inherited_permissions = if params["sandboxPolicy"].is_null() {
        Some(rpc(server, "config/read", config_request.clone()).await?)
    } else {
        None
    };
    let list = rpc(server, "accountSession/list", json!({"refreshWorkspaceMetadata":true})).await?;
    if list["activeSessionId"] != origin.login {
        return Err("The active Codex account changed while checking workspace access.".into());
    }
    tried.insert((origin.login.clone(), origin.workspace.clone()));
    let mut blocked = "No other enabled workspace was available in this chat's Codex home. To continue through separately signed-in profiles, use a persistent objective on this conversation.".to_owned();
    let mut switched = false;
    for session in list["sessions"].as_array().into_iter().flatten() {
        let Some(login) = session["sessionId"].as_str() else { continue; };
        let Some(user) = session["userId"].as_str().or_else(|| {
            (login == origin.login).then_some(origin.user.as_str())
        }) else { continue; };
        if login != origin.login && list["supportsChatgptAccountSwitching"] != true {
            continue;
        }
        for workspace in session["workspaces"].as_array().into_iter().flatten().filter(|row| workspace_eligible(row)) {
            let Some(id) = workspace["accountId"].as_str() else { continue; };
            if tried.contains(&(login.into(), id.into())) || prefs.check_access(user, id, &project).is_err() {
                continue;
            }
            // A switch can partially succeed before a workspace is rejected.
            switched = true;
            let prepared = async {
                accounts::switch_scope(server, &prefs, login, id).await?;
                let identity = queue_identity(server, &launch).await?;
                if identity.login != login || identity.user != user || identity.workspace != id {
                    return Err("Codex did not confirm the requested account and workspace.".into());
                }
                if !scoped_usage(server, &identity).await?.as_ref().is_some_and(usage_allowed) {
                    return Err("No eligible workspace tried so far had confirmed usage capacity.".into());
                }
                let catalog = model_catalog(server).await?;
                if let Some(model) = params["model"].as_str() {
                    let effort = params["effort"].as_str();
                    let supported = catalog["data"].as_array().into_iter().flatten().any(|entry| {
                        entry["model"] == model && effort.is_none_or(|effort| {
                            entry["supportedReasoningEfforts"].as_array().into_iter().flatten()
                                .any(|option| option["reasoningEffort"] == effort)
                        })
                    });
                    if !supported { return Err("The available workspace does not offer the selected chat model and reasoning effort.".into()); }
                }
                if let Some(before) = &inherited_permissions {
                    let after = rpc(server, "config/read", config_request.clone()).await?;
                    let unchanged = ["approval_policy", "sandbox_mode", "sandbox_workspace_write", "permissions"]
                        .into_iter().all(|key| before["config"][key] == after["config"][key]);
                    if !unchanged {
                        return Err("The destination changes the chat's inherited access policy.".into());
                    }
                }
                let resumed = rpc(server, "thread/resume", json!({"threadId":thread, "excludeTurns":true})).await?;
                validate_adopted_thread(&workdir, thread, &resumed)?;
                if queue_identity(server, &launch).await?.owner != identity.owner {
                    return Err("The authenticated workspace changed before continuation.".into());
                }
                Ok::<_, String>(())
            }.await;
            if let Err(error) = prepared {
                blocked = error;
                continue;
            }
            let started = start(server, workspace_id, params.clone()).await?;
            if usage_limited(&started.0["error"]) {
                tried.insert((login.to_owned(), id.to_owned()));
                blocked = "The destination reached its usage limit before starting the turn.".into();
                continue;
            }
            let _ = app.emit("controller-context-changed", ());
            return Ok(started);
        }
    }
    if switched {
        switch_verified_workspace(server, &origin.login, &origin.workspace).await?;
        let _ = rpc(server, "thread/resume", json!({"threadId":thread,"excludeTurns":true})).await;
        let _ = app.emit("controller-context-changed", ());
    }
    Err(blocked)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_structured_usage_limit_can_trigger_chat_failover() {
        assert!(usage_limited(&json!({"codexErrorInfo":"usageLimitExceeded"})));
        assert!(usage_limited(&json!({"data":{"codexErrorInfo":"usageLimitExceeded"}})));
        assert!(!usage_limited(&json!({"message":"This tool hit a usage limit"})));
        assert!(!usage_limited(&json!({"codexErrorInfo":"modelNotFound"})));
    }
}
