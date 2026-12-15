use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::controller_core::rpc;
use super::integration_registry::{ObservationScope, Registry};
use crate::backend::app_server::WorkspaceSession;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Integration {
    id: String,
    name: String,
    kind: &'static str,
    enabled: Option<bool>,
    accessible: Option<bool>,
    editable: bool,
    oauth: bool,
    status: Option<String>,
}

fn str_field<'a>(item: &'a Value, key: &str) -> Option<&'a str> {
    item.get(key).and_then(Value::as_str)
}

fn row(item: &Value, id: &str, kind: &'static str, editable: bool) -> Option<Integration> {
    Some(Integration {
        id: str_field(item, id)?.to_owned(),
        name: str_field(item, "name")
            .or_else(|| str_field(item, "runtimeName"))
            .or_else(|| str_field(item, id))?
            .to_owned(),
        kind,
        enabled: item
            .get("enabled")
            .or_else(|| item.get("isEnabled"))
            .and_then(Value::as_bool),
        accessible: item
            .get("isAccessible")
            .or_else(|| item.get("callable"))
            .and_then(Value::as_bool),
        editable,
        oauth: false,
        status: None,
    })
}

#[derive(Serialize)]
pub(crate) struct Inventory {
    items: Vec<Integration>,
    unavailable: Vec<&'static str>,
}

impl Inventory {
    pub(crate) fn registry_unavailable(&mut self, reason: &'static str) {
        self.unavailable.push(reason);
    }

    pub(crate) fn remember(&self, registry: &mut Registry, scope: &ObservationScope) {
        for item in &self.items {
            let status = match (item.kind, item.status.as_deref()) {
                ("mcp", Some("oAuth" | "oauth")) => Some("OAuth"),
                ("mcp", Some("bearerToken")) => Some("Bearer token authentication"),
                ("mcp", Some("notLoggedIn")) => Some("Sign-in needed"),
                ("mcp", Some("unsupported")) => Some("OAuth unavailable"),
                ("mcp", _) if item.editable => Some("Configured server"),
                _ => None,
            };
            registry.observe(scope, item.kind, &item.id, &item.name, item.enabled, item.accessible, status);
        }
    }
}

pub(crate) async fn inventory(
    server: &WorkspaceSession,
    cwd: &str,
    include_apps: bool,
) -> Inventory {
    let (plugins, skills, status, config, apps) = tokio::join!(
        rpc(server, "plugin/installed", json!({"cwds":[cwd]})),
        rpc(server, "skills/list", json!({"cwds":[cwd]})),
        rpc(
            server,
            "mcpServerStatus/list",
            json!({"limit":100, "detail":"toolsAndAuthOnly"})
        ),
        rpc(server, "config/read", json!({"cwd":cwd})),
        async {
            if !include_apps {
                return None;
            }
            tokio::time::timeout(
                std::time::Duration::from_secs(45),
                server.request_result("app/installed", json!({"forceRefresh":true})),
            )
            .await
            .ok()
            .and_then(Result::ok)
        },
    );
    let mut result = Inventory {
        items: Vec::new(),
        unavailable: Vec::new(),
    };
    match plugins {
        Ok(v) => result.items.extend(
            v["marketplaces"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|m| m["plugins"].as_array().into_iter().flatten())
                .filter(|p| p["installed"].as_bool() == Some(true))
                .filter_map(|p| row(p, "id", "plugin", p["remotePluginId"].is_null())),
        ),
        Err(_) => result.unavailable.push("plugins"),
    }
    match skills {
        Ok(v) => result.items.extend(
            v["data"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|bucket| bucket["skills"].as_array().into_iter().flatten())
                .filter_map(|skill| row(skill, "path", "skill", skill["scope"] != "system")),
        ),
        Err(_) => result.unavailable.push("skills"),
    }
    let status = status.ok();
    if let Some(servers) = config
        .as_ref()
        .ok()
        .and_then(|v| v.pointer("/config/mcp_servers"))
        .and_then(Value::as_object)
    {
        result.items.extend(servers.iter().map(|(name, settings)| {
            let auth = status
                .as_ref()
                .and_then(|response| response["data"].as_array())
                .and_then(|rows| {
                    rows.iter()
                        .find(|row| row["name"] == name.as_str() && row["environmentId"].is_null())
                })
                .and_then(|row| str_field(row, "authStatus"));
            Integration {
                id: name.clone(),
                name: name.clone(),
                kind: "mcp",
                enabled: Some(settings["enabled"].as_bool().unwrap_or(true)),
                accessible: None,
                editable: true,
                oauth: settings["url"].is_string()
                    && matches!(auth, Some("notLoggedIn" | "oAuth" | "oauth")),
                status: auth.map(str::to_string),
            }
        }));
    }
    if let Some(status) = status {
        let bundled: Vec<_> = status["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|server| {
                server["name"].as_str().is_some_and(|name| {
                    !result
                        .items
                        .iter()
                        .any(|row| row.kind == "mcp" && row.id == name)
                })
            })
            .filter_map(|v| {
                let mut row = row(v, "name", "mcp", false)?;
                row.status = str_field(v, "authStatus").map(str::to_owned);
                Some(row)
            })
            .collect();
        result.items.extend(bundled);
        if !status["nextCursor"].is_null() {
            result.unavailable.push("additional MCP statuses");
        }
    } else {
        result.unavailable.push("MCP connection status");
    }
    if config.is_err() {
        result.unavailable.push("MCP configuration");
    }
    if !include_apps {
        return result;
    }
    match apps {
        Some(v) if v["apps"].is_array() => {
            result.items.extend(
                v["apps"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|a| row(a, "id", "app", false)),
            )
        }
        _ => match tokio::time::timeout(
            std::time::Duration::from_secs(45),
            server.request_result("app/list", json!({"limit":100})),
        )
        .await
        {
            Ok(Ok(v)) => {
                result.items.extend(
                    v["data"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|a| a["isAccessible"].as_bool() == Some(true))
                        .filter_map(|a| row(a, "id", "app", false)),
                );
                if !v["nextCursor"].is_null() {
                    result.unavailable.push("additional apps");
                }
            }
            _ => result.unavailable.push("connected apps"),
        },
    }
    result
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
pub(crate) enum IntegrationEdit {
    Toggle {
        kind: String,
        id: String,
        enabled: bool,
    },
    AddHttps {
        name: String,
        url: String,
    },
    Connect {
        name: String,
    },
}

