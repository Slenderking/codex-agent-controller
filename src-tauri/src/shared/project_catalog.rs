use std::io::{Cursor, Read};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;

use super::process_core::tokio_command;

const LIST_BYTES: u64 = 2 * 1024 * 1024;
pub(super) const ARCHIVE_BYTES: u64 = 96 * 1024 * 1024;
pub(super) const EXPANDED_BYTES: u64 = 256 * 1024 * 1024;
const NOTES_BYTES: u64 = 4 * 1024 * 1024;
pub(super) const HISTORY_BYTES: u64 = 64 * 1024 * 1024;
const MAX_PROJECTS: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum SourceKind {
    Local,
    Drive,
    Dropbox,
    ConnectedDrive,
    ConnectedDropbox,
    Github,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectSource {
    pub kind: SourceKind,
    pub location: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum AssetKind {
    Repository,
    Archive,
    Conversation,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectAsset {
    pub kind: AssetKind,
    pub name: String,
    pub reference: String,
    pub modified: i64,
    pub revision: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RecoveryDraft {
    pub repository: PathBuf,
    pub source_revision: String,
    #[serde(skip)]
    pub baseline: String,
    pub objective: String,
    pub decisions: Vec<String>,
    pub unfinished: Vec<String>,
    pub evidence: Vec<String>,
}

pub(super) fn slug(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 100
        && !value.starts_with('-')
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
        && value != "."
        && value != ".."
}

fn remote_path(value: &str) -> bool {
    !value.is_empty()
        && value.len() < 1024
        && value.split('/').all(|segment| {
            !segment.is_empty()
                && segment != "."
                && segment != ".."
                && !segment
                    .chars()
                    .any(|c| c.is_control() || matches!(c, ':' | '\\' | '*' | '?' | '[' | ']'))
        })
}

impl ProjectSource {
    pub(crate) fn connected_history(&self) -> bool {
        matches!(self.kind, SourceKind::ConnectedDrive | SourceKind::ConnectedDropbox)
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        let valid = match self.kind {
            SourceKind::Local => Path::new(&self.location).is_absolute(),
            SourceKind::Github => slug(&self.location) && self.account.as_deref().is_none_or(slug),
            SourceKind::ConnectedDrive => {
                self.account.is_none() && connected_drive_folder(&self.location).is_some()
            }
            SourceKind::ConnectedDropbox => {
                self.account.is_none()
                    && self.location.strip_prefix('/').is_some_and(remote_path)
            }
            SourceKind::Drive | SourceKind::Dropbox => self
                .location
                .split_once(':')
                .is_some_and(|(remote, folder)| slug(remote) && remote_path(folder)),
        };
        if valid {
            Ok(())
        } else {
            Err("Enter a valid folder path, Google Drive folder URL, Dropbox folder path, rclone remote, or GitHub owner.".into())
        }
    }
}

pub(super) fn provider_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 200
        && value.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

pub(super) fn connected_drive_folder(value: &str) -> Option<String> {
    let url = reqwest::Url::parse(value).ok()?;
    if url.scheme() != "https"
        || url.host_str() != Some("drive.google.com")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return None;
    }
    let folder = url.path().strip_prefix("/drive/folders/")?;
    provider_id(folder).then(|| folder.to_owned())
}

// Bytes from the provider go only to this reader. Credentials remain with
// the provider tool and no provider diagnostics are sent to the webview.
fn provider_executable(program: &str) -> Option<PathBuf> {
    let executable = if cfg!(windows) {
        format!("{program}.exe")
    } else {
        program.to_owned()
    };
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .filter(|directory| directory.is_absolute())
            .map(|directory| directory.join(&executable))
            .find(|candidate| candidate.is_file())
    })
}

fn provider_command(program: &str) -> Result<tokio::process::Command, String> {
    let path = provider_executable(program)
        .ok_or_else(|| format!("Install {program} and add it to PATH to use this source."))?;
    let mut command = tokio_command(path);
    command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    if program == "gh" {
        command
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_HOST", "github.com")
            .env_remove("GH_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_ENTERPRISE_TOKEN")
            .env_remove("GITHUB_ENTERPRISE_TOKEN");
    }
    Ok(command)
}

async fn capture(program: &str, args: &[&str], max: u64) -> Result<Vec<u8>, String> {
    let task = async {
        let mut command = provider_command(program)?;
        command.args(args).stdout(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|_| format!("Install {program} and add it to PATH to use this source."))?;
        let stdout = child.stdout.take().ok_or("Cannot read provider output.")?;
        let mut result = Vec::new();
        stdout
            .take(max + 1)
            .read_to_end(&mut result)
            .await
            .map_err(|_| "Cannot read provider output.")?;
        if result.len() as u64 > max {
            return Err("The provider result exceeds the import limit.".into());
        }
        if !child.wait().await.is_ok_and(|status| status.success()) {
            return Err(format!("{program} could not access the selected source. Check its existing login and permissions."));
        }
        Ok(result)
    };
    tokio::time::timeout(Duration::from_secs(90), task)
        .await
        .map_err(|_| "The provider did not respond in time.")?
}

#[derive(Serialize, Deserialize)]
pub(crate) struct GithubAccount {
    login: String,
    active: bool,
    state: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProviderStatus {
    github: Result<Vec<GithubAccount>, String>,
    drive: Result<Vec<String>, String>,
    dropbox: Result<Vec<String>, String>,
    dependencies: RecoveryDependencies,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) registry_warning: Option<&'static str>,
}

impl ProviderStatus {
    pub(crate) fn remember(&self, registry: &mut super::integration_registry::Registry) {
        use super::integration_registry::ObservationScope;
        if let Ok(accounts) = &self.github {
            let scope = ObservationScope::independent("GitHub CLI");
            for account in accounts {
                registry.observe(&scope, "github", &account.login, &account.login, None,
                    Some(account.state == "success"), None);
            }
        }
        let scope = ObservationScope::independent("rclone");
        for (kind, remotes) in [("drive", &self.drive), ("dropbox", &self.dropbox)] {
            if let Ok(remotes) = remotes {
                for remote in remotes {
                    registry.observe(&scope, kind, remote, remote, None, None, Some("Configured remote"));
                }
            }
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RecoveryDependencies {
    codex: bool,
    git: bool,
    github_cli: bool,
    rclone: bool,
}

async fn github_accounts() -> Result<Vec<GithubAccount>, String> {
    let bytes = capture(
        "gh",
        &[
            "auth",
            "status",
            "--hostname",
            "github.com",
            "--json",
            "hosts",
            "--jq",
            "(.hosts[\"github.com\"] // []) | map({login,active,state})",
        ],
        LIST_BYTES,
    )
    .await?;
    let accounts: Vec<GithubAccount> =
        serde_json::from_slice(&bytes).map_err(|_| "Cannot read GitHub CLI accounts.")?;
    Ok(accounts
        .into_iter()
        .filter(|account| slug(&account.login))
        .collect())
}

async fn list_remotes(kind: Option<&str>) -> Result<Vec<String>, String> {
    let mut args = vec!["listremotes", "--source", "file"];
    if let Some(kind) = kind {
        args.extend(["--type", kind]);
    }
    let bytes = capture("rclone", &args, LIST_BYTES).await?;
    Ok(String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|line| line.trim().strip_suffix(':'))
        .filter(|name| slug(name))
        .map(str::to_owned)
        .collect())
}

pub(crate) async fn providers(codex_bin: Option<String>) -> ProviderStatus {
    let (codex, github, drive, dropbox) = tokio::join!(
        crate::backend::app_server::check_codex_installation(codex_bin),
        github_accounts(),
        list_remotes(Some("drive")),
        list_remotes(Some("dropbox"))
    );
    ProviderStatus {
        github,
        drive,
        dropbox,
        registry_warning: None,
        dependencies: RecoveryDependencies {
            codex: codex.is_ok(),
            git: provider_executable("git").is_some(),
            github_cli: provider_executable("gh").is_some(),
            rclone: provider_executable("rclone").is_some(),
        },
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
pub(crate) enum ProviderEdit {
    GithubLogin,
    GithubSwitch { login: String },
    CloudLogin { kind: SourceKind, name: String },
}

pub(crate) async fn edit_provider(
    edit: ProviderEdit,
    mut open_browser: impl FnMut(&str) -> Result<(), String>,
) -> Result<(), String> {
    match edit {
        ProviderEdit::GithubSwitch { login } => {
            if !github_accounts()
                .await?
                .iter()
                .any(|account| account.login == login)
            {
                return Err("Select a saved GitHub CLI account.".into());
            }
            capture(
                "gh",
                &[
                    "auth",
                    "switch",
                    "--hostname",
                    "github.com",
                    "--user",
                    &login,
                ],
                LIST_BYTES,
            )
            .await?;
        }
        ProviderEdit::GithubLogin => {
            use tokio::io::AsyncBufReadExt;
            let mut child = provider_command("gh")?
                .args([
                    "auth",
                    "login",
                    "--web",
                    "--clipboard",
                    "--hostname",
                    "github.com",
                    "--skip-ssh-key",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|_| "Install GitHub CLI and add it to PATH.")?;
            let stderr = child
                .stderr
                .take()
                .ok_or("Cannot start GitHub's authorization flow.")?;
            let flow = async {
                // Forward only the expected origin for GitHub's browser handoff.
                // The CLI copies its one-time device code and owns token storage.
                let mut lines = tokio::io::BufReader::new(stderr.take(16_384)).lines();
                while let Some(line) = lines
                    .next_line()
                    .await
                    .map_err(|_| "Cannot read GitHub's authorization status.")?
                {
                    if let Some(candidate) = line
                        .split_whitespace()
                        .find(|word| word.starts_with("https://github.com/login/"))
                    {
                        let url = reqwest::Url::parse(candidate)
                            .map_err(|_| "GitHub returned an invalid authorization URL.")?;
                        if url.host_str() == Some("github.com")
                            && url.port().is_none()
                            && url.username().is_empty()
                            && matches!(url.path(), "/login/device" | "/login/oauth/authorize")
                        {
                            open_browser(url.as_str())?;
                        }
                    }
                }
                child
                    .wait()
                    .await
                    .map_err(|_| "GitHub sign-in did not finish.".to_owned())
            };
            if !tokio::time::timeout(Duration::from_secs(300), flow)
                .await
                .map_err(|_| "GitHub sign-in timed out.")??
                .success()
            {
                return Err("GitHub sign-in did not complete. Check the browser and retry.".into());
            }
        }
        ProviderEdit::CloudLogin { kind, name } => {
            let backend = match kind {
                SourceKind::Drive => "drive",
                SourceKind::Dropbox => "dropbox",
                _ => return Err("Select Google Drive or Dropbox.".into()),
            };
            if !slug(&name)
                || list_remotes(None)
                    .await?
                    .iter()
                    .any(|item| item.eq_ignore_ascii_case(&name))
            {
                return Err("Choose a new rclone connection name.".into());
            }
            let mut command = provider_command("rclone")?;
            command.args([
                "config",
                "create",
                &name,
                backend,
                "config_is_local=true",
                "--no-output",
            ]);
            if kind == SourceKind::Drive {
                command.arg("scope=drive.readonly");
            }
            if !tokio::time::timeout(
                Duration::from_secs(300),
                command.stdout(Stdio::null()).status(),
            )
            .await
            .map_err(|_| "Cloud authorization timed out.")?
            .is_ok_and(|status| status.success())
            {
                return Err("Cloud authorization did not complete. Check the provider's browser consent screen.".into());
            }
        }
    }
    Ok(())
}

async fn verify_remote(source: &ProjectSource) -> Result<(), String> {
    let (name, _) = source
        .location
        .split_once(':')
        .ok_or("Select a named remote.")?;
    let kind = if source.kind == SourceKind::Drive {
        "drive"
    } else {
        "dropbox"
    };
    let records = capture(
        "rclone",
        &[
            "listremotes",
            "--name",
            name,
            "--type",
            kind,
            "--source",
            "file",
            "--exact",
        ],
        LIST_BYTES,
    )
    .await?;
    if String::from_utf8_lossy(&records)
        .lines()
        .any(|entry| entry.trim() == format!("{name}:"))
    {
        Ok(())
    } else {
        Err("The named rclone remote is not configured for this provider.".into())
    }
}

pub(crate) async fn discover(source: &ProjectSource) -> Result<Vec<ProjectAsset>, String> {
    source.validate()?;
    let mut assets = match source.kind {
        SourceKind::Local => {
            let source = source.clone();
            tokio::task::spawn_blocking(move || local_assets(Path::new(&source.location)))
                .await
                .map_err(|_| "Local scan stopped.")??
        }
        SourceKind::Github => {
            if source.account.is_none() {
                return Err("Use grouped discovery for a Codex-connected GitHub source.".into());
            }
            let query = "query($owner:String!){viewer{login} repositoryOwner(login:$owner){repositories(first:100,orderBy:{field:PUSHED_AT,direction:DESC}){nodes{nameWithOwner isArchived pushedAt defaultBranchRef{target{oid}}}}}}";
            let output = capture(
                "gh",
                &[
                    "api",
                    "--hostname",
                    "github.com",
                    "graphql",
                    "-f",
                    &format!("query={query}"),
                    "-f",
                    &format!("owner={}", source.location),
                ],
                LIST_BYTES,
            )
            .await?;
            let values: serde_json::Value =
                serde_json::from_slice(&output).map_err(|_| "Invalid GitHub repository list.")?;
            require_github_account(
                source,
                values
                    .pointer("/data/viewer/login")
                    .and_then(serde_json::Value::as_str),
            )?;
            let rows = values
                .pointer("/data/repositoryOwner/repositories/nodes")
                .and_then(serde_json::Value::as_array)
                .ok_or("GitHub did not return this owner's repositories.")?;
            rows.iter()
                .filter_map(|row| {
                    let name = row["nameWithOwner"].as_str()?;
                    let (owner, repo) = name.split_once('/')?;
                    let revision = row["defaultBranchRef"]["target"]["oid"].as_str()?;
                    if !owner.eq_ignore_ascii_case(&source.location)
                        || !slug(repo)
                        || !valid_revision(revision)
                        || row["isArchived"].as_bool() != Some(false)
                    {
                        return None;
                    }
                    Some(ProjectAsset {
                        kind: AssetKind::Archive,
                        name: name.into(),
                        reference: format!("{name}@{revision}"),
                        revision: Some(revision.into()),
                        modified: timestamp(row["pushedAt"].as_str()),
                    })
                })
                .collect()
        }
        SourceKind::Drive | SourceKind::Dropbox => {
            verify_remote(source).await?;
            let output = capture(
                "rclone",
                &[
                    "lsjson",
                    &source.location,
                    "--max-depth",
                    "4",
                    "--files-only",
                    "--include",
                    "*.zip",
                    "--include",
                    "*.jsonl",
                    "--include",
                    "*.json",
                    "--include",
                    "*.md",
                    "--include",
                    "*.txt",
                ],
                LIST_BYTES,
            )
            .await?;
            let values: Vec<serde_json::Value> =
                serde_json::from_slice(&output).map_err(|_| "Invalid cloud backup list.")?;
            values
                .iter()
                .filter_map(|row| {
                    let path = row["Path"].as_str()?;
                    let kind = file_kind(Path::new(path))?;
                    let limit = if kind == AssetKind::Archive {
                        ARCHIVE_BYTES
                    } else {
                        HISTORY_BYTES
                    };
                    if !remote_path(path) || row["Size"].as_u64().unwrap_or(u64::MAX) > limit {
                        return None;
                    }
                    Some(ProjectAsset {
                        kind,
                        name: Path::new(path).file_name()?.to_str()?.into(),
                        reference: path.into(),
                        revision: None,
                        modified: timestamp(row["ModTime"].as_str()),
                    })
                })
                .collect()
        }
        SourceKind::ConnectedDrive | SourceKind::ConnectedDropbox => {
            return Err("Scan this backup folder using a connected Codex workspace.".into());
        }
    };
    assets.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.reference.cmp(&b.reference))
    });
    assets.truncate(MAX_PROJECTS);
    Ok(assets)
}

fn valid_revision(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|c| c.is_ascii_hexdigit())
}

fn require_github_account(source: &ProjectSource, active: Option<&str>) -> Result<(), String> {
    if source
        .account
        .as_deref()
        .zip(active)
        .is_some_and(|(expected, active)| expected.eq_ignore_ascii_case(active))
    {
        Ok(())
    } else {
        Err("Select this source's authorized GitHub CLI account in Integrations.".into())
    }
}

async fn github_current_login() -> Result<String, String> {
    let bytes = capture(
        "gh",
        &["api", "--hostname", "github.com", "user", "--jq", ".login"],
        1024,
    )
    .await?;
    Ok(String::from_utf8_lossy(&bytes).trim().to_owned())
}

pub(super) fn timestamp(value: Option<&str>) -> i64 {
    value
        .and_then(|v| chrono::DateTime::parse_from_rfc3339(v).ok())
        .map(|t| t.timestamp())
        .unwrap_or_default()
}

fn file_kind(path: &Path) -> Option<AssetKind> {
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    if name.ends_with(".zip") {
        return Some(
            if name.contains("conversation")
                || name.contains("chatgpt")
                || name.contains("transcript")
            {
                AssetKind::Conversation
            } else {
                AssetKind::Archive
            },
        );
    }
    if name != "package.json"
        && name != "package-lock.json"
        && (name.contains("conversation")
            || name.contains("transcript")
            || name
                .split(|character: char| !character.is_alphanumeric())
                .any(|part| part == "history")
            || name.contains("backup")
            || name.starts_with("rollout-")
            || name == "project-plan.md"
            || name == "todo.md")
        && [".md", ".txt", ".json", ".jsonl"]
            .iter()
            .any(|ext| name.ends_with(ext))
    {
        return Some(AssetKind::Conversation);
    }
    None
}

fn local_assets(root: &Path) -> Result<Vec<ProjectAsset>, String> {
    let root = root
        .canonicalize()
        .map_err(|_| "Cannot open the local discovery folder.")?;
    let mut pending = vec![(root, 0)];
    let mut assets = Vec::new();
    let mut scanned = 0;
    while let Some((directory, depth)) = pending.pop() {
        if let Some((revision, modified)) = local_revision(&directory) {
            let name = directory
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            assets.push(ProjectAsset {
                kind: AssetKind::Repository,
                name,
                reference: directory.to_string_lossy().into_owned(),
                modified,
                revision: Some(revision),
            });
        }
        for item in std::fs::read_dir(&directory)
            .map_err(|_| "Cannot read a discovery directory.")?
            .flatten()
        {
            scanned += 1;
            if scanned > 10_000 {
                return Err("Select a narrower local discovery folder.".into());
            }
            let path = item.path();
            let name = item.file_name().to_string_lossy().into_owned();
            if path.canonicalize().ok().as_ref() != Some(&path) || name.starts_with('.') {
                continue;
            }
            let Ok(kind) = item.file_type() else { continue };
            if kind.is_dir()
                && depth < 4
                && !["node_modules", "target", "dist", "vendor"].contains(&name.as_str())
            {
                pending.push((path, depth + 1));
            } else if kind.is_file() {
                let Some(kind) = file_kind(&path) else {
                    continue;
                };
                let Some(meta) = item.metadata().ok() else {
                    continue;
                };
                let max = if kind == AssetKind::Archive {
                    ARCHIVE_BYTES
                } else {
                    HISTORY_BYTES
                };
                if meta.len() > max {
                    continue;
                }
                let modified = meta
                    .modified()
                    .ok()
                    .map(|t| chrono::DateTime::<chrono::Utc>::from(t).timestamp())
                    .unwrap_or_default();
                assets.push(ProjectAsset {
                    kind,
                    name,
                    reference: path.to_string_lossy().into_owned(),
                    modified,
                    revision: None,
                });
            }
        }
    }
    Ok(assets)
}

fn local_revision(directory: &Path) -> Option<(String, i64)> {
    if !directory.join(".git").exists() {
        return None;
    }
    let repository = git2::Repository::open(directory).ok()?;
    if repository.is_worktree() || repository.is_bare() {
        return None;
    }
    let commit = repository.head().ok()?.peel_to_commit().ok()?;
    Some((commit.id().to_string(), commit.time().seconds()))
}

pub(super) fn safe_local(source: &ProjectSource, reference: &str) -> Result<PathBuf, String> {
    let root = Path::new(&source.location)
        .canonicalize()
        .map_err(|_| "The discovery folder is unavailable.")?;
    let reference = Path::new(reference);
    let path = reference
        .canonicalize()
        .map_err(|_| "The selected backup is unavailable.")?;
    if !path.starts_with(&root) || path != reference {
        return Err(
            "The selected entry is outside the authorized local folder or was redirected.".into(),
        );
    }
    Ok(path)
}

pub(super) async fn retrieve(
    source: &ProjectSource,
    asset: &ProjectAsset,
    max: u64,
) -> Result<Vec<u8>, String> {
    match source.kind {
        SourceKind::Local => {
            let path = safe_local(source, &asset.reference)?;
            tokio::task::spawn_blocking(move || {
                let mut bytes = Vec::new();
                std::fs::File::open(path)
                    .and_then(|file| file.take(max + 1).read_to_end(&mut bytes))
                    .map_err(|_| "Cannot read the selected backup.")?;
                if bytes.len() as u64 > max {
                    return Err("The selected backup exceeds the import limit.".into());
                }
                Ok(bytes)
            })
            .await
            .map_err(|_| "Local retrieval stopped.")?
        }
        SourceKind::Drive | SourceKind::Dropbox => {
            if !remote_path(&asset.reference) {
                return Err("Invalid backup path.".into());
            }
            verify_remote(source).await?;
            let target = format!("{}/{}", source.location, asset.reference);
            capture(
                "rclone",
                &["cat", &target, "--head", &(max + 1).to_string()],
                max,
            )
            .await
        }
        SourceKind::ConnectedDrive | SourceKind::ConnectedDropbox => {
            Err("Read this backup using its connected Codex workspace.".into())
        }
        SourceKind::Github => {
            let (name, selected_revision) = asset
                .reference
                .rsplit_once('@')
                .ok_or("Select a GitHub commit.")?;
            let (owner, repo) = name.split_once('/').ok_or("Invalid GitHub repository.")?;
            let revision = asset
                .revision
                .as_deref()
                .filter(|v| valid_revision(v))
                .ok_or("GitHub did not report an immutable revision.")?;
            if revision != selected_revision
                || !owner.eq_ignore_ascii_case(&source.location)
                || !slug(repo)
            {
                return Err("Repository is outside the selected GitHub owner.".into());
            }
            let route = format!("repos/{owner}/{repo}/zipball/{revision}");
            require_github_account(source, Some(&github_current_login().await?))?;
            let data = capture("gh", &["api", "--hostname", "github.com", &route], max).await?;
            require_github_account(source, Some(&github_current_login().await?))?;
            Ok(data)
        }
    }
}

pub(crate) async fn recover(
    source: &ProjectSource,
    selected: &str,
    backups: &[(ProjectSource, String)],
    staging_parent: &Path,
    connected: Option<&super::recovery_codex::ConnectedDiscovery<'_>>,
) -> Result<RecoveryDraft, String> {
    let asset = selected_asset(source, selected, false).await?;
    let mut notes = Vec::new();
    for (source, reference) in backups {
        let (backup, bytes) = if source.connected_history() {
            connected
                .ok_or("The connected backup app is unavailable in this workspace.")?
                .read_history(source, reference)
                .await?
        } else {
            let backup = selected_asset(source, reference, true).await?;
            let bytes = retrieve(source, &backup, NOTES_BYTES).await?;
            (backup, bytes)
        };
        let is_zip = backup.name.to_ascii_lowercase().ends_with(".zip");
        let notes_text = tokio::task::spawn_blocking(move || read_backup(bytes, is_zip))
            .await
            .map_err(|_| "Conversation import stopped.")??;
        notes.push((backup, notes_text));
    }
    notes.sort_by_key(|(asset, _)| asset.modified);
    let repository = if asset.kind == AssetKind::Repository {
        safe_local(source, &asset.reference)?
    } else {
        let data = retrieve(source, &asset, ARCHIVE_BYTES).await?;
        let parent = staging_parent.to_path_buf();
        tokio::task::spawn_blocking(move || import_archive(&parent, data))
            .await
            .map_err(|_| "Archive import stopped.")??
    };
    let (_, head) = super::controller_repo::preflight(&repository)?;
    let project_name = asset
        .name
        .rsplit('/')
        .next()
        .unwrap_or(&asset.name)
        .trim_end_matches(".zip")
        .to_ascii_lowercase();
    let mut draft = RecoveryDraft {
        repository,
        source_revision: asset.revision.unwrap_or_else(|| head.clone()),
        baseline: head,
        objective: String::new(),
        decisions: Vec::new(),
        unfinished: Vec::new(),
        evidence: vec![asset.name],
    };
    for (backup, text) in notes {
        if analyze_notes(&mut draft, &text, &project_name) {
            draft.evidence.push(backup.name);
        } else {
            draft
                .evidence
                .push(format!("{} (no matching conversation title)", backup.name));
        }
    }
    Ok(draft)
}

fn read_backup(bytes: Vec<u8>, is_zip: bool) -> Result<String, String> {
    if !is_zip {
        return String::from_utf8(bytes)
            .map_err(|_| "Conversation backups must be UTF-8 encoded.".into());
    }
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes)).map_err(|_| "Invalid conversation ZIP.")?;
    if archive.len() > 25_000 {
        return Err("The conversation ZIP contains too many entries.".into());
    }
    let mut found = None;
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|_| "Cannot inspect the conversation ZIP.")?;
        if entry.is_file()
            && entry.enclosed_name().is_some_and(|path| {
                archive_path(&path)
                    && path
                        .file_name()
                        .is_some_and(|name| name == "conversations.json")
            })
        {
            if found.replace(index).is_some() {
                return Err("The archive contains multiple conversation manifests.".into());
            }
        }
    }
    let entry = archive
        .by_index(found.ok_or("The conversation ZIP needs a conversations.json manifest.")?)
        .map_err(|_| "Cannot open the conversation manifest.")?;
    if entry.size() > NOTES_BYTES {
        return Err("The conversation manifest exceeds the size limit.".into());
    }
    let mut output = String::new();
    entry
        .take(NOTES_BYTES + 1)
        .read_to_string(&mut output)
        .map_err(|_| "Cannot read the conversation manifest as UTF-8.")?;
    if output.len() as u64 > NOTES_BYTES {
        return Err("The conversation manifest exceeds the size limit.".into());
    }
    Ok(output)
}

