import { useCallback, useEffect, useRef, useState, type FormEvent } from "react";
import { SettingsSection } from "@/features/design-system/components/settings/SettingsPrimitives";
import { subscribeAppServerEvents, subscribeControllerProfileLogin } from "@services/events";
import {
  getControllerAccounts, getSavedControllerAccounts, listWorkspaces, manageControllerProfileLogin, reconnectControllerAccount, switchControllerWorkspace,
} from "@services/tauri";
import type { AccountEdit, AccountExecutionHistoryEntry, AccountWorkspace, AccountsView, ExecutionContext, HomeSignIn, SignInBrowser, UsageWindow } from "./types";
import "./controller.css";

const workspaceName = (workspace: AccountWorkspace) =>
  workspace.name || (workspace.kind === "personal" ? "Personal" : "ChatGPT workspace");
const contextKey = ({ user, workspace }: ExecutionContext) => JSON.stringify([user, workspace]);
const browserNames: Record<SignInBrowser, string> = {
  default: "System default", edge: "Microsoft Edge", chrome: "Google Chrome", firefox: "Mozilla Firefox", brave: "Brave",
};

function homeSignInLabel(signIn?: HomeSignIn | null) {
  switch (signIn?.status) {
    case "signedIn": return signIn.email || "ChatGPT signed in";
    case "signedOut": return "Signed out";
    case "otherAuth": return "Non-ChatGPT authentication";
    default: return "Sign-in unverified";
  }
}

function accountHistory(view: AccountsView | null, account: AccountsView["accounts"][number]): AccountExecutionHistoryEntry[] {
  const email = account.email?.toLowerCase();
  return (view?.executionHistory ?? []).filter((entry) =>
    entry.accountId === account.id
      || (Boolean(account.profile) && entry.profileId === account.profile)
      || (Boolean(email) && entry.email?.toLowerCase() === email));
}

