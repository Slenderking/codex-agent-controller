import { useEffect, useState, type FormEvent } from "react";
import { Menu } from "@tauri-apps/api/menu";
import { LogicalPosition } from "@tauri-apps/api/dpi";
import { getCurrentWindow } from "@tauri-apps/api/window";
import {
  approveProjectQueue, connectWorkspace, discoverProjectGroups, discoverProjects, enqueueProject,
  getDiscoveryProviders, getProjectQueue, getProjectQueueScope, getProjectSources,
  recordIndependentCheck, recoverProject, recoverProjectGroups, saveProjectSources, updateProjectQueue,
} from "@services/tauri";
import { subscribeAppServerEvents, subscribeProjectQueue } from "@services/events";
import type { WorkspaceInfo } from "@/types";
import type { GroupCatalog, GroupOutcome, ProjectAsset, ProjectQueue, ProjectSource, RecoveryResult } from "./types";
import "./controller.css";

const sourceNames: Record<ProjectSource["kind"], string> = {
  local: "Local folder", connectedDrive: "Google Drive via Codex", connectedDropbox: "Dropbox via Codex",
  drive: "Google Drive via rclone", dropbox: "Dropbox via rclone", github: "GitHub",
};
const sourceLocation: Record<ProjectSource["kind"], [string, string]> = {
  local: ["Folder path", "C:\\Projects\\Backups"],
  connectedDrive: ["Google Drive folder URL", "https://drive.google.com/drive/folders/…"],
  connectedDropbox: ["Dropbox folder path", "/Conversation Backup"],
  drive: ["Configured rclone remote and folder", "remote:Backups"],
  dropbox: ["Configured rclone remote and folder", "remote:Backups"],
  github: ["GitHub owner", "owner"],
};
const isConnectedHistory = (kind: ProjectSource["kind"]) => kind === "connectedDrive" || kind === "connectedDropbox";
const stateNames: Record<ProjectQueue["items"][number]["state"], string> = {
  pending: "Queued", analyzing: "Analyzing history", running: "Active", completed: "Verified", needsAttention: "Needs attention", cancelled: "Stopped",
};
const sourceKey = (source: ProjectSource) => JSON.stringify([source.kind, source.location, source.account]);