async fn selected_asset(
    source: &ProjectSource,
    reference: &str,
    is_backup: bool,
) -> Result<ProjectAsset, String> {
    discover(source)
        .await?
        .into_iter()
        .find(|asset| {
            asset.reference == reference && (asset.kind == AssetKind::Conversation) == is_backup
        })
        .ok_or_else(|| "The selected backup or repository is no longer in scope.".into())
}

pub(super) fn archive_path(relative: &Path) -> bool {
    relative.components().all(|part| {
        let Component::Normal(part) = part else {
            return false;
        };
        let Some(part) = part.to_str() else {
            return false;
        };
        let part = part.to_ascii_lowercase();
        let stem = part.split('.').next().unwrap_or_default();
        !part.ends_with(['.', ' '])
            && !part.is_empty()
            && !part.chars().any(|c| {
                c.is_control() || matches!(c, ':' | '\\' | '<' | '>' | '*' | '?' | '|' | '"')
            })
            && !matches!(
                part.as_str(),
                ".git"
                    | ".codex"
                    | ".ssh"
                    | ".aws"
                    | "auth.json"
                    | "credentials.json"
                    | ".env"
                    | ".netrc"
                    | ".npmrc"
            )
            && !part.starts_with("git~")
            && (!part.starts_with(".env.") || part == ".env.example")
            && ![".pem", ".key", ".pfx", ".p12"]
                .iter()
                .any(|extension| part.ends_with(extension))
            && !matches!(stem, "con" | "prn" | "aux" | "nul")
            && !(["com", "lpt"].iter().any(|v| stem.starts_with(v))
                && stem.len() == 4
                && stem.as_bytes()[3].is_ascii_digit())
    })
}

