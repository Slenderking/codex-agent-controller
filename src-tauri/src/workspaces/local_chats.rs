use std::path::Path;

use serde_json::{json, Value};
use tauri::{Manager, State};

use crate::{remote_backend, state::AppState};
use crate::shared::codex_core::get_session_clone;

pub(crate) async fn copy_attachments(app: &tauri::AppHandle, sources: Vec<String>) -> Result<String, String> {
    let root = app.path().app_local_data_dir().map_err(|error| error.to_string())?.join("attachments");
    let directory = tokio::task::spawn_blocking(move || crate::shared::local_attachments::stage(&root, sources))
        .await.map_err(|_| "File attachment was interrupted.")??;
    Ok(crate::utils::normalize_windows_namespace_path(&directory.to_string_lossy()))
}

#[tauri::command]
pub(crate) async fn stage_chat_attachments(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    sources: Vec<String>,
) -> Result<String, String> {
    if remote_backend::is_remote_mode(&*state).await {
        return Err("Attach local files in local mode.".into());
    }
    copy_attachments(&app, sources).await
}

#[tauri::command]
pub(crate) async fn local_chat_context(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<Value, String> {
    if remote_backend::is_remote_mode(&*state).await {
        return Err("Local Codex chats are available in local mode.".into());
    }

    // Keep chat output separate from application data and Codex credentials.
    let data_dir = app.path().app_local_data_dir().map_err(|error| error.to_string())?;
    let scratch = data_dir.join("chat-files");
    let desktop = match crate::codex::home::resolve_default_codex_home() {
        Some(home) => tokio::fs::read(home.join(".codex-global-state.json")).await.ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .unwrap_or(Value::Null),
        None => Value::Null,
    };

    // The desktop file supplies labels and project associations only. The
    // authenticated app-server still decides which conversation IDs are visible.
    let projects: Vec<_> = desktop["local-projects"].as_object().into_iter()
        .flat_map(|projects| projects.values())
        .filter_map(|project| {
            let id = project["id"].as_str()?;
            let roots: Vec<_> = project["rootPaths"].as_array()?.iter()
                .filter_map(Value::as_str)
                .filter(|root| Path::new(root).is_absolute())
                .collect();
            (!roots.is_empty()).then(|| json!({
                "id": id, "name": project["name"].as_str().unwrap_or("Project"), "roots": roots,
            }))
        }).collect();
    let assignments: serde_json::Map<String, Value> = desktop["thread-project-assignments"]
        .as_object().into_iter().flat_map(|assignments| assignments.iter())
        .filter_map(|(id, assignment)| Some((id.clone(), json!(assignment["projectId"].as_str()?))))
        .collect();
    Ok(json!({
        "scratch": scratch,
        "historyRoot": data_dir,
        "temporaryRoot": std::env::temp_dir(),
        "projects": projects,
        "assignments": assignments,
        "projectless": desktop["projectless-thread-ids"].as_array().cloned().unwrap_or_default(),
    }))
}

#[tauri::command]
pub(crate) async fn local_chat_history(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    workspace_id: String,
    thread_id: String,
    cursor: Option<String>,
) -> Result<Value, String> {
    if remote_backend::is_remote_mode(&*state).await {
        return Err("Local Codex chats are available in local mode.".into());
    }
    #[cfg(desktop)]
    if let Some(result) = crate::controller::open_owned_conversation(
        &app, &state, &workspace_id, &thread_id, true, cursor.clone(),
    ).await {
        let mut response = result?;
        return Ok(json!({
            "turns": response["result"]["thread"]["turns"].take(),
            "nextCursor": response["result"]["historyNextCursor"].take(),
        }));
    }
    let server = get_session_clone(&state.sessions, &workspace_id).await?;
    crate::shared::codex_core::thread_history_page(&server, &thread_id, cursor).await
}

#[tauri::command]
pub(crate) async fn manage_local_chat(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    workspace_id: String,
    thread_id: String,
    action: String,
) -> Result<(), String> {
    if remote_backend::is_remote_mode(&*state).await {
        return Err("Manage local conversations in local mode.".into());
    }
    let method = match action.as_str() {
        "archive" => "thread/archive",
        "restore" => "thread/unarchive",
        "delete" => "thread/delete",
        _ => return Err("Unknown conversation action.".into()),
    };
    #[cfg(desktop)]
    let controller = app.state::<crate::controller::ControllerState>();
    #[cfg(desktop)]
    let _guard = controller.gate.lock().await;
    #[cfg(desktop)]
    if action != "restore" {
        crate::controller::check_chat_removal(&app, &thread_id)?;
    }
    let server = get_session_clone(&state.sessions, &workspace_id).await?;
    let thread = server.request_result("thread/read", json!({"threadId":thread_id,"includeTurns":false})).await?;
    if thread["thread"]["id"].as_str() != Some(thread_id.as_str()) {
        return Err("Codex did not confirm the requested conversation.".into());
    }
    if thread["thread"]["status"]["type"] == "active" {
        return Err("Wait for the current turn to finish before managing this conversation.".into());
    }
    server.request_result(method, json!({"threadId":thread_id})).await?;
    Ok(())
}
