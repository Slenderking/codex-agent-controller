use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use futures_util::{stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, State};

use super::{
    account_server, check_shared_account, execution_launch, preferences_path,
    save_account_preferences, ControllerState,
};
use crate::backend::app_server::WorkspaceSession;
use crate::shared::controller_core::{
    model_catalog, queue_identity, rpc, scoped_usage, switch_verified_workspace, workspace_eligible as eligible,
    Launch, WorkspaceIdentity,
};
use crate::shared::controller_store::{
    account_page_preferences_path, read_account_execution_history, read_account_page_preferences,
    read_preferences, ControllerPreferences,
    ProjectContext, SignInBrowser,
};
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
    ArchiveProfile {
        profile: uuid::Uuid,
        archived: bool,
    },
    DeleteProfile {
        profile: uuid::Uuid,
    },
    HideAccount {
        user: String,
        hidden: bool,
    },
    ForgetAccount {
        user: String,
    },
    SignInBrowser {
        browser: SignInBrowser,
    },
    ActivateProfileWorkspace {
        profile: Option<uuid::Uuid>,
        session_id: String,
        workspace: String,
    },
}

struct ObservedSession {
    profile: Option<uuid::Uuid>,
    in_shared_home: bool,
    in_isolated_home: bool,
    session: Value,
    membership_verified: bool,
    authenticated: bool,
    usage: Option<Value>,
}