fn import_archive(parent: &Path, data: Vec<u8>) -> Result<PathBuf, String> {
    let root = reserve_snapshot(parent)?;
    let result = unpack_archive(&root, data).and_then(|path| {
        initialize_snapshot(&path)?;
        Ok(path)
    });
    if result.is_err() && root.canonicalize().ok().as_deref() == Some(root.as_path()) {
        let _ = std::fs::remove_dir_all(&root);
    }
    result
}

pub(super) fn unpack_archive(root: &Path, data: Vec<u8>) -> Result<PathBuf, String> {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(data)).map_err(|_| "Select a supported ZIP archive.")?;
    if archive.is_empty() || archive.len() > 25_000 {
        return Err("The archive contains too many or no entries.".into());
    }
    let mut bytes = 0u64;
    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|_| "Cannot read the archive index.")?;
        let path = entry
            .enclosed_name()
            .ok_or("The archive contains an unsafe path.")?;
        if !archive_path(&path) || !(entry.is_file() || entry.is_dir()) {
            return Err("The archive contains links, credential files, repository metadata or unsupported paths.".into());
        }
        bytes = bytes.saturating_add(entry.size());
        if bytes > EXPANDED_BYTES {
            return Err("The expanded ZIP exceeds the import limit.".into());
        }
    }
    extract_snapshot(archive, root)
}

