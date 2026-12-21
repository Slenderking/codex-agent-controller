use std::path::Path;

use serde_json::{json, Value};
use tauri::{Manager, State};

use crate::{remote_backend, state::AppState};

#[tauri::command]
pub(crate) async fn local_chat_context(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<Value, String> {
    if remote_backend::is_remote_mode(&*state).await {
        return Err("Local Codex chats are available in local mode.".into());
    }

    // Keep chat output separate from application data and Codex credentials.
    let scratch = app.path().app_local_data_dir().map_err(|error| error.to_string())?
        .join("chat-files");
    tokio::fs::create_dir_all(&scratch).await.map_err(|error| error.to_string())?;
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
        "projects": projects,
        "assignments": assignments,
        "projectless": desktop["projectless-thread-ids"].as_array().cloned().unwrap_or_default(),
    }))
}
