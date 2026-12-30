use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{stream, StreamExt};
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_opener::OpenerExt;
use tokio::sync::watch;
use uuid::Uuid;

use super::{
    account_server, account_server_with_events, check_shared_account, launch, preferences_path,
    save_account_preferences, ControllerState,
};
use crate::backend::app_server::WorkspaceSession;
use crate::backend::events::{AppServerEvent, EventSink, TerminalExit, TerminalOutput};
use crate::shared::controller_core::{rpc, Launch, WorkspaceIdentity};
use crate::shared::controller_store::{
    read_account_page_preferences, read_preferences, ControllerPreferences, SignInBrowser,
};
use crate::state::AppState;

pub(super) struct ProfileLogin {
    id: String,
    server: Arc<WorkspaceSession>,
    new_profile: Launch,
}

#[derive(Clone)]
struct LoginEvents(watch::Sender<Option<(String, Result<(), &'static str>)>>);

impl EventSink for LoginEvents {
    fn emit_app_server_event(&self, event: AppServerEvent) {
        let value = event.message;
        if value["method"] == "account/login/completed" {
            if let Some(id) = value
                .pointer("/params/loginId")
                .and_then(serde_json::Value::as_str)
            {
                let result = if value.pointer("/params/success").and_then(Value::as_bool) == Some(true) {
                    Ok(())
                } else {
                    let error = value.pointer("/params/error").and_then(Value::as_str).unwrap_or_default();
                    Err(if error.to_ascii_lowercase().contains("already signed in") {
                        "That ChatGPT account is already signed in. Choose it in Accounts & Workspaces."
                    } else {
                        "Codex sign-in did not finish. Check the browser message and try again."
                    })
                };
                self.0.send_replace(Some((id.into(), result)));
            }
        }
    }

    fn emit_terminal_output(&self, _: TerminalOutput) {}
    fn emit_terminal_exit(&self, _: TerminalExit) {}
}

#[tauri::command]
pub(crate) async fn controller_profile_login(
    app: AppHandle,
    action: String,
    isolated: Option<bool>,
    expected_user: Option<String>,
    state: State<'_, AppState>,
    controller: State<'_, ControllerState>,
) -> Result<(), String> {
    let _guard = controller.gate.lock().await;
    let mut pending = controller.profile_login.lock().await;
    if action == "cancel" {
        if let Some(login) = pending.take() {
            let launch = login.new_profile.clone();
            end_login(login, true).await;
            discard_new_profile(&state, &launch, &preferences_path(&state)).await;
        }
        return Ok(());
    }
    if pending.is_some() {
        return Err("Finish or cancel the pending Codex sign-in first.".into());
    }
    let path = preferences_path(&state);
    let browser = sign_in_program(read_account_page_preferences(&path)?.sign_in_browser)?;
    let expected_user = match (action.as_str(), expected_user) {
        ("add", None) => None,
        ("reconnect", Some(user)) if read_preferences(&path)?.accounts.contains_key(&user) => {
            Some(user)
        }
        _ => return Err("Select an existing account to reconnect, or choose Add account.".into()),
    };
    check_shared_account(&app)?;
    let mut launch = launch(&state).await;
    if isolated == Some(true) || expected_user.is_some() {
        let id = Uuid::new_v4();
        let root = launch.account_root()?;
        std::fs::create_dir_all(root).map_err(|_| "Cannot open private account storage.")?;
        let home = root.join(id.to_string());
        std::fs::create_dir(&home).map_err(|_| "Cannot create the isolated Codex profile.")?;
        let config = if crate::backend::app_server::standalone_app_server(launch.bin.as_deref()) {
            "cli_auth_credentials_store = \"keyring\"\n[features]\nchatgpt_account_switching = true\nsecret_auth_storage = true\n"
        } else {
            "cli_auth_credentials_store = \"keyring\"\n"
        };
        std::fs::write(home.join("config.toml"), config)
            .map_err(|_| "Cannot configure secure Codex credential storage.")?;
        launch.auth_profile = Some(id);
    }
    let (events, mut completion) = watch::channel(None);
    let server = match account_server_with_events(&state, &launch, LoginEvents(events)).await {
        Ok(server) => server,
        Err(error) => {
            discard_new_profile(&state, &launch, &path).await;
            return Err(error);
        }
    };
    let start = async {
        if launch.auth_profile.is_some() {
            let config = rpc(&server, "config/read", json!({"includeLayers":false})).await?;
            if config
                .pointer("/config/cli_auth_credentials_store")
                .and_then(serde_json::Value::as_str)
                != Some("keyring")
            {
                return Err(
                    "Codex did not confirm secure credential storage for this profile.".into(),
                );
            }
        }
        let response = add_login(&server).await?;
        let id = response["loginId"]
            .as_str()
            .ok_or("Codex did not return a sign-in identifier.")?;
        let url = response["authUrl"]
            .as_str()
            .ok_or("Codex did not return a sign-in link.")?;
        if let Err(error) = open_sign_in(&app, url, browser.as_deref()) {
            let _ = rpc(&server, "account/login/cancel", json!({"loginId":id})).await;
            return Err(error);
        }
        Ok::<_, String>(id.to_owned())
    }
    .await;
    let id = match start {
        Ok(id) => id,
        Err(error) => {
            server.close_owned().await;
            discard_new_profile(&state, &launch, &path).await;
            return Err(error);
        }
    };
    *pending = Some(ProfileLogin {
        id: id.clone(),
        server,
        new_profile: launch.clone(),
    });
    let pending = Arc::clone(&controller.profile_login);
    tauri::async_runtime::spawn(async move {
        let result = tokio::time::timeout(Duration::from_secs(600), async {
            loop {
                if let Some((_, result)) = completion
                    .borrow_and_update()
                    .as_ref()
                    .filter(|(candidate, _)| candidate == &id)
                {
                    return *result;
                }
                if completion.changed().await.is_err() {
                    return Err("The Codex sign-in process ended early.");
                }
            }
        })
        .await;
        let controller = app.state::<ControllerState>();
        let _guard = controller.gate.lock().await;
        let mut pending = pending.lock().await;
        if !pending.as_ref().is_some_and(|login| login.id == id) {
            return;
        }
        let Some(login) = pending.take() else { return };
        let timed_out = result.is_err();
        let mut outcome = result.unwrap_or(Err("Codex sign-in timed out."));
        if launch.auth_profile.is_some() && outcome.is_ok() {
            let state = app.state::<AppState>();
            outcome = check_new_profile(&state, &launch, &login.server, expected_user.as_deref(), &path).await;
        }
        end_login(login, timed_out).await;
        if outcome.is_err() {
            let state = app.state::<AppState>();
            discard_new_profile(&state, &launch, &path).await;
        }
        let _ = app.emit("controller-profile-login", outcome.err());
    });
    Ok(())
}

async fn check_new_profile(
    state: &AppState,
    launch: &Launch,
    server: &WorkspaceSession,
    expected_user: Option<&str>,
    preferences: &Path,
) -> Result<(), &'static str> {
    let identity = crate::shared::controller_core::queue_identity(server, launch)
        .await.map_err(|_| "Codex could not verify the new account.")?;
    let user = identity.user.as_str();
    if expected_user.is_some_and(|expected| expected != user) {
        return Err("You signed in to a different account. Reconnect again and choose the account shown on the card.");
    }
    let probes = std::iter::once(None)
        .chain(local_profiles(launch).into_iter().map(Some))
        .filter(|profile| *profile != launch.auth_profile)
        .map(|auth_profile| Launch { auth_profile, preferences: None, ..launch.clone() });
    let matches = stream::iter(probes.map(|other| async move {
        let Ok(server) = account_server(state, &other).await else { return None };
        let (sessions, account) = tokio::join!(
            rpc(&server, "accountSession/list", json!({})),
            rpc(&server, "account/read", json!({"refreshToken":false})),
        );
        server.close_owned().await;
        let result = existing_login_status(user, &sessions.ok()?, account.as_ref().ok());
        (result != ExistingLoginStatus::Absent).then_some((other.auth_profile, result))
    })).buffered(3).collect::<Vec<_>>().await;
    let page = read_account_page_preferences(preferences).map_err(|_| "Could not read the saved profile settings.")?;
    let matches: Vec<_> = matches.into_iter().flatten().collect();
    if let Some((profile, _)) = matches.iter().find(|(_, status)| *status == ExistingLoginStatus::Authenticated) {
        return Err(if profile.is_some_and(|id| page.archived_profiles.contains(&id)) {
            "This account is signed in to an archived profile. Restore it under Manage isolated profiles."
        } else {
            "This account is already signed in. Select its existing profile in Accounts & Workspaces."
        });
    }
    if matches.iter().any(|(_, status)| *status == ExistingLoginStatus::Unverified) {
        return Err("Codex could not verify an existing saved login for this account. Refresh Accounts & Workspaces and try again.");
    }
    let profile = launch.auth_profile.ok_or("The new isolated profile is missing.")?;
    let mut prefs = read_preferences(preferences).map_err(|_| "Could not read the saved account settings.")?;
    remember_verified_profile(&mut prefs, profile, &identity);
    save_account_preferences(preferences, &prefs)
        .map_err(|_| "Could not save the verified Codex profile.")?;
    Ok(())
}

fn remember_verified_profile(
    prefs: &mut ControllerPreferences,
    profile: Uuid,
    identity: &WorkspaceIdentity,
) {
    let account = prefs.accounts.entry(identity.user.clone()).or_default();
    if let Some(email) = &identity.email {
        account.email = Some(email.clone());
    }
    account.workspaces.entry(identity.workspace.clone()).or_default();
    let label = account.email.clone().unwrap_or_else(|| "ChatGPT profile".into());
    prefs.profile_labels.insert(profile, label);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExistingLoginStatus {
    Absent,
    Authenticated,
    Unverified,
}

fn existing_login_status(user: &str, list: &Value, read: Option<&Value>) -> ExistingLoginStatus {
    let Some(sessions) = list["sessions"].as_array() else { return ExistingLoginStatus::Absent };
    let mut matching = sessions.iter().filter(|session| session["userId"].as_str() == Some(user));
    let Some(first) = matching.next() else { return ExistingLoginStatus::Absent };
    match read.and_then(|read| read.get("account")) {
        Some(Value::Null) => ExistingLoginStatus::Absent,
        Some(account) if account["type"] == "chatgpt" && std::iter::once(first).chain(matching).any(|session| {
            session["sessionId"].as_str().is_some_and(|id| list["activeSessionId"].as_str() == Some(id))
        }) => ExistingLoginStatus::Authenticated,
        _ => ExistingLoginStatus::Unverified,
    }
}

async fn discard_new_profile(state: &AppState, launch: &Launch, preferences: &Path) {
    let Some(profile) = launch.auth_profile else { return };
    let Ok(Some(target)) = isolated_profile_path(launch, profile) else { return };
    let signed_out = sign_out_isolated_profile(state, launch, profile).await.is_ok();
    if signed_out && remove_signed_out_profile(launch, profile, &target).await.is_ok() {
        return;
    }
    if let Ok(mut prefs) = read_account_page_preferences(preferences) {
        prefs.archived_profiles.insert(profile);
        if signed_out {
            prefs.signed_out_for_deletion.insert(profile);
        }
        let path = crate::shared::controller_store::account_page_preferences_path(preferences);
        let _ = save_account_preferences(&path, &prefs);
    }
}

async fn add_login(server: &WorkspaceSession) -> Result<Value, String> {
    let current = rpc(server, "account/read", json!({"refreshToken":false})).await?;
    let sessions = rpc(server, "accountSession/list", json!({})).await;
    if current.get("account") == Some(&Value::Null) {
        if sessions.as_ref().is_ok_and(|list| {
            list["sessions"].as_array().is_some_and(|rows| !rows.is_empty())
        }) {
            return Err("This home still has saved logins. Select an existing login before adding another account.".into());
        }
        return rpc(server, "account/login/start", json!({"type":"chatgpt"})).await;
    }
    let sessions = sessions.map_err(|_| {
        "This Codex runtime cannot add another account to the shared home. Its current login is still active."
    })?;
    if sessions["supportsChatgptAccountSwitching"].as_bool() != Some(true) {
        return Err("The configured Codex runtime does not support additional saved accounts in this home.".into());
    }
    rpc(server, "accountSession/add", json!({})).await.map_err(|error| {
        if sessions["sessions"].as_array().is_some_and(|rows| rows.len() > 1) {
            format!("Codex declined to add a login to this home, which already has {} saved accounts. {error}", sessions["sessions"].as_array().map_or(0, Vec::len))
        } else {
            error
        }
    })
}

#[tauri::command]
pub(crate) fn controller_open_codex_sign_in(
    app: AppHandle,
    state: State<'_, AppState>,
    url: String,
) -> Result<(), String> {
    let prefs = read_account_page_preferences(&preferences_path(&state))?;
    let browser = sign_in_program(prefs.sign_in_browser)?;
    open_sign_in(&app, &url, browser.as_deref())
}

fn open_sign_in(app: &AppHandle, url: &str, browser: Option<&str>) -> Result<(), String> {
    let parsed = reqwest::Url::parse(url).map_err(|_| "Invalid Codex sign-in link.")?;
    if parsed.scheme() != "https"
        || !matches!(parsed.host_str(), Some("auth.openai.com" | "chatgpt.com"))
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err("Codex returned a sign-in link outside the supported OpenAI hosts.".into());
    }
    app.opener().open_url(parsed.as_str(), browser).map_err(|_| {
        "Could not open the selected browser. Check that it is installed or choose System default."
            .into()
    })
}

#[cfg(target_os = "windows")]
fn sign_in_program(browser: SignInBrowser) -> Result<Option<String>, String> {
    use std::path::PathBuf;
    use winreg::{
        enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE},
        RegKey,
    };

    let (executable, relative_path) = match browser {
        SignInBrowser::Default => return Ok(None),
        SignInBrowser::Edge => ("msedge.exe", "Microsoft/Edge/Application/msedge.exe"),
        SignInBrowser::Chrome => ("chrome.exe", "Google/Chrome/Application/chrome.exe"),
        SignInBrowser::Firefox => ("firefox.exe", "Mozilla Firefox/firefox.exe"),
        SignInBrowser::Brave => ("brave.exe", "BraveSoftware/Brave-Browser/Application/brave.exe"),
    };
    let key = format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{executable}");
    let registered = [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE]
        .into_iter()
        .filter_map(|root| {
            let value: String = RegKey::predef(root).open_subkey(&key).ok()?.get_value("").ok()?;
            Some(PathBuf::from(value.trim().trim_matches('"')))
        });
    let standard = ["LOCALAPPDATA", "ProgramFiles", "ProgramFiles(x86)"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(|dir| PathBuf::from(dir).join(relative_path));
    registered
        .chain(standard)
        .find(|path| {
            path.is_absolute() && path.is_file()
                && path.file_name().and_then(|name| name.to_str())
                    .is_some_and(|name| name.eq_ignore_ascii_case(executable))
        })
        .and_then(|path| path.into_os_string().into_string().ok())
        .map(Some)
        .ok_or_else(|| "The selected browser was not found. Choose another browser or System default.".into())
}

#[cfg(not(target_os = "windows"))]
fn sign_in_program(browser: SignInBrowser) -> Result<Option<String>, String> {
    match browser {
        SignInBrowser::Default => Ok(None),
        _ => Err("Choose System default on this platform.".into()),
    }
}

pub(super) fn sign_in_browsers() -> Vec<SignInBrowser> {
    [
        SignInBrowser::Default,
        SignInBrowser::Edge,
        SignInBrowser::Chrome,
        SignInBrowser::Firefox,
        SignInBrowser::Brave,
    ]
    .into_iter()
    .filter(|browser| sign_in_program(*browser).is_ok())
    .collect()
}

async fn end_login(login: ProfileLogin, cancel: bool) {
    if cancel {
        let _ = rpc(
            &login.server,
            "account/login/cancel",
            json!({"loginId":login.id}),
        )
        .await;
    }
    login.server.close_owned().await;
}

pub(super) fn isolated_profile_path(
    launch: &Launch,
    profile: Uuid,
) -> Result<Option<PathBuf>, String> {
    let root = launch
        .account_root()?
        .canonicalize()
        .map_err(|_| "Cannot resolve private account storage.")?;
    let expected = root.join(profile.to_string());
    let metadata = match std::fs::symlink_metadata(&expected) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("Cannot verify the isolated profile directory.".into()),
    };
    let target = expected
        .canonicalize()
        .map_err(|_| "Cannot resolve the isolated profile directory.")?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() || target != expected {
        return Err("The isolated profile directory is redirected or unavailable.".into());
    }
    let shared = Launch {
        auth_profile: None,
        ..launch.clone()
    }
    .home()?;
    let shared = shared.canonicalize().unwrap_or(shared);
    if shared.starts_with(&target) || target.starts_with(&shared) {
        return Err("The isolated profile overlaps the shared Codex home.".into());
    }
    Ok(Some(target))
}