pub(super) fn reserve_snapshot(parent: &Path) -> Result<PathBuf, String> {
    let parent = parent
        .canonicalize()
        .map_err(|_| "The staging parent is unavailable.")?;
    let base = parent.join(".codex-recovered-projects");
    std::fs::create_dir_all(&base).map_err(|_| "Cannot create local project staging.")?;
    if base.canonicalize().ok().as_ref() != Some(&base) {
        return Err("The staging directory was redirected.".into());
    }
    let root = base.join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir(&root).map_err(|_| "Cannot reserve local project staging.")?;
    Ok(root)
}

fn extract_snapshot(
    mut archive: zip::ZipArchive<Cursor<Vec<u8>>>,
    root: &Path,
) -> Result<PathBuf, String> {
    let mut remaining = EXPANDED_BYTES;
    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|_| "Cannot read a ZIP entry.")?;
        let path = entry
            .enclosed_name()
            .ok_or("The archive contains an unsafe path.")?;
        let mut target = root.to_path_buf();
        for name in path.components() {
            target.push(name.as_os_str());
        }
        if entry.is_dir() {
            std::fs::create_dir_all(&target).map_err(|_| "Cannot create archive directory.")?;
        } else {
            std::fs::create_dir_all(target.parent().ok_or("Missing archive parent.")?)
                .map_err(|_| "Cannot create archive directory.")?;
            let mut file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&target)
                .map_err(|_| "The archive contains duplicate paths or a file cannot be created.")?;
            let written = std::io::copy(&mut entry.take(remaining + 1), &mut file)
                .map_err(|_| "Cannot extract archive entry.")?;
            remaining = remaining
                .checked_sub(written)
                .ok_or("The expanded ZIP exceeds the import limit.")?;
        }
    }
    let children: Vec<_> = std::fs::read_dir(root)
        .map_err(|_| "Cannot inspect staged files.")?
        .collect::<Result<_, _>>()
        .map_err(|_| "Cannot inspect staged files.")?;
    let path = if children.len() == 1 && children[0].path().is_dir() {
        children[0].path()
    } else {
        root.to_path_buf()
    };
    Ok(path)
}

