import { useCallback, useEffect, useRef, useState, type FormEvent } from "react";
import { openUrl } from "@tauri-apps/plugin-opener";
import { SettingsSection } from "@/features/design-system/components/settings/SettingsPrimitives";
import {
  connectWorkspace, editDiscoveryProvider, editIntegration, getDiscoveryProviders,
  getIntegrationRegistry, getIntegrations, getWorkspacePreferences, listWorkspaces, runCodexLogin, switchControllerWorkspace,
} from "@services/tauri";
import { subscribeAppServerEvents } from "@services/events";
import type { WorkspaceInfo } from "@/types";
import type { ControllerEnvironment, IntegrationInventory, IntegrationKind, ProviderEdit, ProviderStatus, RememberedIntegration, WorkspacePreferences } from "./types";
import "./controller.css";

const groups: Array<[IntegrationKind, string]> = [
  ["plugin", "Installed plugins"], ["skill", "Skills"], ["mcp", "MCP servers"], ["app", "ChatGPT connected apps"],
];
const rememberedKind: Record<RememberedIntegration["kind"], string> = {
  app: "Connected app", plugin: "Plugin", skill: "Skill", mcp: "MCP server",
  github: "GitHub account", drive: "Google Drive remote", dropbox: "Dropbox remote",
};

const dependencyInstall = [
  ["codex", "Codex", "https://learn.chatgpt.com/docs/windows/windows-app"],
  ["git", "Git", "https://git-scm.com/install"],
  ["githubCli", "GitHub CLI · independent GitHub access", "https://cli.github.com/"],
  ["rclone", "rclone · Google Drive and Dropbox", "https://rclone.org/install/#windows"],
] as const;

