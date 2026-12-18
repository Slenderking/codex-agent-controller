use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tauri::{AppHandle, Emitter, State};
use tauri_plugin_opener::OpenerExt;
use tokio::sync::watch;
use uuid::Uuid;

use super::{
    account_server, account_server_with_events, check_shared_account, execution_launch, preferences_path,
    save_account_preferences, ControllerState,
};
use crate::backend::app_server::WorkspaceSession;
use crate::backend::events::{AppServerEvent, EventSink, TerminalExit, TerminalOutput};
use crate::shared::controller_core::{rpc, Launch};
use crate::shared::controller_store::{read_account_page_preferences, read_preferences, SignInBrowser};
use crate::shared::controller_store::RunPhase;
use crate::state::AppState;

pub(super) struct ProfileLogin {
    id: String,
    server: Arc<WorkspaceSession>,
}

#[derive(Clone)]
struct LoginEvents(watch::Sender<Option<(String, bool)>>);

impl EventSink for LoginEvents {
    fn emit_app_server_event(&self, event: AppServerEvent) {
        let value = event.message;
        if value["method"] == "account/login/completed" {
            if let Some(id) = value
                .pointer("/params/loginId")
                .and_then(serde_json::Value::as_str)
            {
                self.0.send_replace(Some((
                    id.into(),
                    value
                        .pointer("/params/success")
                        .and_then(serde_json::Value::as_bool)
                        == Some(true),
                )));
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
    state: State<'_, AppState>,
    controller: State<'_, ControllerState>,
) -> Result<(), String> {
    let _guard = controller.gate.lock().await;
    let mut pending = controller.profile_login.lock().await;
    if action == "cancel" {
        if let Some(login) = pending.take() {
            end_login(login, true).await;
        }
        return Ok(());
    }
    if pending.is_some() {
        return Err("Finish or cancel the pending Codex sign-in first.".into());
    }
    let path = preferences_path(&state);
    let mut prefs = read_preferences(&path)?;
    let browser = sign_in_program(read_account_page_preferences(&path)?.sign_in_browser)?;
    let mut launch = execution_launch(&state).await?;
    let restoring = action == "signIn"
        && controller.handle.as_ref().is_ok_and(|handle| {
            handle.state().is_some_and(|run| {
                run.phase == RunPhase::WaitingForAuthentication
                    && run.auth_profile == launch.auth_profile
            })
        });
    if !restoring {
        check_shared_account(&app)?;
    }
    if action == "add" {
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
    } else if action != "signIn" && action != "addSaved" {
        return Err("Choose an account sign-in action.".into());
    }
    let (events, mut completion) = watch::channel(None);
    let server = account_server_with_events(&state, &launch, LoginEvents(events)).await?;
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
        let response = if action == "addSaved" {
            rpc(&server, "accountSession/add", json!({})).await?
        } else {
            rpc(&server, "account/login/start", json!({"type":"chatgpt"})).await?
        };
        let id = response["loginId"]
            .as_str()
            .ok_or("Codex did not return a sign-in identifier.")?;
        let url = response["authUrl"]
            .as_str()
            .ok_or("Codex did not return a sign-in link.")?;
        open_sign_in(&app, url, browser.as_deref())?;
        prefs.execution_profile = launch.auth_profile;
        save_account_preferences(&path, &prefs)?;
        Ok::<_, String>(id.to_owned())
    }
    .await;
    let id = match start {
        Ok(id) => id,
        Err(error) => {
            server.close_owned().await;
            return Err(error);
        }
    };
    *pending = Some(ProfileLogin {
        id: id.clone(),
        server,
    });
    let pending = Arc::clone(&controller.profile_login);
    tauri::async_runtime::spawn(async move {
        let result = tokio::time::timeout(Duration::from_secs(600), async {
            loop {
                if let Some((_, success)) = completion
                    .borrow_and_update()
                    .as_ref()
                    .filter(|(candidate, _)| candidate == &id)
                {
                    return *success;
                }
                if completion.changed().await.is_err() {
                    return false;
                }
            }
        })
        .await;
        let mut pending = pending.lock().await;
        if pending.as_ref().is_some_and(|login| login.id == id) {
            if let Some(login) = pending.take() {
                end_login(login, result.is_err()).await;
            }
            let _ = app.emit("controller-profile-login", result.unwrap_or(false));
        }
    });
    Ok(())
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