pub(super) fn initialize_snapshot(path: &Path) -> Result<(), String> {
    let init = || -> Result<(), git2::Error> {
        let repo = git2::Repository::init(path)?;
        let mut index = repo.index()?;
        index.add_all(["*"], git2::IndexAddOption::FORCE, None)?;
        index.write()?;
        let tree = repo.find_tree(index.write_tree()?)?;
        let author = git2::Signature::now("Codex Agent Controller", "controller@localhost")?;
        repo.commit(
            Some("HEAD"),
            &author,
            &author,
            "Import recovered source snapshot",
            &tree,
            &[],
        )?;
        Ok(())
    };
    init().map_err(|_| "Cannot create a local Git baseline for the staged archive.".into())
}

fn analyze_notes(draft: &mut RecoveryDraft, text: &str, project_name: &str) -> bool {
    let mut lines = Vec::new();
    let is_json = if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
        let conversations = value
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_else(|| std::slice::from_ref(&value));
        let filter_titles = conversations.len() > 1
            && conversations
                .iter()
                .any(|entry| entry["mapping"].is_object());
        let mut selected: Vec<_> = conversations
            .iter()
            .filter(|entry| {
                !filter_titles
                    || entry["title"].as_str().is_some_and(|title| {
                        let title = title.trim().to_ascii_lowercase();
                        !project_name.is_empty()
                            && (title == project_name
                                || title.strip_prefix(project_name).is_some_and(|rest| {
                                    rest.starts_with([':', '—']) || rest.starts_with(" —")
                                }))
                    })
            })
            .collect();
        if filter_titles && selected.is_empty() {
            return false;
        }
        selected.sort_by(|a, b| {
            a["update_time"]
                .as_f64()
                .unwrap_or_default()
                .total_cmp(&b["update_time"].as_f64().unwrap_or_default())
        });
        for conversation in selected {
            if let Some(mapping) = conversation["mapping"].as_object() {
                let mut branch = Vec::new();
                let mut node = conversation["current_node"].as_str();
                while let Some(id) = node {
                    if branch.len() >= mapping.len() {
                        break;
                    }
                    let Some(entry) = mapping.get(id) else {
                        break;
                    };
                    branch.push(entry);
                    node = entry["parent"].as_str();
                }
                for entry in branch.into_iter().rev() {
                    let message = &entry["message"];
                    if matches!(
                        message["author"]["role"].as_str(),
                        Some("user" | "assistant")
                    ) {
                        lines.extend(
                            message["content"]["parts"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(serde_json::Value::as_str)
                                .flat_map(str::lines)
                                .map(str::to_owned),
                        );
                    }
                }
            } else {
                codex_note(conversation, &mut lines);
            }
        }
        true
    } else {
        false
    };
    for line in text.lines().filter(|_| !is_json) {
        // Codex exports may contain tool responses and private metadata. Extract
        // conversation text only from known message fields.
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(line) {
            codex_note(&value, &mut lines);
        } else if !line.trim_start().starts_with(['{', '[']) {
            lines.push(line.to_owned());
        }
    }
    for line in &lines {
        let line = line.trim().trim_start_matches('#').trim();
        let lower = line.to_ascii_lowercase();
        let bounded = || {
            line.chars()
                .filter(|c| !c.is_control())
                .take(350)
                .collect::<String>()
        };
        if lower.starts_with("objective:") || lower.starts_with("goal:") {
            draft.objective = bounded()
                .split_once(':')
                .map(|(_, v)| v.trim().to_owned())
                .unwrap_or_default();
        } else if lower.starts_with("decision:") || lower.starts_with("decided:") {
            let item = bounded();
            if !draft.decisions.contains(&item) {
                draft.decisions.push(item);
            }
        } else if ["todo", "next:", "unfinished:", "- [ ]"]
            .iter()
            .any(|tag| lower.starts_with(tag))
        {
            let item = bounded();
            if !draft.unfinished.contains(&item) {
                draft.unfinished.push(item);
            }
        }
    }
    if draft.decisions.len() > 8 {
        draft.decisions.drain(..draft.decisions.len() - 8);
    }
    if draft.unfinished.len() > 8 {
        draft.unfinished.drain(..draft.unfinished.len() - 8);
    }
    true
}