pub(super) async fn sign_out_isolated_profile(
    state: &AppState,
    launch: &Launch,
    profile: Uuid,
) -> Result<(), String> {
    // The account command only calls this for an archived, unused profile.
    let isolated = Launch {
        auth_profile: Some(profile),
        preferences: None,
        ..launch.clone()
    };
    let server = account_server(state, &isolated).await?;
    let logout = async {
        let config = rpc(&server, "config/read", json!({"includeLayers":false})).await?;
        if config
            .pointer("/config/cli_auth_credentials_store")
            .and_then(serde_json::Value::as_str)
            != Some("keyring")
        {
            return Err(
                "Codex did not confirm the isolated profile's secure credential store.".into(),
            );
        }
        rpc(&server, "account/logout", serde_json::Value::Null).await?;
        let account = rpc(&server, "account/read", json!({"refreshToken":false})).await?;
        if account.get("account") != Some(&serde_json::Value::Null) {
            return Err("Codex did not confirm that the isolated profile signed out.".into());
        }
        Ok::<(), String>(())
    }
    .await;
    server.close_owned().await;
    logout
}

pub(super) async fn remove_signed_out_profile(
    launch: &Launch,
    profile: Uuid,
    target: &Path,
) -> Result<(), String> {
    // Windows can briefly retain directory handles after the app-server exits.
    for delay_ms in [0, 250, 750, 1500] {
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        match isolated_profile_path(launch, profile)? {
            None => return Ok(()),
            Some(current) if current == target => {
                if tokio::fs::remove_dir_all(target).await.is_ok() {
                    return Ok(());
                }
            }
            Some(_) => return Err("The isolated profile directory changed. Its files were retained.".into()),
        }
    }
    Err("Codex signed out, but the profile files could not be fully deleted. Close any apps using that folder and retry.".into())
}

