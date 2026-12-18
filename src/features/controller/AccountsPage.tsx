import { useCallback, useEffect, useRef, useState, type FormEvent } from "react";
import { SettingsSection } from "@/features/design-system/components/settings/SettingsPrimitives";
import { subscribeAppServerEvents, subscribeControllerProfileLogin } from "@services/events";
import {
  getControllerAccounts, listWorkspaces, manageControllerProfileLogin, switchControllerWorkspace,
} from "@services/tauri";
import type { AccountEdit, AccountWorkspace, AccountsView, ExecutionContext, SignInBrowser, UsageWindow } from "./types";
import "./controller.css";

const workspaceName = (workspace: AccountWorkspace) =>
  workspace.name || (workspace.kind === "personal" ? "Personal" : "ChatGPT workspace");
const contextKey = ({ user, workspace }: ExecutionContext) => JSON.stringify([user, workspace]);
const browserNames: Record<SignInBrowser, string> = {
  default: "System default", edge: "Microsoft Edge", chrome: "Google Chrome", firefox: "Mozilla Firefox", brave: "Brave",
};

type LocalEdit = Extract<AccountEdit, { action:
  "selectProfile" | "archiveProfile" | "hideAccount" | "signInBrowser" | "accountEnabled" | "workspaceEnabled" }>;

function showLocalEdit(view: AccountsView, edit: LocalEdit): AccountsView {
  switch (edit.action) {
    case "selectProfile":
      return { ...withoutLiveStatus(view), executionProfile: edit.profile };
    case "archiveProfile": {
      const selected = edit.archived && view.executionProfile === edit.profile;
      const next = selected ? showLocalEdit(view, { action: "selectProfile", profile: null }) : view;
      return { ...next, profiles: next.profiles.map((profile) => profile.id === edit.profile
        ? { ...profile, archived: edit.archived } : profile),
        accounts: next.accounts.map((account) => edit.archived && account.profile === edit.profile
          ? { ...account, authenticated: false, sessionId: null, usage: null } : account) };
    }
    case "signInBrowser": return { ...view, signInBrowser: edit.browser };
    case "hideAccount": return { ...view, accounts: view.accounts.map((account) => account.id === edit.user
      ? { ...account, hidden: edit.hidden } : account) };
    case "accountEnabled": return { ...view, accounts: view.accounts.map((account) => account.id === edit.user
      ? { ...account, enabled: edit.enabled } : account) };
    case "workspaceEnabled": return { ...view, accounts: view.accounts.map((account) => account.id === edit.user
      ? { ...account, preferredWorkspace: !edit.enabled && account.preferredWorkspace === edit.workspace
          ? null : account.preferredWorkspace, workspaces: account.workspaces.map((item) => item.id === edit.workspace
          ? { ...item, enabled: edit.enabled } : item) } : account) };
  }
}

function UsageRow({ name, window }: { name: string; window: UsageWindow | null }) {
  if (!window || !Number.isFinite(window.usedPercent)) return null;
  const remaining = Math.max(0, Math.min(100, 100 - window.usedPercent));
  const label = window.windowDurationMins === 300 ? "Five-hour limit"
    : window.windowDurationMins === 10_080 ? "Weekly limit" : name;
  return <div>
    <strong>{label} · {remaining}% remaining</strong>
    {window.resetsAt && <span> · Resets {new Date(window.resetsAt * 1000).toLocaleString()}</span>}
  </div>;
}

function withoutLiveStatus(previous: AccountsView): AccountsView {
  return { ...previous, status: "Checking Codex sign-in…", supportsSavedSwitch: null, membershipVerified: false,
    usage: null, models: [], accounts: previous.accounts.map((account) => ({
      ...account, active: false, sessionId: null, authenticated: false, usage: null,
      workspaces: account.workspaces.map((item) => ({ ...item, active: false, access: null })),
    })) };
}

