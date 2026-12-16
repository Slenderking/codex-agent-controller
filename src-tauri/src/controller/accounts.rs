use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use serde::Deserialize;
use serde_json::{json, Value};
use tauri::{AppHandle, State};

use super::{
    account_server, check_shared_account, execution_launch, preferences_path,
    save_account_preferences, ControllerState,
};
use crate::backend::app_server::WorkspaceSession;
use crate::shared::controller_core::{model_catalog, queue_identity, rpc, scoped_usage};
use crate::shared::controller_store::{read_preferences, ControllerPreferences, ProjectContext};
use crate::state::AppState;

#[derive(Deserialize)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum AccountEdit {
    AccountEnabled {
        user: String,
        enabled: bool,
    },
    WorkspaceEnabled {
        user: String,
        workspace: String,
        enabled: bool,
    },
    Preference {
        user: String,
        workspace: String,
        preferred: bool,
        model: Option<String>,
    },
    Project {
        project: PathBuf,
        allowed: Option<Vec<ProjectContext>>,
    },
    SelectProfile {
        profile: Option<uuid::Uuid>,
    },
}

async fn listed_sessions(server: &WorkspaceSession) -> Result<Value, String> {
    rpc(
        server,
        "accountSession/list",
        json!({"refreshWorkspaceMetadata":true}),
    )
    .await
}

fn sessions(value: &Value) -> impl Iterator<Item = &Value> {
    value["sessions"].as_array().into_iter().flatten()
}

fn memberships(value: &Value) -> impl Iterator<Item = &Value> {
    value["workspaces"].as_array().into_iter().flatten()
}

async fn projects(state: &AppState, controller: &ControllerState) -> BTreeMap<PathBuf, String> {
    let entries: Vec<_> = state
        .workspaces
        .lock()
        .await
        .values()
        .filter(|entry| entry.parent_id.is_none())
        .map(|entry| (PathBuf::from(&entry.path), entry.name.clone()))
        .collect();
    let queue = controller
        .handle
        .as_ref()
        .map(|handle| handle.queue())
        .unwrap_or_default();
    let paths = entries
        .into_iter()
        .chain(queue.items.into_iter().map(|job| {
            let name = job
                .repo
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            (job.repo, name)
        }));
    let mut projects = BTreeMap::new();
    for (path, name) in paths {
        let path = path.canonicalize().unwrap_or(path);
        projects.entry(path).or_insert(name);
    }
    projects
}