fn codex_note(value: &serde_json::Value, lines: &mut Vec<String>) {
    let message = value.get("payload").unwrap_or(value);
    if !matches!(message["role"].as_str(), Some("user" | "assistant")) {
        return;
    }
    if let Some(text) = message["content"].as_str() {
        lines.extend(text.lines().map(str::to_owned));
    }
    if let Some(parts) = message["content"].as_array() {
        lines.extend(
            parts
                .iter()
                .filter_map(|part| part["text"].as_str())
                .flat_map(str::lines)
                .map(str::to_owned),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn refuses_credential_paths_traversal_and_ambiguous_remote_syntax() {
        assert!(archive_path(Path::new("source/src/main.rs")));
        assert!(!archive_path(Path::new("source/../outside")));
        assert!(!archive_path(Path::new("source/.git/config")));
        assert!(!archive_path(Path::new("source/notes.md:hidden")));
        assert!(!archive_path(Path::new("source/NUL.txt")));
        assert!(remote_path("backups/Project files"));
        assert!(!remote_path("backups/../private"));
    }

    fn zip_sample(path: &str, data: &[u8]) -> Vec<u8> {
        let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
        archive
            .start_file(path, zip::write::SimpleFileOptions::default())
            .unwrap();
        archive.write_all(data).unwrap();
        archive.finish().unwrap().into_inner()
    }

    #[test]
    fn zip_import_builds_a_clean_repository_and_rejects_escaping_entries() {
        let dir = std::env::temp_dir().join(format!("controller-import-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        assert!(import_archive(&dir, zip_sample("../outside.txt", b"sample source")).is_err());
        assert!(import_archive(&dir, zip_sample("source/.env.local", b"sample source")).is_err());
        assert!(std::fs::read_dir(dir.join(".codex-recovered-projects"))
            .unwrap()
            .next()
            .is_none());
        let repository =
            import_archive(&dir, zip_sample("source/src/main.txt", b"sample source")).unwrap();
        assert_eq!(
            std::fs::read_to_string(repository.join("src/main.txt")).unwrap(),
            "sample source"
        );
        let (repository, revision) = super::super::controller_repo::preflight(&repository).unwrap();
        assert_eq!(revision.len(), 40);
        assert!(repository.starts_with(dir.canonicalize().unwrap()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn extracts_the_current_chatgpt_branch_and_latest_codex_goal() {
        assert_eq!(
            file_kind(Path::new("northstar-history.jsonl")),
            Some(AssetKind::Conversation)
        );
        let mut draft = RecoveryDraft {
            repository: PathBuf::new(),
            source_revision: String::new(),
            baseline: String::new(),
            objective: String::new(),
            decisions: Vec::new(),
            unfinished: Vec::new(),
            evidence: Vec::new(),
        };
        analyze_notes(
            &mut draft,
            r#"{
          "current_node":"active",
          "mapping":{
            "root":{"message":{"author":{"role":"user"},"content":{"parts":["Objective: Old goal"]}}},
            "alt":{"parent":"root","message":{"author":{"role":"user"},"content":{"parts":["Objective: Wrong branch"]}}},
            "active":{"parent":"root","message":{"author":{"role":"assistant"},"content":{"parts":["Decision: Use Rust\nTODO: Add checks"]}}}
          }
        }"#,
            "fixture",
        );
        assert_eq!(draft.objective, "Old goal");
        analyze_notes(&mut draft, concat!(
            "{\"payload\":{\"role\":\"tool\",\"content\":\"Decision: Ignore tool data\"}}\n",
            "{\"payload\":{\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"Goal: Current goal\"}]}}",
        ), "fixture");
        assert_eq!(draft.objective, "Current goal");
        assert_eq!(draft.decisions, ["Decision: Use Rust"]);
        assert_eq!(draft.unfinished, ["TODO: Add checks"]);
    }

    #[test]
    fn selects_related_chats_from_a_zip_without_extracting_unrelated_conversations() {
        let mut draft = RecoveryDraft {
            repository: PathBuf::new(),
            source_revision: String::new(),
            baseline: String::new(),
            objective: String::new(),
            decisions: Vec::new(),
            unfinished: Vec::new(),
            evidence: Vec::new(),
        };
        let zip = zip_sample("export/conversations.json", br#"[
            {"title":"fixture: maintain","current_node":"active","mapping":{"active":{
              "message":{"author":{"role":"user"},"content":{"parts":["Objective: Maintain fixture"]}}
            }}},
            {"title":"Personal","current_node":"private","mapping":{"private":{
              "message":{"author":{"role":"user"},"content":{"parts":["Objective: Keep separate"]}}
            }}}
        ]"#);
        assert_eq!(
            file_kind(Path::new("chatgpt-export.zip")),
            Some(AssetKind::Conversation)
        );
        let notes = read_backup(zip, true).unwrap();
        assert!(!analyze_notes(&mut draft, &notes, "different"));
        assert!(analyze_notes(&mut draft, &notes, "fixture"));
        assert_eq!(draft.objective, "Maintain fixture");
    }

    #[test]
    fn a_github_source_requires_the_explicit_external_account() {
        let source = ProjectSource {
            kind: SourceKind::Github,
            location: "ExampleOrg".into(),
            account: Some("Alice".into()),
        };
        assert!(source.validate().is_ok());
        assert!(require_github_account(&source, Some("alice")).is_ok());
        assert!(require_github_account(&source, Some("Bob")).is_err());
        assert!(require_github_account(&source, None).is_err());
    }
}