export function AccountsPage() {
  const [view, setView] = useState<AccountsView | null>(null);
  const [loginWorkspace, setLoginWorkspace] = useState<string | null>(null);
  const [project, setProject] = useState("");
  const [restricted, setRestricted] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [handoff, setHandoff] = useState(false);
  const [loginResult, setLoginResult] = useState("");
  const [addAccountOpen, setAddAccountOpen] = useState(false);
  const [separateStorage, setSeparateStorage] = useState(false);
  const [deleteCandidate, setDeleteCandidate] = useState<string | null>(null);
  const [clock, setClock] = useState(Date.now);
  const revision = useRef(0);
  const refreshing = useRef<number | null>(null);
  const pendingWrites = useRef(Promise.resolve());
  const invalidateRequest = useCallback(() => { revision.current++; }, []);
  const refresh = useCallback(async (edit?: AccountEdit) => {
    const request = ++revision.current;
    try {
      await pendingWrites.current;
      if (request !== revision.current) return;
      refreshing.current = request;
      const current = await getControllerAccounts(edit);
      if (request === revision.current && current) {
        setView(current);
        setHandoff(current.profileLoginPending);
        setClock(Date.now());
        setError("");
      }
    } catch (failure) {
      if (request === revision.current) {
        if (!edit) setView((previous) => {
          const invalidated = previous && withoutLiveStatus(previous);
          return invalidated && { ...invalidated, status: "Refresh required" };
        });
        setError(String(failure));
      }
    } finally {
      if (refreshing.current === request) refreshing.current = null;
    }
  }, []);

  useEffect(() => {
    let active = true;
    void listWorkspaces().then((items) => {
      if (active) setLoginWorkspace((items.find((item) => item.connected) ?? items[0])?.id ?? null);
    }).catch(() => {});
    void refresh();
    const stop = subscribeAppServerEvents(({ message }) => {
      if (message.method === "account/updated" || message.method === "account/login/completed") {
        setView((previous) => previous && withoutLiveStatus(previous));
        void refresh();
      }
    });
    const stopProfileLogin = subscribeControllerProfileLogin((error) => {
      setHandoff(false);
      setLoginResult(error ?? "");
      void refresh();
    });
    const timer = window.setInterval(() => setClock(Date.now()), 15_000);
    return () => { active = false; invalidateRequest(); stop(); stopProfileLogin(); window.clearInterval(timer); };
  }, [invalidateRequest, refresh]);

  useEffect(() => {
    if (busy || handoff) return;
    const timer = window.setInterval(() => { void refresh(); }, 60_000);
    return () => window.clearInterval(timer);
  }, [busy, handoff, refresh]);

  const act = async (operation: () => Promise<void>) => {
    setBusy(true);
    setError("");
    try { await pendingWrites.current; await operation(); } catch (failure) { setError(String(failure)); }
    finally { setBusy(false); }
  };
  const edit = (value: AccountEdit) => void act(() => refresh(value));
  const saveLocal = (change: LocalEdit) => {
    const refreshAfterSave = refreshing.current !== null || change.action === "selectProfile" || change.action === "archiveProfile";
    ++revision.current;
    setError("");
    setView((current) => current && showLocalEdit(current, change));
    pendingWrites.current = pendingWrites.current.then(async () => {
      try {
        await getControllerAccounts(change);
        if (refreshAfterSave) void refresh();
      } catch (failure) {
        void refresh().then(() => setError(String(failure)));
      }
    });
  };
  const signIn = (action: "add" | "cancel") => void act(async () => {
    setLoginResult("");
    await manageControllerProfileLogin(action, action === "add" && separateStorage);
    setAddAccountOpen(false);
    await refresh();
  });
  const deleteProfile = (profile: string) => void act(async () => {
    ++revision.current;
    try {
      await getControllerAccounts({ action: "deleteProfile", profile });
    } catch (failure) {
      await refresh();
      throw failure;
    }
    setView((current) => current && {
      ...current,
      profiles: current.profiles.filter((item) => item.id !== profile),
    });
    setDeleteCandidate(null);
    void refresh();
  });
  const selectedProject = view?.projects.find((item) => item.path === project);
  const contextOptions = (view?.accounts ?? []).flatMap((account) => account.workspaces.map((workspace) => ({
    user: account.id, workspace: workspace.id,
    title: `${account.email ?? "ChatGPT profile"} · ${workspaceName(workspace)}`,
    enabled: !account.hidden && account.enabled && workspace.enabled,
  })));
  const saveProject = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!selectedProject) return;
    const data = new FormData(event.currentTarget);
    const checked = data.getAll("context");
    const allowed = contextOptions.filter((context) => checked.includes(contextKey(context)))
      .map(({ user, workspace }) => ({ user, workspace }));
    edit({ action: "project", project: selectedProject.path, allowed: restricted ? allowed : null });
  };
  const usage = view?.usage;
  const currentUsage = usage && clock - usage.checkedAt * 1000 < 90_000;
  const signInBrowser = view?.signInBrowser ?? "default";
  const signInBrowsers: SignInBrowser[] = view?.signInBrowsers ?? ["default"];

  return <SettingsSection title="Accounts & Workspaces" subtitle="Manage Codex sign-in and choose where the controller may run each project.">
    <div className="controller-environment controller-accounts">
      <label>Codex profile for new queue approvals
        <select value={view?.executionProfile ?? ""} disabled={!view || busy || handoff}
          onChange={(event) => saveLocal({ action: "selectProfile", profile: event.target.value || null })}>
          <option value="">Existing Codex environment</option>
          {view?.profiles.filter((profile) => !profile.archived).map((profile) => <option key={profile.id} value={profile.id}>{profile.label}</option>)}
        </select>
      </label>
      <label>Codex sign-in browser
        <select value={signInBrowser} disabled={!view || busy || handoff}
          onChange={(event) => saveLocal({ action: "signInBrowser", browser: event.target.value as SignInBrowser })}>
          {!signInBrowsers.includes(signInBrowser) && <option value={signInBrowser}>{browserNames[signInBrowser]} (unavailable)</option>}
          {signInBrowsers.map((browser) => <option key={browser} value={browser}>{browserNames[browser]}</option>)}
        </select>
      </label>
      <div className="controller-actions">
        <button type="button" className="ghost" disabled={busy} onClick={() => void refresh()}>Refresh accounts and usage</button>
        <button type="button" className="primary" disabled={!view || busy || handoff || addAccountOpen}
          onClick={() => { setSeparateStorage(false); setAddAccountOpen(true); }}>Add account</button>
      </div>
      {addAccountOpen && <form className="controller-form" onSubmit={(event) => { event.preventDefault(); signIn("add"); }}>
        <p className="settings-help">Use the existing Codex home for conversations, memory and configuration. Codex verifies each account's access.</p>
        <label><span><input type="checkbox" checked={separateStorage} disabled={busy || handoff}
          onChange={(event) => setSeparateStorage(event.target.checked)} /> Use separate Codex storage for this account</span></label>
        {separateStorage && <p className="settings-help">Creates a separate home with its own conversations, memory and configuration. Choose storage when adding an account.</p>}
        <div className="controller-actions">
          <button type="button" className="ghost" disabled={busy || handoff} onClick={() => setAddAccountOpen(false)}>Cancel</button>
          <button type="submit" className="primary" disabled={busy || handoff}>Continue to Codex sign-in</button>
        </div>
      </form>}
      <div>{view?.status ?? "Checking Codex sign-in…"}</div>
      {view?.status === "Signed in" && !view.membershipVerified && <p className="settings-help">Codex could not refresh workspace access. Refresh again before switching workspaces.</p>}
      <p className="settings-help">Isolated profiles have their own Codex history and sign-in. Existing jobs keep their approved profile.</p>
      {Boolean(view?.profiles.length) && <details>
        <summary>Manage isolated profiles</summary>
        <p className="settings-help">Archive a profile to remove it from the selector and keep its sign-in and conversations. Restore it to use it again.</p>
        {view?.profiles.map((profile) => <div key={profile.id}>
          <div className="controller-list-row">
            <span>{profile.label}</span>
            <div className="controller-actions">
              {!profile.deleting && <button type="button" className="ghost" aria-label={`${profile.archived ? "Restore" : "Archive"} ${profile.label}`}
                disabled={busy || handoff} onClick={() => {
                  setDeleteCandidate(null);
                  saveLocal({ action: "archiveProfile", profile: profile.id, archived: !profile.archived });
                }}>
                {profile.archived ? "Restore" : "Archive"}
              </button>}
              {profile.archived && deleteCandidate !== profile.id && <button type="button" className="ghost"
                aria-label={`Permanently delete ${profile.label}`} disabled={busy || handoff}
                onClick={() => setDeleteCandidate(profile.id)}>{profile.deleting ? "Finish deleting" : "Permanently delete"}</button>}
            </div>
          </div>
          {profile.archived && deleteCandidate === profile.id && <div role="group" aria-label={`Confirm deletion of ${profile.label}`}>
            <p>This signs the profile out and permanently deletes its local conversations and configuration.</p>
            <div className="controller-actions">
              <button type="button" className="ghost" disabled={busy} onClick={() => setDeleteCandidate(null)}>Cancel</button>
              <button type="button" className="primary" disabled={busy || handoff} onClick={() => deleteProfile(profile.id)}>Delete profile and data</button>
            </div>
          </div>}
        </div>)}
      </details>}
      <p className="settings-help">Pause the controller and queue before switching context or editing execution permissions.</p>
      {handoff && <div>
        <p>Complete sign-in through Codex, then refresh to confirm the active account.</p>
        <button type="button" className="ghost" disabled={busy} onClick={() => signIn("cancel")}>Cancel sign-in</button>
      </div>}
      {loginResult && <div role="status">{loginResult}</div>}
      {error && <div role="alert" className="controller-error">{error}</div>}
      <section className="controller-list" aria-label="Live usage">
        <h3>Live Codex usage</h3>
        {currentUsage ? <>
          <UsageRow name="Primary limit" window={usage.primary} />
          <UsageRow name="Secondary limit" window={usage.secondary} />
          <div>{usage.ordinaryUsageAllowed === true ? "Included usage available"
            : usage.ordinaryUsageAllowed === false ? "Included usage currently unavailable"
              : "Included usage status unavailable"}</div>
          <div className="settings-help">Active workspace only · Refreshed {new Date(usage.checkedAt * 1000).toLocaleString()}</div>
        </> : <p className="settings-help">{usage ? "Usage is stale. Refresh for the latest reading." : "Usage is unavailable until Codex confirms the active workspace."}</p>}
      </section>
      {view?.accounts.filter((account) => !account.hidden).map((account) => <section key={account.id} className="controller-list" aria-label={account.email ?? "ChatGPT profile"}>
        <h3>{account.email || "ChatGPT profile"}</h3>
        <span>{account.active ? "Authenticated now" : account.authenticated ? "Authenticated in another profile"
          : account.sessionId ? "Saved Codex session · activate to verify" : "Remembered account · authentication unverified here"}</span>
        {account.sessionId && <div className="settings-help">{account.profile ? "Separate Codex home" : "Shared Codex home"}</div>}
        {!account.active && account.usage && <div>
          {clock - account.usage.checkedAt * 1000 < 90_000 ? <>
            <UsageRow name="Primary limit" window={account.usage.primary} />
            <UsageRow name="Secondary limit" window={account.usage.secondary} />
            <div className="settings-help">{account.workspaces.find((item) => item.id === account.usage?.workspace)?.name
              || "Saved workspace"} · Refreshed {new Date(account.usage.checkedAt * 1000).toLocaleString()}</div>
          </> : <span className="settings-help">Usage is stale. Refresh for the latest reading.</span>}
        </div>}
        <label className="controller-consent">
          <span><input type="checkbox" checked={account.enabled} disabled={busy} onChange={(event) => saveLocal({
            action: "accountEnabled", user: account.id, enabled: event.target.checked,
          })} /> Enable account for controller execution</span>
        </label>
        <button type="button" className="ghost" disabled={busy}
          onClick={() => saveLocal({ action: "hideAccount", user: account.id, hidden: true })}>Hide account</button>
        {account.workspaces.map((workspace) => <div key={workspace.id} className="controller-list-row">
          <div>
            <strong>{workspaceName(workspace)}</strong>
            <div className="settings-help">{workspace.kind === "personal" ? "Personal" : "Organization workspace"}
              {workspace.active ? " · Active" : workspace.access === true ? " · Available" : workspace.access === false ? " · Access unavailable" : " · Access unverified"}
            </div>
            {workspace.model && <div>Preferred model · {workspace.model}</div>}
            <label className="controller-consent">
              <span><input type="checkbox" checked={workspace.enabled} disabled={busy} onChange={(event) => saveLocal({
                action: "workspaceEnabled", user: account.id, workspace: workspace.id, enabled: event.target.checked,
              })} /> Enable for controller execution</span>
            </label>
          </div>
          {!workspace.active && account.enabled && workspace.enabled && workspace.access && account.sessionId && <button
            type="button" className="ghost" disabled={busy || handoff} onClick={() => void act(async () => {
              if (!account.sessionId) return;
              if ((account.profile ?? null) !== view.executionProfile) {
                await refresh({ action: "activateProfileWorkspace", profile: account.profile ?? null,
                  sessionId: account.sessionId, workspace: workspace.id });
                return;
              }
              await switchControllerWorkspace(view.executionProfile ? null : loginWorkspace, account.sessionId, workspace.id);
              setView((current) => current && withoutLiveStatus(current));
              await refresh();
            })}>Switch to {workspaceName(workspace)}</button>}
          {workspace.active && workspace.enabled && <form className="controller-form"
            key={`${workspace.model}:${account.preferredWorkspace}`}
            onSubmit={(event) => {
              event.preventDefault();
              const data = new FormData(event.currentTarget);
              edit({ action: "preference", user: account.id, workspace: workspace.id,
                preferred: data.has("preferred"), model: String(data.get("model") ?? "") || null });
            }}>
            <label>Preferred model
              <select name="model" defaultValue={workspace.model ?? ""} disabled={busy}>
                <option value="">Use Codex configuration and eligible default</option>
                {workspace.model && !view.models.includes(workspace.model) &&
                  <option value={workspace.model}>{workspace.model} (unavailable)</option>}
                {view.models.map((model) => <option key={model} value={model}>{model}</option>)}
              </select>
            </label>
            <label><span><input type="checkbox" name="preferred" disabled={busy}
              defaultChecked={account.preferredWorkspace === workspace.id} /> Prefer this workspace for autonomous objectives</span></label>
            <button type="submit" className="ghost" disabled={busy}>Save workspace preferences</button>
          </form>}
        </div>)}
      </section>)}
      {view?.accounts.some((account) => account.hidden) && <details>
        <summary>Hidden accounts</summary>
        <p className="settings-help">Hidden accounts stay signed in. Restore an account to make it eligible for controller execution again.</p>
        {view.accounts.filter((account) => account.hidden).map((account) => <div className="controller-list-row" key={account.id}>
          <span>{account.email || "ChatGPT profile"}</span>
          <button type="button" className="ghost" disabled={busy}
            onClick={() => saveLocal({ action: "hideAccount", user: account.id, hidden: false })}>Restore account</button>
        </div>)}
      </details>}
      <section className="controller-list" aria-label="Project execution permissions">
        <h3>Project execution permissions</h3>
        <label>Project
          <select value={project} disabled={busy} onChange={(event) => {
            const path = event.target.value;
            setProject(path);
            setRestricted(view?.projects.find((item) => item.path === path)?.allowed != null);
          }}>
            <option value="">Select a project</option>
            {view?.projects.map((item) => <option key={item.path} value={item.path}>{item.name} · {item.path}</option>)}
          </select>
        </label>
        {selectedProject && <form key={`${project}:${JSON.stringify(selectedProject.allowed)}`} className="controller-form" onSubmit={saveProject}>
          <div className="controller-path">{selectedProject.path}</div>
          <p className="settings-help">These permissions govern autonomous execution. Queue approval, Git access and sandbox approvals still apply.</p>
          <label><span><input type="checkbox" checked={restricted} disabled={busy}
            onChange={(event) => setRestricted(event.target.checked)} /> Restrict execution to selected accounts and workspaces</span></label>
          {restricted && contextOptions.map((context) => <label key={contextKey(context)}>
            <span><input type="checkbox" name="context" value={contextKey(context)} disabled={busy}
              defaultChecked={selectedProject.allowed?.some((item) => contextKey(item) === contextKey(context))} />
              {" "}{context.title}{!context.enabled && " · Execution disabled"}</span>
          </label>)}
          {restricted && !contextOptions.length && <p>Sign in to discover workspaces. Saving an empty selection blocks execution for this project.</p>}
          <button type="submit" className="ghost" disabled={busy}>Save project permissions</button>
        </form>}
      </section>
    </div>
  </SettingsSection>;
}
