use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::controller_store::replace;

const REGISTRY_FILE: &str = "integration-registry.json";

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ObservationScope {
    key: String,
    session: String,
    label: String,
}

impl ObservationScope {
    pub(crate) fn codex(sessions: &Value, project: &str, profile: Option<&str>) -> Option<Self> {
        let session_id = sessions["activeSessionId"]
            .as_str()
            .filter(|id| !id.is_empty())?;
        let session = sessions["sessions"]
            .as_array()?
            .iter()
            .find(|row| row["sessionId"].as_str() == Some(session_id))?;
        let account_id = session["selectedWorkspaceAccountId"]
            .as_str()
            .filter(|id| !id.is_empty())?;
        let workspace = session["workspaces"].as_array().and_then(|rows| {
            rows.iter()
                .find(|row| row["accountId"].as_str() == Some(account_id))
        });
        if workspace.is_some_and(|row| row["isDeactivated"].as_bool() == Some(true)) {
            return None;
        }
        let workspace_name = workspace
            .and_then(|row| row["name"].as_str())
            .and_then(label)
            .unwrap_or_else(|| {
                if workspace.is_some_and(|row| row["kind"] == "personal") {
                    "Personal workspace".into()
                } else {
                    "ChatGPT workspace".into()
                }
            });
        let email = session["email"].as_str().and_then(label);
        let project_name = Path::new(project)
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(label);
        let user = session["userId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .unwrap_or(session_id);
        Some(Self {
            key: digest(&json!([user, account_id, project, profile])),
            session: digest(&json!(session_id)),
            label: [Some(workspace_name), email, project_name]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · "),
        })
    }

    pub(super) fn independent(tool: &str) -> Self {
        Self {
            key: tool.into(),
            session: String::new(),
            label: format!("This Windows user · {tool}"),
        }
    }
}

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct Registry {
    entries: BTreeMap<String, RememberedIntegration>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RememberedIntegration {
    key: String,
    kind: String,
    name: String,
    scope: String,
    enabled: Option<bool>,
    available: Option<bool>,
    status: Option<String>,
    last_seen: u64,
}

impl Registry {
    pub(crate) fn load(root: &Path) -> Result<Self, String> {
        match fs::read(root.join(REGISTRY_FILE)) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|_| "The saved integration registry is invalid.".into()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(_) => Err("Cannot read the saved integration registry.".into()),
        }
    }

    pub(crate) fn save(&self, root: &Path) -> Result<(), String> {
        let bytes =
            serde_json::to_vec(self).map_err(|_| "Cannot serialize the integration registry.")?;
        replace(root, &root.join(REGISTRY_FILE), &bytes)
    }

    pub(crate) fn entries(self) -> Vec<RememberedIntegration> {
        let mut entries: Vec<_> = self.entries.into_values().collect();
        entries.sort_by(|a, b| {
            (&a.scope, &a.kind, &a.name, &a.key).cmp(&(&b.scope, &b.kind, &b.name, &b.key))
        });
        entries
    }

    pub(super) fn observe(
        &mut self,
        scope: &ObservationScope,
        kind: &str,
        id: &str,
        name: &str,
        enabled: Option<bool>,
        available: Option<bool>,
        status: Option<&'static str>,
    ) {
        let Some(name) = label(name) else { return };
        let key = digest(&json!([scope.key, kind, id]));
        let last_seen = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.entries.insert(
            key.clone(),
            RememberedIntegration {
                key,
                kind: kind.into(),
                name,
                scope: scope.label.clone(),
                enabled,
                available,
                status: status.map(str::to_owned),
                last_seen,
            },
        );
    }
}

fn digest(value: &Value) -> String {
    format!("{:x}", Sha256::digest(value.to_string()))
}

fn label(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.contains("://") || value.chars().any(char::is_control) {
        return None;
    }
    Some(value.chars().take(180).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(session: &str, user: &str, workspace: &str, name: &str) -> Value {
        json!({
            "activeSessionId":session,
            "sessions":[{
                "sessionId":session, "userId":user, "email":format!("{user}@example.invalid"),
                "selectedWorkspaceAccountId":workspace,
                "workspaces":[{"accountId":workspace, "name":name}]
            }]
        })
    }

    #[test]
    fn retains_distinct_workspaces_and_independent_connections_across_restart() {
        let project = std::env::temp_dir().join("registry-project-fixture");
        let path = project.to_str().unwrap();
        let root =
            std::env::temp_dir().join(format!("integration-registry-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let personal = ObservationScope::codex(
            &account("session-1", "one", "personal", "Personal"),
            path,
            None,
        )
        .unwrap();
        let business = ObservationScope::codex(
            &account("session-1", "one", "business", "Business"),
            path,
            None,
        )
        .unwrap();
        let other_login = ObservationScope::codex(
            &account("session-2", "two", "personal", "Personal"),
            path,
            None,
        )
        .unwrap();
        let provider = ObservationScope::independent("rclone");
        let mut registry = Registry::load(&root).unwrap();
        registry.observe(
            &personal,
            "app",
            "dropbox",
            "Dropbox",
            Some(true),
            Some(true),
            None,
        );
        registry.observe(
            &business,
            "app",
            "dropbox",
            "Dropbox",
            Some(false),
            Some(false),
            None,
        );
        registry.observe(
            &other_login,
            "app",
            "dropbox",
            "Dropbox",
            Some(true),
            Some(false),
            None,
        );
        registry.observe(
            &provider,
            "dropbox",
            "backup",
            "backup",
            None,
            None,
            Some("Configured remote"),
        );
        registry.save(&root).unwrap();
        let mut reopened = Registry::load(&root).unwrap();
        let renewed = ObservationScope::codex(
            &account("replacement-session", "one", "personal", "Personal"),
            path,
            None,
        )
        .unwrap();
        assert_ne!(personal, renewed);
        reopened.observe(
            &renewed,
            "app",
            "dropbox",
            "Dropbox",
            Some(true),
            Some(false),
            None,
        );
        reopened.observe(
            &renewed,
            "skill",
            "private-absolute-skill-path",
            "Build",
            Some(true),
            None,
            None,
        );
        reopened.save(&root).unwrap();
        let contents = fs::read_to_string(root.join(REGISTRY_FILE)).unwrap();
        assert!(!contents.contains("private-absolute-skill-path"));
        assert!(!contents.contains("replacement-session"));
        let rows = Registry::load(&root).unwrap().entries();
        assert_eq!(rows.len(), 5);
        assert!(rows
            .iter()
            .any(|entry| entry.scope.starts_with("Personal · one")
                && entry.name == "Dropbox"
                && entry.available == Some(false)));
        assert!(
            rows.iter()
                .any(|entry| entry.scope.starts_with("Business · one")
                    && entry.enabled == Some(false))
        );
        assert!(rows
            .iter()
            .any(|entry| entry.scope == "This Windows user · rclone" && entry.available.is_none()));
        fs::remove_dir_all(root).unwrap();
    }
}