export function ProjectRecoveryPanel({ workspace }: { workspace: WorkspaceInfo }) {
  const [opened, setOpened] = useState(false);
  const [sources, setSources] = useState<ProjectSource[] | null>(null);
  const [scans, setScans] = useState<Record<string, ProjectAsset[]>>({});
  const [backups, setBackups] = useState<Array<[ProjectSource, string]>>([]);
  const [draft, setDraft] = useState<RecoveryResult | null>(null);
  const [queue, setQueue] = useState<ProjectQueue | null>(null);
  const [approving, setApproving] = useState(false);
  const [queueSelection, setQueueSelection] = useState<string[]>([]);
  const [scope, setScope] = useState<Awaited<ReturnType<typeof getProjectQueueScope>> | null>(null);
  const [scopeRevision, setScopeRevision] = useState(0);
  const [kind, setKind] = useState<ProjectSource["kind"]>("local");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [catalog, setCatalog] = useState<GroupCatalog | null>(null);
  const [selected, setSelected] = useState<string[]>([]);
  const [outcomes, setOutcomes] = useState<GroupOutcome[]>([]);

  useEffect(() => setQueueSelection([]), [workspace.id]);

  useEffect(() => {
    if (!opened) return;
    let active = true;
    let queueChanged = false;
    const unsubscribe = subscribeProjectQueue((state) => { queueChanged = true; setQueue(state); });
    void Promise.all([getProjectSources(), getProjectQueue()]).then(([saved, queued]) => {
      if (!active) return;
      setSources(saved);
      if (!queueChanged) setQueue(queued);
    }).catch((failure) => { if (active) setError(String(failure)); });
    return () => { active = false; unsubscribe(); };
  }, [opened]);

  useEffect(() => {
    if (!opened || !approving) return;
    let active = true;
    setScope(null);
    void getProjectQueueScope().then((current) => {
      if (active) setScope(current);
    }).catch((failure) => { if (active) setError(String(failure)); });
    return () => { active = false; };
  }, [opened, approving, workspace.id, scopeRevision]);

  useEffect(() => {
    if (!opened || !approving) return;
    return subscribeAppServerEvents(({ message }) => {
      if (message.method === "account/updated" || message.method === "account/login/completed") {
        setScope(null);
        setQueueSelection([]);
        setScopeRevision((revision) => revision + 1);
      }
    });
  }, [opened, approving]);

  const act = async (operation: () => Promise<void>) => {
    setBusy(true);
    setError("");
    try { await operation(); } catch (failure) { setError(String(failure)); }
    finally { setBusy(false); }
  };
  const approveSelection = (start: boolean) => void act(async () => {
    if (!scope) return;
    try {
      await approveProjectQueue(queueSelection, scope.authorization, start);
      setQueueSelection([]);
      setQueue(await getProjectQueue());
    } finally {
      setScopeRevision((revision) => revision + 1);
    }
  });
  const scan = async (source: ProjectSource) => {
    if (isConnectedHistory(source.kind)) await connectWorkspace(workspace.id);
    const items = await discoverProjects(workspace.id, source);
    setScans((previous) => ({ ...previous, [sourceKey(source)]: items }));
  };
  const add = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!sources) return;
    const form = event.currentTarget;
    const data = new FormData(form);
    const location = String(data.get("location") ?? "").trim();
    void act(async () => {
      const source: ProjectSource = { kind, location };
      if (kind === "github" && data.has("allowFallback")) {
        const { github } = await getDiscoveryProviders();
        if ("Err" in github) throw new Error(github.Err);
        const account = github.Ok.find((item) => item.active && item.state === "success");
        if (!account) throw new Error("Connect and select a GitHub CLI account under Settings → Integrations.");
        source.account = account.login;
      }
      if (sources.some((item) => sourceKey(item) === sourceKey(source))) throw new Error("This source already exists.");
      const next = [...sources, source];
      await saveProjectSources(next);
      setSources(next);
      form.reset();
      setCatalog(null);
      if (kind !== "github" || source.account) await scan(source);
    });
  };
  const discoverGroups = () => void act(async () => {
    await connectWorkspace(workspace.id);
    setCatalog(await discoverProjectGroups(workspace.id));
    setOutcomes([]);
    setSelected([]);
  });
  const recoverGroups = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const data = new FormData(event.currentTarget);
    void act(async () => {
      setOutcomes(await recoverProjectGroups(
        workspace.id, selected, String(data.get("batchVerify") ?? "").trimEnd().split(/\r?\n/), Number(data.get("batchBudget")),
      ));
      setSelected([]);
    });
  };
  const prepare = (source: ProjectSource, asset: ProjectAsset) => void act(async () => {
    setDraft(null);
    await connectWorkspace(workspace.id);
    setDraft(await recoverProject(workspace.id, source, asset.reference, backups));
  });
  const enqueue = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!draft) return;
    const form = new FormData(event.currentTarget);
    void act(async () => {
      await enqueueProject(workspace.id, draft.id, {
        objective: String(form.get("objective") ?? ""),
        criteria: String(form.get("criteria") ?? ""),
        verificationCommand: String(form.get("verification") ?? "").trimEnd().split(/\r?\n/),
        tokenBudget: Number(form.get("budget")),
      });
      setDraft(null);
      setBackups([]);
      setQueue(await getProjectQueue());
    });
  };

  return (
    <details className="controller-panel" onToggle={(event) => setOpened(event.currentTarget.open)}>
      <summary>Project recovery and queue</summary>
      <div className="controller-panel-body">
        <form className="controller-form" onSubmit={add}>
          <label>Discovery source
            <select value={kind} onChange={(event) => setKind(event.target.value as ProjectSource["kind"])}>
              {Object.entries(sourceNames).map(([value, name]) => <option key={value} value={value}>{name}</option>)}
            </select>
          </label>
          <label>{sourceLocation[kind][0]}
            <input name="location" required placeholder={sourceLocation[kind][1]} />
          </label>
          {isConnectedHistory(kind) && <p className="settings-help">Select text conversations from this folder, then open a project with Review project to include them.</p>}
          {kind === "github" && <label className="controller-consent"><input name="allowFallback" type="checkbox" />
            Allow the active GitHub CLI account for archive retrieval when needed
          </label>}
          <button type="submit" className="ghost" disabled={busy || !sources}>{kind === "github" ? "Save source" : "Add and scan"}</button>
          {!!sources?.length && <button type="button" className="ghost" disabled={busy} onClick={() => void act(async () => {
            const failures: string[] = [];
            for (const source of sources) {
              if (source.kind === "github" && !source.account) continue;
              try {
                await scan(source);
              } catch (failure) {
                failures.push(`${source.location} · ${String(failure)}`);
              }
            }
            if (failures.length) setError(failures.join("\n"));
          })}>Scan saved sources</button>}
        </form>

        {sources?.map((source) => {
          const assets = scans[sourceKey(source)];
          return (
            <section key={sourceKey(source)} className="controller-list" aria-label={`Discovery source ${source.location}`}>
              <div className="controller-list-row">
                <div><strong>{sourceNames[source.kind]}</strong><div className="controller-path">{source.location} {source.account && `· ${source.account}`}</div></div>
                <div className="controller-actions">
                  {(source.kind !== "github" || source.account) && <button type="button" className="ghost" disabled={busy}
                    onClick={() => void act(() => scan(source))}>Scan</button>}
                  <button type="button" className="ghost" disabled={busy} onClick={() => void act(async () => {
                    const next = sources.filter((item) => sourceKey(item) !== sourceKey(source));
                    await saveProjectSources(next);
                    setSources(next);
                    setCatalog(null);
                    setBackups((items) => items.filter(([item]) => sourceKey(item) !== sourceKey(source)));
                  })}>Remove source</button>
                </div>
              </div>
              {assets?.length === 0 && <p>No repositories or supported backup files found.</p>}
              {assets?.map((asset) => {
                const marked = backups.some(([item, ref]) => sourceKey(item) === sourceKey(source) && ref === asset.reference);
                return <div key={asset.reference} className="controller-list-row">
                  <div>
                    <strong>{asset.name}</strong>
                    <div className="settings-help">{asset.revision?.slice(0, 10)} {asset.modified ? new Date(asset.modified * 1000).toLocaleString() : ""}</div>
                  </div>
                  {asset.kind === "conversation" ? (
                    <label className="controller-consent">
                      <input type="checkbox" checked={marked} disabled={busy || (!marked && backups.length >= 4)}
                        onChange={(event) => {
                          const checked = event.target.checked;
                          setBackups((items) => checked ? [...items, [source, asset.reference]]
                            : items.filter(([item, ref]) => sourceKey(item) !== sourceKey(source) || ref !== asset.reference));
                        }} />
                      Include conversation
                    </label>
                  ) : <button type="button" className="ghost" disabled={busy} onClick={() => prepare(source, asset)}>
                    Review project
                  </button>}
                </div>;
              })}
            </section>
          );
        })}
        <section className="controller-list" aria-label="Autonomous recovery">
          <div className="controller-list-row">
            <h3>Autonomous recovery</h3>
            <button type="button" className="primary" disabled={busy || !sources?.some((source) => !isConnectedHistory(source.kind))} onClick={discoverGroups}>Discover project groups</button>
          </div>
          {catalog && <form className="controller-form" onSubmit={recoverGroups}>
            {catalog.errors.map((failure) => <p role="status" key={failure}>{failure}</p>)}
            {!catalog.groups.length && <p>No project groups found in the approved sources.</p>}
            {catalog.groups.map((group) => <details className="controller-list" key={group.id}>
              <summary>{group.name} · {group.snapshots.length} source backups · {group.histories.length} history candidates</summary>
              <label className="controller-consent">
                <input type="checkbox" checked={selected.includes(group.id)} disabled={busy}
                  onChange={(event) => {
                    if (event.target.checked) setSelected([...selected, group.id]);
                    else setSelected(selected.filter((id) => id !== group.id));
                  }} />
                Include {group.name}
              </label>
              <ul>{[...group.snapshots, ...group.histories].map(({ source, asset }, index) =>
                <li key={index}>{asset.name} · {sourceNames[source.kind]} · {source.location}</li>,
              )}</ul>
            </details>)}
            {selected.length > 0 && <>
              <label>Verification command for selected projects
                <textarea name="batchVerify" rows={3} required placeholder={"Executable on the first line\nOne argument per line"} />
              </label>
              <label>Token budget per goal <input name="batchBudget" type="number" defaultValue={50000} min={1000} max={1_000_000_000_000} required /></label>
              <label className="controller-consent"><input type="checkbox" required />
                Allow Codex to analyze related history and run these projects sequentially with the sandboxed verification command.
              </label>
              <button type="submit" className="primary" disabled={busy}>Recover and run selected projects</button>
            </>}
          </form>}
          {outcomes.map((outcome) => <div key={outcome.name} className="controller-list-row">
            <strong>{outcome.name}</strong>
            <span>{outcome.queued ? "Queued" : "Needs attention"} · {outcome.detail}</span>
          </div>)}
        </section>
        <section className="controller-list" aria-label="Project queue">
          <div className="controller-list-row">
            <h3>Project queue</h3>
            <button type="button" className="primary" disabled={busy || !queue} onClick={() => void act(async () => {
              await updateProjectQueue({ enabled: !queue?.enabled });
              setQueue(await getProjectQueue());
            })}>{queue?.enabled ? "Pause queue" : "Run queue"}</button>
          </div>
          {!queue?.items.length && <p>Review a project to queue it.</p>}
          {queue && queue.items.some((job) => job.state !== "completed") && <details
            onToggle={(event) => {
              const open = event.currentTarget.open;
              setApproving(open);
              if (!open) setQueueSelection([]);
            }}>
            <summary>Approve projects for the current ChatGPT workspace</summary>
            <p className="settings-help">Select projects you are authorized to run in this workspace. Started projects require the profile and workspace that can reopen their saved Codex conversation. If a project is active, pause it before approving.</p>
            {scope && <p>Signed in to {scope.label}</p>}
            {!scope && <button type="button" className="ghost" disabled={busy} onClick={() => setScopeRevision((revision) => revision + 1)}>Refresh authenticated workspace</button>}
            <div className="controller-actions">
              <button type="button" className="ghost" disabled={busy || !scope || !queueSelection.length} onClick={() => approveSelection(false)}>Approve and keep paused</button>
              <button type="button" className="primary" disabled={busy || !scope || !queueSelection.length} onClick={() => approveSelection(true)}>Approve selected and run</button>
            </div>
          </details>}
          {queue?.items.map((job) => <div key={job.id} className="controller-list-row"
            onContextMenu={async (event) => {
              event.preventDefault();
              const position = new LogicalPosition(event.clientX, event.clientY);
              const menu = await Menu.new({items: [{
                text: "Remove from queue",
                enabled: !busy && job.state !== "running" && job.state !== "analyzing",
                action: () => void act(async () => {
                  await updateProjectQueue({ remove: job.id });
                  setQueue(await getProjectQueue());
                }),
              }]});
              await menu.popup(position, getCurrentWindow());
            }}>
            <div><strong>{job.spec.objective}</strong>
              {approving && job.state !== "completed" && job.state !== "analyzing" && !job.recoveryReviewRequired &&
                <label className="controller-actions">
                  <input type="checkbox" checked={queueSelection.includes(job.id)} disabled={busy} onChange={(event) => {
                    const checked = event.currentTarget.checked;
                    setQueueSelection((previous) => checked ? [...previous, job.id] : previous.filter((id) => id !== job.id));
                  }} />
                  Include in queue approval
                </label>}
              <div>{stateNames[job.state]} · {job.detail}</div>
              <div className="controller-path">{job.repo}</div>
              {job.sourceRevision && <div className="settings-help">Source revision {job.sourceRevision.slice(0, 12)}</div>}
              {job.recoveryPlan && <details>
                <summary>Recovery analysis</summary>
                {job.recoveryPlan.originalObjective && <p>{job.recoveryPlan.originalObjective}</p>}
                <p>{job.recoveryPlan.latestState}</p>
                <p>{job.recoveryPlan.criteria}</p>
                <ul>{[...job.recoveryPlan.decisions, ...job.recoveryPlan.priorErrors, ...job.recoveryPlan.unfinished].map((line, index) =>
                  <li key={index}>{line}</li>,
                )}</ul>
              </details>}
            </div>
            {job.worktree && !job.recoveryReviewRequired &&
              <details>
                <summary>Record independent verification</summary>
                <form className="controller-form" onSubmit={(event) => {
                  event.preventDefault();
                  const data = new FormData(event.currentTarget);
                  void act(async () => {
                    await recordIndependentCheck(job.id, String(data.get("review") ?? ""), data.has("confirmed"));
                    setQueue(await getProjectQueue());
                  });
                }}>
                  <p className="controller-path">{job.worktree}</p>
                  <p>{job.spec.criteria}</p>
                  <code className="controller-path">{JSON.stringify(job.spec.verificationCommand)}</code>
                  <label>Verification results
                    <textarea name="review" maxLength={2000} rows={3} required />
                  </label>
                  <label className="controller-consent">
                    <input type="checkbox" name="confirmed" required />
                    I ran the saved verification command in this worktree and checked every acceptance criterion. All applicable approvals are satisfied and no requirements remain.
                  </label>
                  <button type="submit" className="ghost" disabled={busy}>Mark verified</button>
                </form>
              </details>}
            {job.state !== "running" && job.state !== "analyzing" && <button type="button" className="ghost" disabled={busy} onClick={() => void act(async () => {
              await updateProjectQueue({ remove: job.id });
              setQueue(await getProjectQueue());
            })}>Remove from queue</button>}
          </div>)}
        </section>
        {draft && <form key={draft.id} className="controller-form" onSubmit={enqueue}>
          <h3>Review recovered objective</h3>
          <div className="controller-path">{draft.draft.repository} · {draft.draft.sourceRevision.slice(0, 12)}</div>
          <div>Evidence · {draft.draft.evidence.join(", ")}</div>
          <label>Objective and approved context
            <textarea name="objective" rows={6} maxLength={2400} required defaultValue={[
              draft.draft.objective,
              ...draft.draft.decisions,
              ...draft.draft.unfinished,
            ].filter(Boolean).join("\n").slice(0, 2300)} />
          </label>
          <label>Acceptance criteria <textarea name="criteria" rows={3} maxLength={1100} required /></label>
          <label>Verification command <textarea name="verification" rows={3} required placeholder={"Executable on the first line\nOne argument per line"} /></label>
          <label>Token budget <input name="budget" type="number" defaultValue={50000} min={1000} max={1_000_000_000_000} required /></label>
          <label className="controller-consent"><input type="checkbox" required />
            Approve this project, context and sandboxed verification command for the current Codex workspace.
          </label>
          <button type="submit" className="primary" disabled={busy}>Add to queue</button>
        </form>}
        {busy && <div role="status">Working…</div>}
        {error && <div role="alert" className="controller-error">{error}</div>}
      </div>
    </details>
  );
}