export function IntegrationsPage() {
  const [workspaces, setWorkspaces] = useState<WorkspaceInfo[]>([]);
  const [workspaceId, setWorkspaceId] = useState("");
  const [inventory, setInventory] = useState<IntegrationInventory | null>(null);
  const [accounts, setAccounts] = useState<ControllerEnvironment["accounts"]>(null);
  const [preferences, setPreferences] = useState<WorkspacePreferences | null>(null);
  const [providers, setProviders] = useState<ProviderStatus | null>(null);
  const [remembered, setRemembered] = useState<RememberedIntegration[]>([]);
  const [registryError, setRegistryError] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const identityVersion = useRef(0);
  const registryVersion = useRef(0);
  const refreshRegistry = useCallback(async () => {
    const revision = ++registryVersion.current;
    try {
      const entries = await getIntegrationRegistry();
      if (revision !== registryVersion.current) return;
      setRemembered(entries);
      setRegistryError("");
    } catch (failure) {
      if (revision === registryVersion.current) setRegistryError(String(failure));
    }
  }, []);
  useEffect(() => {
    let active = true;
    void refreshRegistry();
    void listWorkspaces().then((items) => {
      if (!active) return;
      setWorkspaces(items);
      setWorkspaceId((items.find((item) => item.connected) ?? items[0])?.id ?? "");
    }).catch((failure) => { if (active) setError(String(failure)); });
    return () => { active = false; registryVersion.current += 1; };
  }, [refreshRegistry]);

  useEffect(() => subscribeAppServerEvents((event) => {
    const method = event.message.method;
    if (method === "account/updated" || method === "account/login/completed") {
      identityVersion.current += 1;
      setInventory(null);
      setAccounts(null);
      setPreferences(null);
    } else if (event.workspace_id === workspaceId
      && (method === "app/list/updated" || method === "skills/changed" || method === "mcpServer/oauthLogin/completed")) {
      setInventory(null);
    }
  }), [workspaceId]);

  const refresh = async () => {
    await connectWorkspace(workspaceId);
    const revision = identityVersion.current;
    const discovery = await getIntegrations(workspaceId);
    void refreshRegistry();
    if (identityVersion.current !== revision) return;
    setInventory(discovery.inventory);
    setAccounts(discovery.accounts);
    setPreferences(null);
    if (discovery.accounts?.activeSessionId) {
      const current = await getWorkspacePreferences(workspaceId);
      if (identityVersion.current === revision) setPreferences(current);
    }
  };
  const act = async (operation: () => Promise<void>) => {
    setError("");
    setBusy(true);
    try { await operation(); } catch (failure) { setError(String(failure)); }
    finally { setBusy(false); }
  };
  const session = accounts?.sessions.find((item) => item.sessionId === accounts.activeSessionId);
  const refreshProviders = async () => {
    setProviders(await getDiscoveryProviders());
    await refreshRegistry();
  };
  const providerAction = (edit: ProviderEdit) => void act(async () => {
    await editDiscoveryProvider(edit);
    await refreshProviders();
  });
  const authorizeCloud = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const form = new FormData(event.currentTarget);
    providerAction({
      action: "cloudLogin",
      kind: form.get("provider") === "drive" ? "drive" : "dropbox",
      name: String(form.get("connection") ?? "").trim(),
    });
  };
  const addServer = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const values = new FormData(event.currentTarget);
    void act(async () => {
      await editIntegration(workspaceId, {
        action: "addHttps", name: String(values.get("name") ?? "").trim(), url: String(values.get("url") ?? "").trim(),
      });
      await refresh();
    });
  };

  return (
    <SettingsSection title="Integrations" subtitle="Manage Codex capabilities and connections for the selected project.">
      <div className="controller-environment">
        <section className="controller-list" aria-label="Recovery requirements">
          <div className="controller-list-row">
            <h3>Recovery requirements</h3>
            <button type="button" className="ghost" disabled={busy} onClick={() => void act(refreshProviders)}>Check recovery tools</button>
          </div>
          {dependencyInstall.map(([key, label, url]) => (
            <div key={key} className="controller-list-row">
              <span>{label}{providers && (providers.dependencies[key] ? " · Available" : " · Setup needed")}</span>
              {(!providers || !providers.dependencies[key]) && (
                <button type="button" className="ghost" disabled={busy}
                  aria-label={`Open official installer for ${label}`}
                  onClick={() => void act(() => openUrl(url))}>Get installer</button>
              )}
            </div>
          ))}
          <p className="settings-help">Restart the controller after installing a tool that updates your PATH.</p>
        </section>
        <label>Local project
          <select value={workspaceId} disabled={busy} onChange={(event) => {
            identityVersion.current += 1;
            setWorkspaceId(event.target.value);
            setInventory(null);
            setAccounts(null);
            setPreferences(null);
          }}>
            {!workspaces.length && <option value="">Add a project to use integrations</option>}
            {workspaces.map((item) => <option key={item.id} value={item.id}>{item.name}</option>)}
          </select>
        </label>
        <div className="controller-actions">
          <button type="button" className="primary" disabled={!workspaceId || busy} onClick={() => void act(refresh)}>
            {busy ? "Working…" : "Refresh integrations"}
          </button>
          <button type="button" className="ghost" disabled={!workspaceId || busy} onClick={() => void act(async () => {
            await connectWorkspace(workspaceId);
            const login = await runCodexLogin(workspaceId);
            await openUrl(login.authUrl);
          })}>Sign in to Codex</button>
        </div>
        {session && <label>{session.email || "ChatGPT workspace"}
          <select value={session.selectedWorkspaceAccountId ?? ""} disabled={busy} onChange={(event) => {
            const next = event.target.value;
            setInventory(null);
            void act(async () => {
              await switchControllerWorkspace(workspaceId, session.sessionId, next);
              await refresh();
            });
          }}>
            <option value="" disabled>Choose a workspace</option>
            {session.workspaces.map((item) => <option key={item.accountId} value={item.accountId}>{item.name || "Personal workspace"}</option>)}
          </select>
        </label>}
        {session && preferences && <form className="controller-form" key={`${session.sessionId}:${preferences.accountId}`} onSubmit={(event) => {
          event.preventDefault();
          const form = new FormData(event.currentTarget);
          const revision = identityVersion.current;
          void act(async () => {
            const updated = await getWorkspacePreferences(workspaceId, {
              accountId: preferences.accountId,
              preferWorkspace: form.has("preferredWorkspace"),
              model: String(form.get("model") ?? "") || null,
            });
            if (identityVersion.current === revision) setPreferences(updated);
          });
        }}>
          <label><input type="checkbox" name="preferredWorkspace" defaultChecked={preferences.preferredWorkspace === preferences.accountId} /> Use this workspace for autonomous objectives</label>
          <label>Preferred model for this workspace
            <select name="model" defaultValue={preferences.model ?? ""} disabled={busy}>
              <option value="">Use the Codex configuration and eligible default</option>
              {preferences.model && !preferences.models.includes(preferences.model) && <option value={preferences.model}>{preferences.model} (currently unavailable)</option>}
              {preferences.models.map((model) => <option key={model} value={model}>{model}</option>)}
            </select>
          </label>
          {preferences.model && !preferences.models.includes(preferences.model) && <p className="settings-help">The saved model is currently unavailable. Autonomous objectives will use an eligible model.</p>}
          {preferences.preferredWorkspace && preferences.preferredWorkspace !== preferences.accountId && <p className="settings-help">Select your preferred workspace before running autonomous objectives.</p>}
          <button type="submit" className="ghost" disabled={busy}>Save workspace preferences</button>
        </form>}
        {error && <div role="alert" className="controller-error">{error}</div>}
        <details className="controller-list">
          <summary>Remembered integrations{remembered.length > 0 && ` · ${remembered.length}`}</summary>
          <p className="settings-help">Past discoveries on this device. Refresh the active Codex workspace or check independent connections for current access.</p>
          {registryError && <p role="status">{registryError}</p>}
          {!registryError && !remembered.length && <p>No integrations remembered yet.</p>}
          {remembered.map((item) => <div key={item.key} className="controller-list-row">
            <div>
              <strong>{item.name}</strong>
              <div className="settings-help">{rememberedKind[item.kind]} · {item.scope}</div>
            </div>
            <span className="settings-help">{[
              item.enabled === null ? null : item.enabled ? "Enabled" : "Disabled",
              item.available === null ? null : item.available ? "Available" : "Unavailable",
              item.status,
              `Seen ${new Date(item.lastSeen * 1000).toLocaleDateString()}`,
            ].filter(Boolean).join(" · ")}</span>
          </div>)}
        </details>
        {inventory && (
          <>
            {inventory.unavailable.length > 0 && <p role="status">Unavailable · {inventory.unavailable.join(", ")}</p>}
            {groups.map(([kind, label]) => {
              const rows = inventory.items.filter((item) => item.kind === kind);
              return <section key={kind} aria-label={label} className="controller-list">
                <h3>{label}</h3>
                {kind === "app" && <button type="button" className="ghost"
                  onClick={() => void act(() => openUrl("https://chatgpt.com/apps"))}>Manage in ChatGPT</button>}
                {!rows.length && <p>No entries returned.</p>}
                {rows.map((item, index) => <div key={item.id + ":" + index} className="controller-list-row">
                  <div><strong>{item.name}</strong>
                    <div className="settings-help">{[
                      item.enabled === null ? null : item.enabled ? "Enabled" : "Disabled",
                      item.accessible === null ? null : item.accessible ? "Available in this workspace" : "Unavailable in this workspace",
                      item.status,
                    ].filter(Boolean).join(" · ")}</div>
                  </div>
                  <div className="controller-actions">
                    {item.editable && item.enabled !== null && <button type="button" className="ghost" disabled={busy}
                      aria-label={`${item.enabled ? "Disable" : "Enable"} ${item.name}`}
                      onClick={() => void act(async () => {
                        await editIntegration(workspaceId, { action: "toggle", kind, id: item.id, enabled: !item.enabled });
                        await refresh();
                      })}>{item.enabled ? "Disable" : "Enable"}</button>}
                    {item.oauth && item.enabled && <button type="button" className="ghost" disabled={busy}
                      aria-label={`Connect ${item.name}`}
                      onClick={() => void act(() => editIntegration(workspaceId, { action: "connect", name: item.id }))}>
                      Connect
                    </button>}
                  </div>
                </div>)}
              </section>;
            })}
            <form className="controller-form" onSubmit={addServer}>
              <label>MCP server name <input name="name" required maxLength={64} /></label>
              <label>HTTPS endpoint <input name="url" type="url" required placeholder="https://example.com/mcp" /></label>
              <button type="submit" className="ghost" disabled={busy}>Add MCP server</button>
            </form>
          </>
        )}
        <section className="controller-list" aria-label="Independent discovery connections">
          <h3>Independent discovery connections</h3>
          <p>Use these to browse approved backup folders and GitHub repositories. Their authorizations are managed by rclone and GitHub CLI.</p>
          <div className="controller-actions">
            <button type="button" className="ghost" disabled={busy} onClick={() => void act(refreshProviders)}>Check connections</button>
            <button type="button" className="ghost" disabled={busy || providers?.dependencies.githubCli === false}
              onClick={() => providerAction({ action: "githubLogin" })}>Authorize GitHub CLI</button>
          </div>
          <p className="settings-help">GitHub may ask you to paste the one-time code copied to the clipboard. Selecting an account changes the active account in GitHub CLI.</p>
          {providers?.registryWarning && <p role="status">{providers.registryWarning}</p>}
          {providers && ("Err" in providers.github
            ? <p>{providers.github.Err}</p>
            : providers.github.Ok.map((account) => <div key={account.login} className="controller-list-row">
              <span>{account.login} · {account.state === "success" ? "Connected" : "Authorization needed"} {account.active && "· Active"}</span>
              {!account.active && <button type="button" className="ghost" disabled={busy || account.state !== "success"}
                onClick={() => providerAction({ action: "githubSwitch", login: account.login })}>Select account</button>}
            </div>))}
          {providers && (["drive", "dropbox"] as const).map((kind) => {
            const result = providers[kind];
            return <div key={kind}>{kind === "drive" ? "Google Drive" : "Dropbox"} · {
              "Err" in result ? result.Err : result.Ok.length ? result.Ok.join(", ") : "No configured connections"
            }</div>;
          })}
          <form className="controller-form" onSubmit={authorizeCloud}>
            <label>Cloud provider <select name="provider"><option value="drive">Google Drive</option><option value="dropbox">Dropbox</option></select></label>
            <label>New connection name <input name="connection" required maxLength={64} /></label>
            <button type="submit" className="ghost" disabled={busy || providers?.dependencies.rclone === false}>Authorize in browser</button>
          </form>
        </section>
      </div>
    </SettingsSection>
  );
}