fn key_segment(value: &str) -> Result<String, String> {
    if value.is_empty() || value.len() > 300 || value.chars().any(|c| c.is_control()) {
        return Err("Invalid integration identifier.".into());
    }
    Ok(format!(
        "\"{}\"",
        value.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

fn public_https(url: &str) -> Result<reqwest::Url, String> {
    let url = reqwest::Url::parse(url).map_err(|_| "Enter a valid HTTPS MCP endpoint.")?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(
            "Use an HTTPS endpoint without embedded credentials, query or fragment.".into(),
        );
    }
    Ok(url)
}

async fn write_config(server: &WorkspaceSession, key: String, value: Value) -> Result<(), String> {
    let reply = rpc(
        server,
        "config/batchWrite",
        json!({
            "edits": [{"keyPath": key, "value": value, "mergeStrategy": "replace"}],
            "reloadUserConfig": true,
        }),
    )
    .await?;
    if reply["status"] == "okOverridden" {
        return Err(
            "The effective setting is controlled by a higher-priority Codex policy.".into(),
        );
    }
    Ok(())
}

pub(crate) async fn edit(
    server: &WorkspaceSession,
    cwd: &str,
    edit: IntegrationEdit,
) -> Result<Option<String>, String> {
    match edit {
        IntegrationEdit::Toggle { kind, id, enabled } => {
            let items = inventory(server, cwd, false).await.items;
            if !items
                .iter()
                .any(|row| row.kind == kind && row.id == id && row.editable)
            {
                return Err(
                    "The integration is not a configurable entry in the current workspace.".into(),
                );
            }
            match kind.as_str() {
                "plugin" => {
                    write_config(
                        server,
                        format!("plugins.{}.enabled", key_segment(&id)?),
                        json!(enabled),
                    )
                    .await?
                }
                "mcp" => {
                    write_config(
                        server,
                        format!("mcp_servers.{}.enabled", key_segment(&id)?),
                        json!(enabled),
                    )
                    .await?
                }
                "skill" => {
                    let result = rpc(
                        server,
                        "skills/config/write",
                        json!({"path":id, "enabled":enabled}),
                    )
                    .await?;
                    if result["effectiveEnabled"].as_bool() != Some(enabled) {
                        return Err(
                            "The skill's effective setting is controlled by Codex policy.".into(),
                        );
                    }
                }
                _ => return Err("Unsupported integration type.".into()),
            }
        }
        IntegrationEdit::AddHttps { name, url } => {
            if name.is_empty()
                || name.len() > 64
                || !name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
                || name.eq_ignore_ascii_case("codex_apps")
            {
                return Err(
                    "Use a new MCP name with letters, digits, hyphens or underscores.".into(),
                );
            }
            let url = public_https(&url)?;
            let config = rpc(server, "config/read", json!({"cwd":cwd})).await?;
            if config["config"]["mcp_servers"].get(&name).is_some() {
                return Err(
                    "A server with this name exists. Edit its existing Codex configuration.".into(),
                );
            }
            write_config(
                server,
                format!("mcp_servers.{}", key_segment(&name)?),
                json!({"url":url.as_str(), "enabled":true}),
            )
            .await?;
        }
        IntegrationEdit::Connect { name } => {
            let items = inventory(server, cwd, false).await.items;
            if !items.iter().any(|row| {
                row.kind == "mcp"
                    && row.id == name
                    && row.editable
                    && row.oauth
                    && row.enabled == Some(true)
            }) {
                return Err(
                    "Codex did not report independent OAuth for this configured MCP server.".into(),
                );
            }
            let result = rpc(server, "mcpServer/oauth/login", json!({"name":name})).await?;
            let link = result["authorizationUrl"]
                .as_str()
                .ok_or("Codex did not return an authorization URL.")?;
            let url = reqwest::Url::parse(link).map_err(|_| "Invalid OAuth URL.")?;
            if url.scheme() != "https"
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return Err("Codex returned an unsupported OAuth authorization URL.".into());
            }
            return Ok(Some(link.to_owned()));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configuration_paths_are_scoped_and_endpoints_have_no_credentials() {
        assert_eq!(
            key_segment("sample.v2@catalog").unwrap(),
            "\"sample.v2@catalog\""
        );
        assert_eq!(key_segment("a\".b").unwrap(), "\"a\\\".b\"");
        assert!(public_https("https://example.test/mcp").is_ok());
        assert!(public_https("https://user:pass@example.test/mcp").is_err());
        assert!(public_https("https://example.test/mcp?token=secret").is_err());
        assert!(public_https("file:///C:/test").is_err());
    }
}