function historyWorkspaceName(entry: AccountExecutionHistoryEntry, account: AccountsView["accounts"][number]) {
  const workspace = account.workspaces.find((item) => item.id === entry.workspaceId);
  if (workspace) return workspaceName(workspace);
  if (entry.legacy) return "Workspace not recorded";
  return entry.workspaceName && entry.workspaceName !== entry.workspaceId
    ? entry.workspaceName : "Workspace name unavailable";
}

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
      ...account, active: false, lastSeenConnected: Boolean(account.sessionId || account.lastSeenConnected),
      sessionId: null, authenticated: false, usage: null,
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
  const [rememberedAction, setRememberedAction] = useState<{ user: string; kind: "reconnect" | "forget" } | null>(null);
  const [clock, setClock] = useState(Date.now);
  const revision = useRef(0);
  const refreshing = useRef<number | null>(null);
  const pendingWrites = useRef(Promise.resolve());
  const invalidateRequest = useCallback(() => { revision.current++; }, []);
  const refresh = useCallback(async (edit?: AccountEdit, selectedOnly = false) => {
    const request = ++revision.current;
    try {
      await pendingWrites.current;
      if (request !== revision.current) return;
      refreshing.current = request;
      const current = selectedOnly
        ? await getControllerAccounts(undefined, true)
        : await getControllerAccounts(edit);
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
    void getSavedControllerAccounts().then((saved) => {
      if (active) setView((current) => current ?? saved);
    }).catch(() => {});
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
      if (!error) setRememberedAction((current) => current?.kind === "reconnect" ? null : current);
      void refresh();
    });
    const timer = window.setInterval(() => setClock(Date.now()), 15_000);
    return () => { active = false; invalidateRequest(); stop(); stopProfileLogin(); window.clearInterval(timer); };
  }, [invalidateRequest, refresh]);

  useEffect(() => {
    if (busy || handoff) return;
    const timer = window.setInterval(() => {
      if (refreshing.current === null) void refresh();
    }, 60_000);
    return () => window.clearInterval(timer);
  }, [busy, handoff, refresh]);

  const act = async (operation: () => Promise<void>) => {
    setBusy(true);
    setError("");
    try { await pendingWrites.current; await operation(); } catch (failure) { setError(String(failure)); }
    finally { setBusy(false); }
  };
  const edit = (value: AccountEdit) => void act(() => refresh(value));
  const manageRemembered = (user: string, kind: "reconnect" | "forget") => void act(async () => {
    if (kind === "reconnect") {
      setLoginResult("");
      await reconnectControllerAccount(user);
      setHandoff(true);
      await refresh();
    } else {
      ++revision.current;
      const current = await getControllerAccounts({ action: "forgetAccount", user });
      if (current) {
        setView(current);
        setClock(Date.now());
      }
      setRememberedAction(null);
    }
  });
  const saveLocal = (change: LocalEdit) => {
    const refreshAfterSave = refreshing.current !== null || change.action === "selectProfile" || change.action === "archiveProfile";
    ++revision.current;
    setError("");
    setView((current) => current && showLocalEdit(current, change));
    pendingWrites.current = pendingWrites.current.then(async () => {
      try {
        await getControllerAccounts(change);
        if (refreshAfterSave) void refresh(undefined, change.action === "selectProfile");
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
  const activeAccount = view?.accounts.find((account) => account.active);
  const activeWorkspace = activeAccount?.workspaces.find((workspace) => workspace.active);
  const visibleAccounts = (view?.accounts ?? []).filter((account) => !account.hidden);
  const connectedAccounts = visibleAccounts.filter((account) => account.sessionId || account.lastSeenConnected)
    .sort((first, second) => Number(second.active) - Number(first.active));
  const rememberedAccounts = visibleAccounts.filter((account) => !account.sessionId && !account.lastSeenConnected);
  const hiddenAccounts = view?.accounts.filter((account) => account.hidden) ?? [];
  const isolatedProfiles = view?.profiles.filter((profile) => !profile.archived) ?? [];
  const archivedProfiles = view?.profiles.filter((profile) => profile.archived) ?? [];
  const accountGroups = [
    { title: "Connected accounts", accounts: connectedAccounts },
    { title: "Remembered accounts", accounts: rememberedAccounts },
  ];

  return <SettingsSection title="Accounts & Workspaces" subtitle="Manage Codex sign-in and choose where the controller may run each project.">
    <div className="controller-environment controller-accounts">
      <section className="controller-account-card" aria-label="Codex sign-in and execution">
        <h3>Codex sign-in and execution</h3>
        <div className="controller-account-selectors">
          <label>Codex profile for new queue approvals
            <select value={view?.executionProfile ?? ""} disabled={!view || busy || handoff}
              onChange={(event) => saveLocal({ action: "selectProfile", profile: event.target.value || null })}>
              <option value="">Shared Codex home · {homeSignInLabel(view?.sharedSignIn)}</option>
              {isolatedProfiles.length > 0 && <optgroup label="Isolated profiles">
                {isolatedProfiles.map((profile) => <option key={profile.id} value={profile.id}>
                  {profile.label}{profile.signIn && (profile.signIn.status === "signedIn"
                    ? " · Signed in" : ` · ${homeSignInLabel(profile.signIn)}`)}
                </option>)}
              </optgroup>}
            </select>
          </label>
          <label>Codex sign-in browser
            <select value={signInBrowser} disabled={!view || busy || handoff}
              onChange={(event) => saveLocal({ action: "signInBrowser", browser: event.target.value as SignInBrowser })}>
              {!signInBrowsers.includes(signInBrowser) && <option value={signInBrowser}>{browserNames[signInBrowser]} (unavailable)</option>}
              {signInBrowsers.map((browser) => <option key={browser} value={browser}>{browserNames[browser]}</option>)}
            </select>
          </label>
        </div>
        <div className="controller-actions">
          <button type="button" className="ghost" disabled={busy} onClick={() => void refresh()}>Refresh accounts and usage</button>
          <button type="button" className="primary" disabled={!view || busy || handoff || addAccountOpen}
            onClick={() => {
              setRememberedAction(null);
              setSeparateStorage(false);
              setAddAccountOpen(true);
            }}>Add account</button>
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
        {view?.executionProfile && <div className="settings-help">Shared Codex home · {homeSignInLabel(view.sharedSignIn)}</div>}
        <div className="settings-help">{activeAccount
          ? <>Selected for new approvals: {activeAccount.email || "ChatGPT account"}{activeWorkspace && <> · {workspaceName(activeWorkspace)}</>}</>
          : view?.status ?? "Checking Codex sign-in…"}</div>
        {view?.status === "Signed in" && !view.membershipVerified && <p className="settings-help">Codex could not refresh workspace access. Refresh again before switching workspaces.</p>}
        <p className="settings-help">Pause the controller and queue before switching context or editing execution permissions.</p>
        {handoff && rememberedAction?.kind !== "reconnect" && <div>
          <p>Complete sign-in through Codex, then refresh to confirm the active account.</p>
          <button type="button" className="ghost" disabled={busy} onClick={() => signIn("cancel")}>Cancel sign-in</button>
        </div>}
        {loginResult && !rememberedAction && <div role="status">{loginResult}</div>}
        {error && !rememberedAction && <div role="alert" className="controller-error">{error}</div>}
      </section>
      <section className="controller-account-card" aria-label="Live usage">
        <h3>Live Codex usage</h3>
        {currentUsage ? <>
          {activeAccount && <div>{activeAccount.email || "ChatGPT account"}{activeWorkspace && <> · {workspaceName(activeWorkspace)}</>}</div>}
          <div className="controller-account-usage">
            <UsageRow name="Primary limit" window={usage.primary} />
            <UsageRow name="Secondary limit" window={usage.secondary} />
          </div>
          <div>{usage.ordinaryUsageAllowed === true ? "Included usage available"
            : usage.ordinaryUsageAllowed === false ? "Included usage currently unavailable"
              : "Included usage status unavailable"}</div>
          <div className="settings-help">Active workspace only · Refreshed {new Date(usage.checkedAt * 1000).toLocaleString()}</div>
        </> : <p className="settings-help">{usage ? "Usage is stale. Refresh for the latest reading." : "Usage is unavailable until Codex confirms the active workspace."}</p>}
      </section>
      {Boolean(isolatedProfiles.length || archivedProfiles.length) && <details className="controller-account-card">
        <summary><span>Manage isolated profiles</span> <span className="controller-account-count">
          {isolatedProfiles.length + archivedProfiles.length}
        </span></summary>
        <p className="settings-help">{isolatedProfiles.length} available in the selector · {archivedProfiles.length} archived</p>
        <p className="settings-help">Archive a profile to remove it from the selector and keep its sign-in and conversations. Restore it to use it again.</p>
        {[...isolatedProfiles, ...archivedProfiles].map((profile) => <div key={profile.id}>
          <div className="controller-list-row">
            <div>
              <strong>{profile.label}</strong>
              <div className="settings-help">{profile.deleting ? "Signed out · deletion pending"
                : profile.archived ? "Archived" : profile.signIn?.status === "signedIn" ? "Signed in"
                : homeSignInLabel(profile.signIn)}</div>
            </div>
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
      {view && accountGroups.filter((group) => group.accounts.length || group.title === "Connected accounts").map((group) =>
        <section key={group.title} className="controller-account-group" aria-label={group.title}>
          <h3>{group.title} <span className="controller-account-count">{group.accounts.length}</span></h3>
          {group.title === "Remembered accounts" && <p className="settings-help">{view?.status === "Checking Codex sign-in…"
            ? "Showing saved accounts while Codex verifies sign-in."
            : "These entries keep previously seen workspaces and preferences. Codex did not report a usable saved session during the last check."}</p>}
          {group === accountGroups[0] && connectedAccounts.some((account) => account.lastSeenConnected) &&
            <p className="settings-help">Showing the last account list while sign-in status is checked.</p>}
          {group.title === "Connected accounts" && !group.accounts.length && <p className="settings-help">No verified Codex sessions are visible. Refresh accounts or add an account.</p>}
          {group.accounts.map((account) => {
            const profiles = account.email ? view.profiles.filter((profile) => !profile.archived
              && profile.label.toLowerCase() === account.email?.toLowerCase()) : [];
            const signedOut = profiles.length > 0 && profiles.every((profile) => profile.signIn?.status === "signedOut");
            return <section key={account.id} className="controller-account-card" aria-label={account.email ?? "ChatGPT profile"}>
            <div className="controller-account-heading">
              <div>
                <h4>{account.email || "ChatGPT profile"}</h4>
                <div className="settings-help">
                  {account.active ? "Selected account" : account.authenticated ? "Signed in"
                    : account.sessionId ? "Saved session · activate to verify" : signedOut
                      ? "Saved profile · Sign-in required" : "Authentication unverified here"}
                  {!account.enabled && " · Execution disabled"}
                  {(account.sessionId || account.lastSeenConnected) && (account.inSharedHome && account.inIsolatedHome
                    ? " · Shared Codex home and isolated profile"
                    : account.profile ? " · Isolated profile" : " · Shared Codex home")}
                </div>
              </div>
              <div className="controller-actions">
                {!account.sessionId && !account.lastSeenConnected && <>
                  <button type="button" className="ghost" disabled={busy || handoff}
                    onClick={() => {
                      setError("");
                      setLoginResult("");
                      setRememberedAction({ user: account.id, kind: "reconnect" });
                    }}>Reconnect</button>
                  <button type="button" className="ghost" disabled={busy || handoff}
                    onClick={() => {
                      setError("");
                      setRememberedAction({ user: account.id, kind: "forget" });
                    }}>Forget account</button>
                </>}
                <button type="button" className="ghost" disabled={busy || handoff}
                  onClick={() => saveLocal({ action: "hideAccount", user: account.id, hidden: true })}>Hide account</button>
              </div>
            </div>
            {rememberedAction?.user === account.id && !account.sessionId && !account.lastSeenConnected &&
              <div className="controller-form" role="group" aria-label={rememberedAction.kind === "reconnect" ? "Reconnect account" : "Forget remembered account"}>
                <p className="settings-help">{rememberedAction.kind === "reconnect"
                  ? handoff
                    ? <>Finish signing in as {account.email || "the same ChatGPT account"} in the browser.</>
                    : <>Choose {account.email || "the same ChatGPT account"} in the browser. The Controller verifies the sign-in in an isolated Codex profile. Existing conversations stay in their original profiles.</>
                  : "Remove this remembered entry and its workspace preferences. Conversations and sign-ins stay where they are."}</p>
                {rememberedAction.kind === "reconnect" && loginResult && <div role="status">{loginResult}</div>}
                {error && <div role="alert" className="controller-error">{error}</div>}
                <div className="controller-actions">
                  <button type="button" className="ghost" disabled={busy}
                    onClick={() => {
                      if (handoff && rememberedAction.kind === "reconnect") signIn("cancel");
                      setRememberedAction(null);
                    }}>{handoff ? "Cancel sign-in" : "Cancel"}</button>
                  {!handoff && <button type="button" className="primary" disabled={busy}
                    onClick={() => manageRemembered(account.id, rememberedAction.kind)}>
                    {rememberedAction.kind === "reconnect" ? "Continue to Codex sign-in" : "Confirm forget"}
                  </button>}
                </div>
              </div>}
            {!account.active && account.usage && <div className="controller-account-usage">
              {clock - account.usage.checkedAt * 1000 < 90_000 ? <>
                <UsageRow name="Primary limit" window={account.usage.primary} />
                <UsageRow name="Secondary limit" window={account.usage.secondary} />
                <div className="settings-help controller-account-usage-caption">{account.workspaces.find((item) => item.id === account.usage?.workspace)?.name
                  || (account.usage.workspace === "personal" ? "Personal" : "Current workspace in this home")}
                  {" · "}Refreshed {new Date(account.usage.checkedAt * 1000).toLocaleString()}</div>
              </> : <span className="settings-help">Usage is stale. Refresh for the latest reading.</span>}
            </div>}
            {(() => {
              const history = accountHistory(view, account);
              const latest = history[0];
              return <>
                {latest && <p className="settings-help controller-account-history-preview">
                  Last used {latest.usedAt ? new Date(latest.usedAt * 1000).toLocaleString() : "in an earlier run"}
                  {latest.projectName && <> · {latest.projectName}</>}
                  <> · {historyWorkspaceName(latest, account)}</>
                </p>}
                <details className="controller-account-card controller-account-history">
                  <summary>Controller execution history <span className="controller-account-count">{history.length}</span></summary>
                  {history.length ? <ol>
                    {history.map((entry, index) => <li key={`${entry.runId}:${entry.usedAt ?? "legacy"}:${index}`}>
                      <strong>{entry.projectName || "Unnamed project"}</strong>
                      <div className="settings-help">
                        {entry.legacy ? "Earlier run record · account identity unavailable" : entry.usedAt
                          ? new Date(entry.usedAt * 1000).toLocaleString() : "Recorded time unavailable"}
                      </div>
                      <div className="settings-help">{historyWorkspaceName(entry, account)}
                        {entry.model && <> · {entry.model}</>}
                        {entry.legacy && <> · Isolated profile evidence</>}
                        {!entry.legacy && entry.switched && <> · Switched execution context</>}
                      </div>
                    </li>)}
                  </ol> : <p className="settings-help">No execution has been recorded for this account in the available controller history. Older shared-home runs may not identify which account was active, so an empty history cannot prove it was never used.</p>}
                </details>
              </>;
            })()}
            <label className="controller-consent">
              <span><input type="checkbox" checked={account.enabled} disabled={busy} onChange={(event) => saveLocal({
                action: "accountEnabled", user: account.id, enabled: event.target.checked,
              })} /> Enable account for controller execution</span>
            </label>
            {account.workspaces.length > 0 && <div className="controller-account-workspaces">
              <h5>Workspaces</h5>
              {account.workspaces.map((workspace) => <div key={workspace.id} className="controller-list-row controller-account-workspace">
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
              </div>}
          </section>;
          })}
        </section>)}
      {hiddenAccounts.length > 0 && <details className="controller-account-card">
        <summary>Hidden accounts ({hiddenAccounts.length})</summary>
        <p className="settings-help">Hidden accounts stay signed in. Restore an account to make it eligible for controller execution again.</p>
        {hiddenAccounts.map((account) => <div className="controller-list-row" key={account.id}>
          <span>{account.email || "ChatGPT profile"}</span>
          <button type="button" className="ghost" disabled={busy}
            onClick={() => saveLocal({ action: "hideAccount", user: account.id, hidden: false })}>Restore account</button>
        </div>)}
      </details>}
      <section className="controller-account-card" aria-label="Project execution permissions">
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
