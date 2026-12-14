import { useEffect, useState, type FormEvent } from "react";
import { openUrl } from "@tauri-apps/plugin-opener";
import { SettingsSection } from "@/features/design-system/components/settings/SettingsPrimitives";
import {
  connectWorkspace, editIntegration, getControllerEnvironment, getIntegrations,
  listWorkspaces, runCodexLogin, switchControllerWorkspace,
} from "@services/tauri";
import { subscribeAppServerEvents } from "@services/events";
import type { WorkspaceInfo } from "@/types";
import type { ControllerEnvironment, IntegrationInventory, IntegrationKind } from "./types";
import "./controller.css";

const groups: Array<[IntegrationKind, string]> = [
  ["plugin", "Installed plugins"], ["skill", "Skills"], ["mcp", "MCP servers"], ["app", "ChatGPT connected apps"],
];

export function IntegrationsPage() {
  const [workspaces, setWorkspaces] = useState<WorkspaceInfo[]>([]);
  const [workspaceId, setWorkspaceId] = useState("");
  const [inventory, setInventory] = useState<IntegrationInventory | null>(null);
  const [environment, setEnvironment] = useState<ControllerEnvironment | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  useEffect(() => {
    let active = true;
    void listWorkspaces().then((items) => {
      if (!active) return;
      setWorkspaces(items);
      setWorkspaceId((items.find((item) => item.connected) ?? items[0])?.id ?? "");
    }).catch((failure) => { if (active) setError(String(failure)); });
    return () => { active = false; };
  }, []);

  useEffect(() => subscribeAppServerEvents((event) => {
    if (event.workspace_id !== workspaceId) return;
    const method = event.message.method;
    if (method === "account/updated" || method === "account/login/completed") {
      setInventory(null);
      setEnvironment(null);
    }
  }), [workspaceId]);

  const refresh = async () => {
    await connectWorkspace(workspaceId);
    const [current, account] = await Promise.all([
      getIntegrations(workspaceId), getControllerEnvironment(workspaceId),
    ]);
    setInventory(current);
    setEnvironment(account);
  };
  const act = async (operation: () => Promise<void>) => {
    setError("");
    setBusy(true);
    try { await operation(); } catch (failure) { setError(String(failure)); }
    finally { setBusy(false); }
  };
  const session = environment?.accounts?.sessions.find((item) => item.sessionId === environment.accounts?.activeSessionId);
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
        <label>Local project
          <select value={workspaceId} disabled={busy} onChange={(event) => {
            setWorkspaceId(event.target.value);
            setInventory(null);
            setEnvironment(null);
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
        {error && <div role="alert" className="controller-error">{error}</div>}
        {inventory && (
          <>
            {inventory.unavailable.length > 0 && <p role="status">Unavailable · {inventory.unavailable.join(", ")}</p>}
            {groups.map(([kind, label]) => {
              const rows = inventory.items.filter((item) => item.kind === kind);
              return <section key={kind} aria-label={label} className="controller-list">
                <h3>{label}</h3>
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
      </div>
    </SettingsSection>
  );
}