#[tauri::command]
pub(crate) async fn controller_accounts(
    app: AppHandle,
    edit: Option<AccountEdit>,
    state: State<'_, AppState>,
    controller: State<'_, ControllerState>,
) -> Result<Value, String> {
    let _guard = controller.gate.lock().await;
    let path = preferences_path(&state);
    let mut launch = execution_launch(&state).await?;
    let mut prefs = read_preferences(&path)?;
    if let Some(AccountEdit::SelectProfile { profile }) = &edit {
        if controller.profile_login.lock().await.is_some() {
            return Err(
                "Finish or cancel the pending Codex sign-in before selecting another profile."
                    .into(),
            );
        }
        launch.auth_profile = *profile;
        launch.home()?;
        prefs.execution_profile = *profile;
    }
    let project_paths = projects(&state, &controller).await;
    let mut usage = None;
    let mut model_ids = Vec::new();
    let mut live = Value::Null;
    let mut scope = None;
    let mut membership_verified = false;
    let mut status = "Unable to verify the current Codex session";
    if let Ok(server) = account_server(&state, &launch).await {
        let fresh = listed_sessions(&server).await;
        let fresh_membership = fresh.is_ok();
        let list = match fresh {
            Ok(list) => Ok(list),
            Err(_) => rpc(&server, "accountSession/list", json!({})).await,
        };
        if let Ok(list) = list {
            let account_read = rpc(&server, "account/read", json!({"refreshToken":false})).await;
            if account_read
                .as_ref()
                .is_ok_and(|value| value["account"].is_null())
            {
                status = "Signed out";
            }
            if let Ok(current) = queue_identity(&server, &launch).await {
                let (limits, models) =
                    tokio::join!(scoped_usage(&server, &current), model_catalog(&server));
                if list["activeSessionId"].as_str() == Some(&current.login)
                    && sessions(&list).any(|row| {
                        row["sessionId"].as_str() == Some(&current.login)
                            && row["selectedWorkspaceAccountId"].as_str()
                                == Some(&current.workspace)
                    })
                    && queue_identity(&server, &launch)
                        .await
                        .is_ok_and(|after| after.owner == current.owner)
                {
                    if let Ok(Some(report)) = limits {
                        usage = Some(json!({
                            "workspace":current.workspace,
                            "checkedAt":chrono::Utc::now().timestamp(),
                            "ordinaryUsageAllowed":report["ordinaryUsageAllowed"],
                            "primary":report["rateLimits"]["primary"],
                            "secondary":report["rateLimits"]["secondary"]
                        }));
                    }
                    if let Ok(models) = models {
                        model_ids.extend(
                            models["data"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(|row| row["model"].as_str().map(str::to_owned)),
                        );
                    }
                    status = "Signed in";
                    membership_verified = fresh_membership;
                    remember_sessions(&mut prefs, &list, &current.user);
                    prefs
                        .accounts
                        .entry(current.user.clone())
                        .or_default()
                        .workspaces
                        .entry(current.workspace.clone())
                        .or_default();
                    if let Some(profile) = launch.auth_profile {
                        prefs.profile_labels.insert(
                            profile,
                            prefs.accounts[&current.user]
                                .email
                                .clone()
                                .unwrap_or_else(|| "ChatGPT profile".into()),
                        );
                    }
                    live = list;
                    scope = Some(current);
                }
            }
        }
        server.close_owned().await;
    }
    if let Some(edit) = edit {
        if !matches!(&edit, AccountEdit::SelectProfile { .. }) {
            check_shared_account(&app)?;
        }
        match edit {
            AccountEdit::SelectProfile { .. } => {}
            AccountEdit::AccountEnabled { user, enabled } => {
                let account = prefs.accounts.get_mut(&user).ok_or("Unknown account profile.")?;
                account.disabled = !enabled;
            }
            AccountEdit::WorkspaceEnabled {
                user,
                workspace,
                enabled,
            } => {
                let account = prefs
                    .accounts
                    .get_mut(&user)
                    .ok_or("Unknown account profile.")?;
                let item = account
                    .workspaces
                    .get_mut(&workspace)
                    .ok_or("Unknown ChatGPT workspace.")?;
                item.disabled = !enabled;
                if !enabled && account.preferred_workspace.as_ref() == Some(&workspace) {
                    account.preferred_workspace = None;
                }
            }
            AccountEdit::Preference {
                user,
                workspace,
                preferred,
                model,
            } => {
                let current = scope
                    .as_ref()
                    .filter(|current| current.user == user && current.workspace == workspace)
                    .ok_or("Activate this account and workspace before changing its model.")?;
                let account = prefs
                    .accounts
                    .get_mut(&current.user)
                    .ok_or("Unknown account profile.")?;
                if account
                    .workspaces
                    .get(&workspace)
                    .is_none_or(|item| item.disabled)
                {
                    return Err("Enable this workspace before editing its preferences.".into());
                }
                if model.as_ref().is_some_and(|model| {
                    !model_ids.contains(model) && account.models.get(&workspace) != Some(model)
                }) {
                    return Err("Choose a model reported by the active Codex workspace.".into());
                }
                if preferred {
                    account.preferred_workspace = Some(workspace.clone());
                } else if account.preferred_workspace.as_ref() == Some(&workspace) {
                    account.preferred_workspace = None;
                }
                if let Some(model) = model {
                    account.models.insert(workspace, model);
                } else {
                    account.models.remove(&workspace);
                }
            }
            AccountEdit::Project { project, allowed } => {
                let path = project
                    .canonicalize()
                    .map_err(|_| "The project is unavailable.")?;
                if !project_paths.contains_key(&path) {
                    return Err("Select a project registered with the controller.".into());
                }
                if let Some(allowed) = allowed {
                    let mut unique = HashSet::new();
                    if allowed.iter().any(|context| {
                        !unique.insert((&context.user, &context.workspace))
                            || !prefs.accounts.get(&context.user).is_some_and(|account| {
                                account.workspaces.contains_key(&context.workspace)
                            })
                    }) {
                        return Err("Select known account and workspace combinations.".into());
                    }
                    prefs.project_contexts.insert(path, allowed);
                } else {
                    prefs.project_contexts.remove(&path);
                }
            }
        }
    }
    save_account_preferences(&path, &prefs)?;
    let saved_switch = live["supportsChatgptAccountSwitching"].as_bool();
    let accounts: Vec<_> = prefs
        .accounts
        .iter()
        .map(|(user, account)| {
            let active = scope.as_ref().filter(|scope| &scope.user == user);
            let session = if let Some(active) = active {
                sessions(&live).find(|row| row["sessionId"].as_str() == Some(&active.login))
            } else if saved_switch == Some(true) {
                sessions(&live).find(|row| row["userId"].as_str() == Some(user))
            } else {
                None
            };
            let workspaces: Vec<_> = account
                .workspaces
                .iter()
                .map(|(id, item)| {
                    let membership = session.and_then(|row| {
                        memberships(row)
                            .find(|workspace| workspace["accountId"].as_str() == Some(id))
                    });
                    json!({"id":id,"name":item.name,"kind":item.kind,"enabled":!item.disabled,
                "access":membership.filter(|_| membership_verified).map(eligible),"model":account.models.get(id),
                "active":active.is_some_and(|scope| &scope.workspace == id)})
                })
                .collect();
            json!({"id":user,"email":account.email,"active":active.is_some(),"enabled":!account.disabled,
            "sessionId":session.and_then(|s| s["sessionId"].as_str()),
            "preferredWorkspace":account.preferred_workspace,"workspaces":workspaces})
        })
        .collect();
    let projects: Vec<_> = project_paths
        .into_iter()
        .map(|(path, name)| {
            json!({"name":name,"allowed":prefs.project_contexts.get(&path),
            "path":crate::utils::normalize_windows_namespace_path(&path.to_string_lossy())})
        })
        .collect();
    let mut profiles = super::profiles::local_profiles(&launch);
    profiles.sort_unstable();
    let profiles: Vec<_> = profiles.iter().map(|id| {
        json!({"id":id,"label":prefs.profile_labels.get(id).cloned().unwrap_or_else(|| format!("Isolated profile {}", &id.to_string()[..8]))})
    }).collect();
    Ok(
        json!({"status":status,"supportsSavedSwitch":saved_switch,"membershipVerified":membership_verified,
        "accounts":accounts,"projects":projects,"models":model_ids,"usage":usage,
        "executionProfile":prefs.execution_profile,"profiles":profiles,
        "profileLoginPending":controller.profile_login.lock().await.is_some()}),
    )
}

fn eligible(workspace: &Value) -> bool {
    workspace["canAccessWithSession"].as_bool() == Some(true)
        && workspace["isDeactivated"].as_bool() != Some(true)
}

fn remember_sessions(prefs: &mut ControllerPreferences, live: &Value, active_user: &str) {
    let supports_saved = live["supportsChatgptAccountSwitching"].as_bool() == Some(true);
    for session in sessions(live) {
        let is_active = session["sessionId"] == live["activeSessionId"];
        if !is_active && !supports_saved {
            continue;
        }
        let Some(user) = session["userId"]
            .as_str()
            .or(is_active.then_some(active_user))
        else {
            continue;
        };
        let profile = prefs.accounts.entry(user.into()).or_default();
        if let Some(email) = session["email"].as_str() {
            profile.email = Some(email.into());
        }
        for workspace in memberships(session) {
            if let Some(id) = workspace["accountId"].as_str() {
                let item = profile.workspaces.entry(id.into()).or_default();
                if let Some(name) = workspace["name"].as_str() {
                    item.name = Some(name.into());
                }
                if let Some(kind) = workspace["kind"].as_str() {
                    item.kind = Some(kind.into());
                }
            }
        }
    }
}

pub(super) async fn switch_scope(
    server: &WorkspaceSession,
    prefs: &ControllerPreferences,
    session_id: &str,
    account_id: &str,
) -> Result<(), String> {
    let list = listed_sessions(server).await?;
    let active = list["activeSessionId"].as_str();
    if active != Some(session_id) && list["supportsChatgptAccountSwitching"].as_bool() != Some(true)
    {
        return Err(
            "This Codex installation requires official browser sign-in to change accounts.".into(),
        );
    }
    let account = sessions(&list)
        .find(|row| row["sessionId"].as_str() == Some(session_id))
        .ok_or("The saved Codex session is unavailable. Sign in through Codex.")?;
    if !memberships(account)
        .any(|workspace| workspace["accountId"].as_str() == Some(account_id) && eligible(workspace))
    {
        return Err(
            "Codex did not report access to this workspace for the selected session.".into(),
        );
    }
    let user = account["userId"].as_str().unwrap_or(session_id);
    if let Some(reason) = prefs.disabled_context(user, account_id) {
        return Err(reason.into());
    }
    let response = rpc(
        server,
        "accountSession/switch",
        json!({
            "sessionId":session_id,"accountId":account_id,"allowBrowserLogin":false
        }),
    )
    .await?;
    if response["authUrl"].is_string() {
        return Err("Codex requires browser sign-in for this session.".into());
    }
    let after = listed_sessions(server).await?;
    if after["activeSessionId"].as_str() != Some(session_id)
        || !sessions(&after).any(|row| {
            row["sessionId"].as_str() == Some(session_id)
                && row["selectedWorkspaceAccountId"].as_str() == Some(account_id)
        })
    {
        return Err("Codex did not confirm the requested session and workspace.".into());
    }
    Ok(())
}