pub(super) fn local_profiles(launch: &Launch) -> Vec<Uuid> {
    launch
        .account_root()
        .ok()
        .and_then(|root| std::fs::read_dir(root).ok())
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| Uuid::parse_str(&entry.file_name().to_string_lossy()).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stale_saved_session_does_not_reject_a_successful_reconnect() {
        let list = json!({
            "activeSessionId":"cached",
            "sessions":[{"sessionId":"cached","userId":"target"}],
        });
        assert!(existing_login_status("target", &list, Some(&json!({"account":null}))) == ExistingLoginStatus::Absent);
        assert!(existing_login_status("target", &list, None) == ExistingLoginStatus::Unverified);
        assert!(existing_login_status("target", &list, Some(&json!({"account":{"type":"chatgpt"}}))) == ExistingLoginStatus::Authenticated);
    }

    #[test]
    fn reconnect_registers_the_profile_without_changing_execution_preferences() {
        let mut prefs: ControllerPreferences = serde_json::from_value(json!({
            "target":{"disabled":true,"models":{"business":"preferred"},"workspaces":{"business":{"disabled":true}}}
        })).unwrap();
        let profile = Uuid::new_v4();
        let identity = WorkspaceIdentity {
            owner: "owner".into(), label: "fixture".into(), login: "login".into(),
            user: "target".into(), workspace: "business".into(), workspace_name: "Business".into(),
            email: Some("fixture@example.invalid".into()),
        };
        remember_verified_profile(&mut prefs, profile, &identity);
        assert_eq!(prefs.profile_labels[&profile], "fixture@example.invalid");
        assert_eq!(prefs.execution_profile, None);
        assert!(prefs.accounts["target"].disabled);
        assert!(prefs.accounts["target"].workspaces["business"].disabled);
        assert_eq!(prefs.accounts["target"].models["business"], "preferred");
    }
}