#[derive(Clone, Copy, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
enum HomeSignInStatus {
    #[default]
    Unverified,
    SignedOut,
    SignedIn,
    OtherAuth,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct HomeSignIn {
    status: HomeSignInStatus,
    email: Option<String>,
}

impl HomeSignIn {
    fn from_read(read: Result<Value, String>) -> Self {
        let Ok(read) = read else { return Self::default() };
        match read.get("account") {
            Some(Value::Null) => Self { status: HomeSignInStatus::SignedOut, email: None },
            Some(account) if account["type"].as_str() == Some("chatgpt") => Self {
                status: HomeSignInStatus::SignedIn,
                email: account["email"].as_str().filter(|email| !email.is_empty()).map(str::to_owned),
            },
            Some(Value::Object(_)) => Self { status: HomeSignInStatus::OtherAuth, email: None },
            _ => Self::default(),
        }
    }
}

const ACCOUNT_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

struct ProfileObservation {
    launch: Launch,
    sign_in: HomeSignIn,
    models: Vec<String>,
    verified: Option<(Value, WorkspaceIdentity, bool, Option<Value>)>,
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

async fn usage_view(
    server: &WorkspaceSession,
    scope: &crate::shared::controller_core::WorkspaceIdentity,
) -> Option<Value> {
    let report = scoped_usage(server, scope).await.ok()??;
    Some(json!({
        "workspace":scope.workspace,"checkedAt":chrono::Utc::now().timestamp(),
        "ordinaryUsageAllowed":report["ordinaryUsageAllowed"],
        "primary":report["rateLimits"]["primary"],"secondary":report["rateLimits"]["secondary"]
    }))
}

fn collect_observations(
    observations: &mut BTreeMap<String, ObservedSession>,
    prefs: &mut ControllerPreferences,
    launch: &Launch,
    list: &Value,
    scope: &crate::shared::controller_core::WorkspaceIdentity,
    membership_verified: bool,
    usage: Option<Value>,
) {
    remember_sessions(prefs, list, &scope.user);
    let account = prefs.accounts.entry(scope.user.clone()).or_default();
    account
        .workspaces
        .entry(scope.workspace.clone())
        .or_default();
    if let Some(profile) = launch.auth_profile {
        prefs.profile_labels.insert(
            profile,
            account
                .email
                .clone()
                .unwrap_or_else(|| "ChatGPT profile".into()),
        );
    }
    let supports_saved = list["supportsChatgptAccountSwitching"].as_bool() == Some(true);
    for session in sessions(list) {
        let authenticated = session["sessionId"].as_str() == Some(&scope.login);
        if !authenticated && !supports_saved {
            continue;
        }
        let Some(user) = session["userId"]
            .as_str()
            .or(authenticated.then_some(&scope.user))
        else {
            continue;
        };
        observations
            .entry(user.to_owned())
            .and_modify(|observed| {
                observed.in_shared_home |= launch.auth_profile.is_none();
                observed.in_isolated_home |= launch.auth_profile.is_some();
            })
            .or_insert_with(|| ObservedSession {
                profile: launch.auth_profile,
                in_shared_home: launch.auth_profile.is_none(),
                in_isolated_home: launch.auth_profile.is_some(),
                session: session.clone(),
                membership_verified,
                authenticated,
                usage: if authenticated { usage.clone() } else { None },
            });
    }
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
    saved_only: Option<bool>,
    selected_only: Option<bool>,
    state: State<'_, AppState>,
    controller: State<'_, ControllerState>,
) -> Result<Value, String> {
    let saved_only = saved_only.unwrap_or(false);
    let selected_only = selected_only.unwrap_or(false);
    if saved_only && edit.is_some() {
        return Err("Saved account discovery cannot change preferences.".into());
    }
    let mut _guard = if edit.is_some() { Some(controller.gate.lock().await) } else { None };
    let path = preferences_path(&state);
    let mut launch = execution_launch(&state).await?;
    let mut prefs = read_preferences(&path)?;
    let mut page_prefs = read_account_page_preferences(&path)?;
    let login_pending = controller.profile_login.lock().await.is_some();
    let mut local_profiles = super::profiles::local_profiles(&launch);
    local_profiles.sort_unstable();
    let profiles: Vec<_> = local_profiles
        .iter()
        .copied()
        .filter(|id| !page_prefs.archived_profiles.contains(id))
        .collect();
    let edit = match edit {
        Some(AccountEdit::SelectProfile { profile }) => {
            if login_pending {
                return Err(
                    "Finish or cancel the pending Codex sign-in before selecting another profile."
                        .into(),
                );
            }
            launch.auth_profile = profile;
            launch.home()?;
            prefs.execution_profile = profile;
            save_account_preferences(&path, &prefs)?;
            let _ = app.emit("controller-context-changed", ());
            return Ok(Value::Null);
        }
        Some(AccountEdit::ArchiveProfile { profile, archived }) => {
            if login_pending {
                return Err(
                    "Finish or cancel the pending Codex sign-in before changing profiles.".into(),
                );
            }
            check_shared_account(&app)?;
            if !local_profiles.contains(&profile) {
                return Err("The isolated Codex profile is unavailable.".into());
            }
            if !archived && page_prefs.signed_out_for_deletion.contains(&profile) {
                return Err("This profile has been signed out for deletion. Finish deleting its files.".into());
            }
            if archived {
                page_prefs.archived_profiles.insert(profile);
                if prefs.execution_profile == Some(profile) {
                    prefs.execution_profile = None;
                    save_account_preferences(&path, &prefs)?;
                    let _ = app.emit("controller-context-changed", ());
                }
            } else {
                page_prefs.archived_profiles.remove(&profile);
            }
            save_account_preferences(&account_page_preferences_path(&path), &page_prefs)?;
            return Ok(Value::Null);
        }
        Some(AccountEdit::DeleteProfile { profile }) => {
            if login_pending {
                return Err("Finish or cancel the pending Codex sign-in before deleting a profile.".into());
            }
            check_shared_account(&app)?;
            if !page_prefs.archived_profiles.contains(&profile)
                || prefs.execution_profile == Some(profile)
            {
                return Err("Archive the isolated profile before deleting it.".into());
            }
            let handle = controller.handle.as_ref().map_err(Clone::clone)?;
            if handle.state().is_some_and(|run| run.auth_profile == Some(profile))
                || handle.queue().items.iter().any(|job| job.auth_profile == Some(profile))
            {
                return Err("A saved project still uses this profile. Keep it archived to preserve that project's conversation and checkpoint.".into());
            }
            let target = super::profiles::isolated_profile_path(&launch, profile)?;
            if let Some(target) = target {
                if !page_prefs.signed_out_for_deletion.contains(&profile) {
                    super::profiles::sign_out_isolated_profile(&state, &launch, profile).await?;
                    page_prefs.signed_out_for_deletion.insert(profile);
                    save_account_preferences(&account_page_preferences_path(&path), &page_prefs)?;
                }
                super::profiles::remove_signed_out_profile(&launch, profile, &target).await?;
            } else if !page_prefs.signed_out_for_deletion.contains(&profile) {
                return Err("Cannot find the isolated profile to verify that it is signed out.".into());
            }
            prefs.profile_labels.remove(&profile);
            page_prefs.archived_profiles.remove(&profile);
            page_prefs.signed_out_for_deletion.remove(&profile);
            save_account_preferences(&path, &prefs)?;
            save_account_preferences(&account_page_preferences_path(&path), &page_prefs)?;
            return Ok(Value::Null);
        }
        Some(AccountEdit::HideAccount { user, hidden }) => {
            check_shared_account(&app)?;
            prefs.accounts.get_mut(&user).ok_or("Unknown account profile.")?.hidden = hidden;
            save_account_preferences(&path, &prefs)?;
            return Ok(Value::Null);
        }
        Some(AccountEdit::SignInBrowser { browser }) => {
            page_prefs.sign_in_browser = browser;
            save_account_preferences(&account_page_preferences_path(&path), &page_prefs)?;
            return Ok(Value::Null);
        }
        Some(AccountEdit::AccountEnabled { user, enabled }) => {
            check_shared_account(&app)?;
            prefs.accounts.get_mut(&user).ok_or("Unknown account profile.")?.disabled = !enabled;
            save_account_preferences(&path, &prefs)?;
            return Ok(Value::Null);
        }
        Some(AccountEdit::WorkspaceEnabled { user, workspace, enabled }) => {
            check_shared_account(&app)?;
            let account = prefs.accounts.get_mut(&user).ok_or("Unknown account profile.")?;
            let item = account
                .workspaces
                .get_mut(&workspace)
                .ok_or("Unknown ChatGPT workspace.")?;
            item.disabled = !enabled;
            if !enabled && account.preferred_workspace.as_ref() == Some(&workspace) {
                account.preferred_workspace = None;
            }
            save_account_preferences(&path, &prefs)?;
            return Ok(Value::Null);
        }
        edit => edit,
    };
    let activating = matches!(&edit, Some(AccountEdit::ActivateProfileWorkspace { .. }));
    if let Some(AccountEdit::ActivateProfileWorkspace {
        profile,
        session_id,
        workspace,
    }) = &edit
    {
        if login_pending {
            return Err("Finish or cancel the pending Codex sign-in before switching.".into());
        }
        check_shared_account(&app)?;
        launch.auth_profile = *profile;
        let server = account_server(&state, &launch).await?;
        let switched = switch_scope(&server, &prefs, session_id, workspace).await;
        server.close_owned().await;
        switched?;
        prefs.execution_profile = *profile;
    }
    let project_paths = projects(&state, &controller).await;
    let mut usage = None;
    let mut model_ids = Vec::new();
    let mut live = Value::Null;
    let mut scope = None;
    let mut membership_verified = false;
    let mut status = if saved_only { "Checking Codex sign-in…" } else { "Unable to verify the current Codex session" };
    let mut observations = BTreeMap::new();
    let mut home_sign_ins = BTreeMap::new();
    if !saved_only {
        let active = observe_profile(&state, launch.clone(), true);
        let other_profiles = async {
            if login_pending || selected_only {
                return Vec::new();
            }
            let account_state: &AppState = &state;
            let probes = std::iter::once(None)
                .chain(profiles.iter().copied().map(Some))
                .filter(|profile| *profile != launch.auth_profile)
                .map(|profile| observe_profile(account_state, Launch {
                    auth_profile: profile, ..launch.clone()
                }, false));
            stream::iter(probes).buffer_unordered(4).collect::<Vec<_>>().await
        };
        let (active, others) = tokio::join!(active, other_profiles);
        if _guard.is_none() {
            // Read-only probes must not delay Resume or local preference edits.
            // Merge discovery into the latest preferences while holding the gate.
            _guard = Some(controller.gate.lock().await);
            prefs = read_preferences(&path)?;
            if prefs.execution_profile != launch.auth_profile {
                return Ok(Value::Null);
            }
            page_prefs = read_account_page_preferences(&path)?;
            local_profiles = super::profiles::local_profiles(&launch);
            local_profiles.sort_unstable();
        }
        // Keep the selected profile first so duplicate identities use its live view.
        for observation in active.into_iter().chain(others.into_iter().flatten()) {
            if observation.launch.auth_profile.is_some_and(|id|
                !local_profiles.contains(&id) || page_prefs.archived_profiles.contains(&id))
            {
                continue;
            }
            let selected = observation.launch.auth_profile == launch.auth_profile;
            if selected && observation.sign_in.status == HomeSignInStatus::SignedOut {
                status = "Signed out";
            }
            home_sign_ins.insert(observation.launch.auth_profile, observation.sign_in);
            if let Some((list, current, verified, limits)) = observation.verified {
                collect_observations(
                    &mut observations, &mut prefs, &observation.launch, &list, &current,
                    verified, limits.clone(),
                );
                if selected {
                    status = "Signed in";
                    membership_verified = verified;
                    usage = limits;
                    model_ids = observation.models;
                    live = list;
                    scope = Some(current);
                }
            }
        }
    }
    if let Some(edit) = edit {
        check_shared_account(&app)?;
        match edit {
            AccountEdit::ActivateProfileWorkspace { .. } => {}
            AccountEdit::ForgetAccount { user } => {
                if login_pending {
                    return Err("Finish or cancel the pending Codex sign-in before removing a remembered account.".into());
                }
                if observations.contains_key(&user) {
                    return Err("Codex still reports a saved session for this account. Refresh the list to manage its connection.".into());
                }
                prefs.forget_account(&user)?;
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
            _ => unreachable!("Local account settings return before live discovery"),
        }
    }
    if !saved_only {
        save_account_preferences(&path, &prefs)?;
    }
    if activating {
        let _ = app.emit("controller-context-changed", ());
    }
    let saved_switch = live["supportsChatgptAccountSwitching"].as_bool();
    let accounts: Vec<_> = prefs
        .accounts
        .iter()
        .map(|(user, account)| {
            let active = scope.as_ref().filter(|scope| &scope.user == user);
            let observed = observations.get(user);
            let session = observed.map(|entry| &entry.session);
            let workspaces: Vec<_> = account
                .workspaces
                .iter()
                .map(|(id, item)| {
                    let membership = session.and_then(|row| {
                        memberships(row)
                            .find(|workspace| workspace["accountId"].as_str() == Some(id))
                    });
                    json!({"id":id,"name":item.name,"kind":item.kind,"enabled":!item.disabled,
                "access":membership.filter(|_| observed.is_some_and(|entry| entry.membership_verified)).map(eligible),"model":account.models.get(id),
                "active":active.is_some_and(|scope| &scope.workspace == id)})
                })
                .collect();
            json!({"id":user,"email":account.email,"active":active.is_some(),"enabled":!account.disabled,"hidden":account.hidden,
            "sessionId":session.and_then(|s| s["sessionId"].as_str()),
            "profile":observed.and_then(|entry| entry.profile),
            "inSharedHome":observed.is_some_and(|entry| entry.in_shared_home),
            "inIsolatedHome":observed.is_some_and(|entry| entry.in_isolated_home),
            "authenticated":observed.is_some_and(|entry| entry.authenticated),
            "usage":observed.and_then(|entry| entry.usage.as_ref()),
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
    let profiles: Vec<_> = local_profiles.iter().chain(page_prefs.signed_out_for_deletion.iter()
        .filter(|id| !local_profiles.contains(id))).map(|id| {
        let sign_in = home_sign_ins.get(&Some(*id));
        let label = sign_in.and_then(|sign_in| sign_in.email.clone())
            .or_else(|| prefs.profile_labels.get(id).cloned())
            .unwrap_or_else(|| format!("Isolated profile {}", &id.to_string()[..8]));
        json!({"id":id,"label":label,"archived":page_prefs.archived_profiles.contains(id),
            "deleting":page_prefs.signed_out_for_deletion.contains(id),"signIn":sign_in})
    }).collect();
    let execution_history = controller
        .catalog_root
        .as_deref()
        .map(read_account_execution_history)
        .unwrap_or_default();
    Ok(
        json!({"status":status,"supportsSavedSwitch":saved_switch,"membershipVerified":membership_verified,
        "accounts":accounts,"projects":projects,"models":model_ids,"usage":usage,
        "executionHistory":execution_history,
        "executionProfile":prefs.execution_profile,"profiles":profiles,"sharedSignIn":home_sign_ins.get(&None),
        "signInBrowser":page_prefs.sign_in_browser,"signInBrowsers":super::profiles::sign_in_browsers(),
        "profileLoginPending":controller.profile_login.lock().await.is_some()}),
    )
}

async fn observe_profile(
    state: &AppState,
    launch: Launch,
    include_models: bool,
) -> Option<ProfileObservation> {
    let server = tokio::time::timeout(ACCOUNT_PROBE_TIMEOUT, account_server(state, &launch))
        .await.ok()?.ok()?;
    let mut observation = ProfileObservation {
        launch, sign_in: HomeSignIn::default(), models: Vec::new(), verified: None,
    };
    let _ = tokio::time::timeout(ACCOUNT_PROBE_TIMEOUT, async {
        observation.sign_in = HomeSignIn::from_read(
            rpc(&server, "account/read", json!({"refreshToken":false})).await,
        );
        if observation.sign_in.status != HomeSignInStatus::SignedIn {
            return;
        }
        let profile = async {
            let fresh = listed_sessions(&server).await;
            let membership_verified = fresh.is_ok();
            let list = match fresh {
                Ok(list) => list,
                Err(_) => rpc(&server, "accountSession/list", json!({})).await.ok()?,
            };
            let current = queue_identity(&server, &observation.launch).await.ok()?;
            if list["activeSessionId"].as_str() != Some(&current.login)
                || !sessions(&list).any(|session| {
                    session["sessionId"].as_str() == Some(&current.login)
                        && session["selectedWorkspaceAccountId"].as_str() == Some(&current.workspace)
                })
            {
                return None;
            }
            let (limits, models) = tokio::join!(usage_view(&server, &current), async {
                if include_models { model_catalog(&server).await.ok() } else { None }
            });
            if queue_identity(&server, &observation.launch).await.ok()?.owner != current.owner {
                return None;
            }
            Some((list, current, membership_verified, limits, models))
        }.await;
        if let Some((list, current, membership_verified, limits, models)) = profile {
            observation.verified = Some((list, current, membership_verified, limits));
            observation.models = models.as_ref().and_then(|value| value["data"].as_array())
                .into_iter().flatten()
                .filter_map(|row| row["model"].as_str().map(str::to_owned))
                .collect();
        }
    }).await;
    server.close_owned().await;
    Some(observation)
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
    if active != Some(session_id) {
        let selected = account["selectedWorkspaceAccountId"]
            .as_str()
            .ok_or("Codex did not report the saved account's selected workspace.")?;
        if selected != account_id {
            switch_verified_workspace(server, session_id, selected).await?;
            let refreshed = listed_sessions(server).await?;
            if !sessions(&refreshed).any(|session| {
                session["sessionId"].as_str() == Some(session_id)
                    && memberships(session).any(|item| {
                        item["accountId"].as_str() == Some(account_id) && eligible(item)
                    })
            }) {
                return Err("The saved account is active, but Codex could not confirm access to the requested workspace.".into());
            }
        }
    }
    switch_verified_workspace(server, session_id, account_id).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_sign_in_distinguishes_a_missing_identity_from_signing_out() {
        let account = HomeSignIn::from_read(Ok(json!({
            "account": {"type":"chatgpt","email":"shared@example.invalid"}
        })));
        assert!(account.status == HomeSignInStatus::SignedIn);
        assert_eq!(account.email.as_deref(), Some("shared@example.invalid"));
        let signed_out = HomeSignIn::from_read(Ok(json!({"account":null})));
        assert!(signed_out.status == HomeSignInStatus::SignedOut);
        let missing = HomeSignIn::from_read(Ok(json!({})));
        assert!(missing.status == HomeSignInStatus::Unverified);
    }

    #[test]
    fn combines_three_accounts_and_keeps_saved_workspace_preferences() {
        let shared = Launch {
            access_mode: "current".into(),
            bin: None,
            args: None,
            preferences: None,
            account_homes: None,
            auth_profile: None,
        };
        let private = Launch {
            auth_profile: Some(uuid::Uuid::new_v4()),
            ..shared.clone()
        };
        let mut prefs = ControllerPreferences::default();
        prefs
            .accounts
            .entry("first".into())
            .or_default()
            .workspaces
            .entry("business".into())
            .or_default()
            .disabled = true;
        let mut observations = BTreeMap::new();
        let session = |user: &str, workspace, workspaces| {
            json!({
                "userId":user,"sessionId":user,"selectedWorkspaceAccountId":workspace,"workspaces":workspaces
            })
        };
        let personal =
            json!({"accountId":"personal","kind":"personal","canAccessWithSession":true});
        let business =
            json!({"accountId":"business","kind":"workspace","canAccessWithSession":true});
        let record = |id: &str, rows| json!({"activeSessionId":id,"supportsChatgptAccountSwitching":true,"sessions":rows});
        let scope = |id: &str, workspace: &str| crate::shared::controller_core::WorkspaceIdentity {
            owner: id.into(),
            label: id.into(),
            login: id.into(),
            user: id.into(),
            workspace: workspace.into(),
            workspace_name: workspace.into(),
            email: None,
        };
        collect_observations(
            &mut observations,
            &mut prefs,
            &shared,
            &record(
                "first",
                vec![
                    session("first", "business", vec![personal.clone(), business]),
                    session("second", "personal", vec![personal.clone()]),
                ],
            ),
            &scope("first", "business"),
            true,
            Some(json!({"workspace":"business"})),
        );
        collect_observations(
            &mut observations,
            &mut prefs,
            &private,
            &record(
                "third",
                vec![
                    session("third", "personal", vec![personal.clone()]),
                    session("first", "personal", vec![personal]),
                ],
            ),
            &scope("third", "personal"),
            true,
            Some(json!({"workspace":"personal"})),
        );
        assert_eq!(observations.len(), 3);
        assert!(observations["first"].in_shared_home && observations["first"].in_isolated_home);
        assert_eq!(observations["first"].profile, None);
        assert!(prefs.accounts["first"].workspaces["business"].disabled);
        assert!(!prefs.accounts["first"].workspaces["personal"].disabled);
        assert!(!prefs.accounts["third"].disabled);
        assert_eq!(observations["third"].profile, private.auth_profile);
        assert!(observations["third"].authenticated);
        assert!(observations["third"].usage.is_some());
        assert!(!observations["second"].authenticated);
        assert!(observations["second"].usage.is_none());
    }
}
