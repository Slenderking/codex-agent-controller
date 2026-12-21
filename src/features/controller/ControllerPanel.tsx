import { useCallback, useEffect, useRef, useState, type FormEvent } from "react";
import { Menu } from "@tauri-apps/api/menu";
import { LogicalPosition } from "@tauri-apps/api/dpi";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { subscribeAppServerEvents, subscribeControllerContext, subscribeControllerProfileLogin, subscribeControllerRun } from "@services/events";
import {
  archiveObjective,
  controlObjective,
  getControllerEnvironment,
  getControllerRun,
  pickChatFiles,
  startObjective,
  switchControllerWorkspace,
} from "@services/tauri";
import type { AccessMode, WorkspaceInfo } from "@/types";
import { SelectedFiles } from "@/features/composer/components/SelectedFiles";
import type { ControllerEnvironment, ControllerRun, ObjectiveModelOption, ObjectiveModelSettings, RunPhase } from "./types";
import "./controller.css";

const phaseLabels: Record<RunPhase, string> = {
  preparing: "Preparing",
  running: "Running",
  waitingForUsage: "Waiting for usage",
  waitingForAuthentication: "Waiting for sign-in",
  reconnecting: "Reconnecting",
  verifying: "Verifying",
  paused: "Paused",
  stopped: "Stopped",
  completed: "Verified",
  blocked: "Needs attention",
};

const effortLabel = (effort: string) => effort === "xhigh" ? "Extra high" : effort.charAt(0).toUpperCase() + effort.slice(1);

function ObjectiveModelFields({ models, defaults }: { models: ObjectiveModelOption[]; defaults?: ObjectiveModelSettings }) {
  const [model, setModel] = useState(defaults?.model ?? "");
  const [effort, setEffort] = useState(defaults?.reasoningEffort ?? "");
  const selected = models.find((option) => option.model === model);
  const efforts = model ? selected?.reasoningEfforts ?? []
    : Array.from(new Set(models.flatMap((option) => option.reasoningEfforts)));
  return <>
    <label>Preferred model
      <select name="objectiveModel" value={model} onChange={(event) => {
        const next = event.target.value;
        setModel(next);
        if (next && !models.find((option) => option.model === next)?.reasoningEfforts.includes(effort)) setEffort("");
      }}>
        <option value="">Use workspace preference</option>
        {model && !selected && <option value={model}>{model} (unavailable)</option>}
        {models.map((option) => <option key={option.model} value={option.model}>
          {option.displayName === option.model ? option.model : `${option.displayName} · ${option.model}`}
        </option>)}
      </select>
    </label>
    {!models.length && <div className="settings-help">Connect the project and refresh account and usage to load models.</div>}
    <label>Reasoning effort
      <select name="objectiveEffort" value={effort} onChange={(event) => setEffort(event.target.value)}>
        <option value="">Use configured/model default</option>
        {effort && !efforts.includes(effort) && <option value={effort}>{effortLabel(effort)} (unavailable)</option>}
        {efforts.map((value) => <option key={value} value={value}>{effortLabel(value)}</option>)}
      </select>
    </label>
    <label>Model fallback
      <select name="modelFallback" disabled={!model && !effort} defaultValue="eligibleAlternative">
        <option value="eligibleAlternative">Use an eligible alternative</option>
        <option value="requireSelection">Pause if selection is unavailable</option>
      </select>
    </label>
  </>;
}

export function ControllerPanel({ workspace, onOpenConversation, conversation }: {
  workspace: WorkspaceInfo;
  onOpenConversation?: (workspaceId: string, threadId: string) => void;
  conversation?: { id: string; objective: string; accessMode: AccessMode; modelSettings?: ObjectiveModelSettings };
}) {
  const [currentRun, setCurrentRun] = useState<ControllerRun | null>(null);
  const [ready, setReady] = useState(false);
  const [busy, setBusy] = useState(false);
  const [files, setFiles] = useState<string[]>([]);
  const [adopt, setAdopt] = useState(Boolean(conversation));
  const [expanded, setExpanded] = useState(Boolean(conversation));
  const [error, setError] = useState("");
  const [environment, setEnvironment] = useState<ControllerEnvironment | null>(null);
  const workspaceId = useRef(workspace.id);
  const environmentRequest = useRef(0);
  workspaceId.current = workspace.id;
  useEffect(() => {
    let active = true;
    let receivedEvent = false;
    const unsubscribe = subscribeControllerRun((next) => {
      receivedEvent = true;
      setReady(true);
      setCurrentRun(next);
    });
    void getControllerRun().then((next) => {
      if (active && !receivedEvent) {
        setReady(true);
        setCurrentRun(next);
      }
    }).catch((failure) => {
      if (active) setError(String(failure));
    });
    return () => { active = false; unsubscribe(); };
  }, []);

  const run = currentRun?.workspaceId === workspace.id &&
    (!conversation || currentRun.threadId === conversation.id) ? currentRun : null;
  const live = currentRun?.intent === "running";
  const currentRunFinished = !currentRun || currentRun.phase === "completed" || currentRun.phase === "stopped";
  const terminal = !run || currentRunFinished;
  const newObjective = terminal && !adopt;
  const otherRun = !run && !currentRunFinished ? currentRun : null;
  const newObjectiveUnavailable = otherRun != null && otherRun.phase !== "blocked";
  const submitDisabled = !ready || busy || (adopt ? live : newObjectiveUnavailable);
  const session = environment?.accounts?.sessions.find(
    (candidate) => candidate.sessionId === environment.accounts?.activeSessionId,
  );
  const execute = async (operation: () => Promise<void>) => {
    setBusy(true);
    setError("");
    try {
      await operation();
    } catch (failure) {
      setError(String(failure));
    } finally {
      setBusy(false);
    }
  };
  const refreshEnvironment = useCallback(async () => {
    const id = workspace.id;
    const request = ++environmentRequest.current;
    setEnvironment(null);
    const current = await getControllerEnvironment(id, newObjective);
    if (workspaceId.current === id && environmentRequest.current === request) setEnvironment(current ?? null);
  }, [workspace.id, newObjective]);
  useEffect(() => {
    environmentRequest.current++;
    setEnvironment(null);
    if (!expanded || !ready || (!workspace.connected && !newObjective)) return;
    const reload = () => { void refreshEnvironment().catch(() => {}); };
    reload();
    const stopContext = subscribeControllerContext(reload);
    const stopLogin = subscribeControllerProfileLogin(reload);
    const stopEvents = subscribeAppServerEvents(({ message }) => {
      if (message.method === "account/updated" || message.method === "account/login/completed") reload();
    });
    return () => { stopContext(); stopLogin(); stopEvents(); };
  }, [workspace.connected, expanded, ready, newObjective, refreshEnvironment]);
  const start = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (submitDisabled) return;
    const values = new FormData(event.currentTarget);
    const command = String(values.get("command") ?? "").split(/\r?\n/);
    while (command.length > 1 && command[command.length - 1] === "") command.pop();
    const preferredModel = String(values.get("objectiveModel") ?? "");
    const reasoningEffort = String(values.get("objectiveEffort") ?? "");
    const fallback = values.get("modelFallback") === "requireSelection" ? "requireSelection" : "eligibleAlternative";
    const modelSettings: ObjectiveModelSettings | undefined = preferredModel || reasoningEffort || fallback === "requireSelection"
      ? { ...(preferredModel ? { model: preferredModel } : {}),
          ...(reasoningEffort ? { reasoningEffort } : {}), fallback }
      : undefined;
    void execute(async () => {
      const spec = {
        objective: String(values.get("objective") ?? ""),
        criteria: String(values.get("criteria") ?? ""),
        verificationCommand: command,
        tokenBudget: adopt && !String(values.get("budget") ?? "").trim() ? 0 : Number(values.get("budget")),
        ...(modelSettings ? { modelSettings } : {}),
        ...(adopt ? { existingThreadId: conversation?.id ?? String(values.get("threadId") ?? "").trim() } : {}),
      };
      if (files.length) await startObjective(workspace.id, spec, conversation?.accessMode, files);
      else if (conversation) await startObjective(workspace.id, spec, conversation.accessMode);
      else await startObjective(workspace.id, spec);
      setFiles([]);
      if (!conversation) setAdopt(false);
    });
  };

  return (
    <details className="controller-panel" open={conversation || (run != null && !terminal) ? true : undefined}
      onToggle={(event) => setExpanded(event.currentTarget.open)}>
      <summary onContextMenu={async (event) => {
        if (!run) return;
        event.preventDefault();
        const position = new LogicalPosition(event.clientX, event.clientY);
        const menu = await Menu.new({ items: terminal ? [
          { text: "Archive run", enabled: !busy, action: () => void execute(() => archiveObjective(run.id)) },
        ] : [
          live ? { text: "Pause run", enabled: !busy, action: () => void execute(() => controlObjective("pause")) }
            : { text: "Resume run", enabled: !busy && (!run.pending || run.pending === "createWorktree"),
              action: () => void execute(() => controlObjective("resume")) },
          { text: "Stop run", enabled: !busy, action: () => void execute(() => controlObjective("stop")) },
        ] });
        await menu.popup(position, getCurrentWindow());
      }}>
        <span>Autonomous objective</span>
        {run && <span className="controller-phase">{phaseLabels[run.phase]}</span>}
      </summary>
      <div className="controller-panel-body">
        {otherRun && (
          <div role="status">
            Another project has an unfinished objective. Open that project to manage it.
            {newObjectiveUnavailable && " Finish or stop it before starting a new objective here."}
          </div>
        )}
        {run && (
          <div className="controller-status" aria-live="polite">
            <strong>{run.spec.objective}</strong>
            <div>{run.detail}</div>
            <div className="controller-path">{run.worktree}</div>
            {run.spec.attachmentFolder && <div className="controller-path" title={run.spec.attachmentFolder}>Objective files · {run.spec.attachmentFolder}</div>}
            {run.model && <div>Model · {run.model}{run.reasoningEffort && ` · ${effortLabel(run.reasoningEffort)} reasoning`}</div>}
            {run.spec.modelSettings && <div>Requested · {run.spec.modelSettings.model ?? "Workspace preference"}
              {run.spec.modelSettings.reasoningEffort && ` · ${effortLabel(run.spec.modelSettings.reasoningEffort)} reasoning`}
              {" · "}{run.spec.modelSettings.fallback === "requireSelection" ? "Pause if unavailable" : "Eligible fallback allowed"}</div>}
            <div>{run.tokensUsed.toLocaleString()}{run.spec.tokenBudget > 0 ? ` of ${run.spec.tokenBudget.toLocaleString()}` : ""} tokens used</div>
            {run.threadId && onOpenConversation && (
              <button type="button" className="ghost"
                onClick={() => run.threadId && onOpenConversation(workspace.id, run.threadId)}>
                Open conversation
              </button>
            )}
            {run.nextRetryAt != null && <div>Next check {new Date(run.nextRetryAt * 1000).toLocaleString()}</div>}
            {run.evidence && <div>{run.evidence.independentReview
              ? `Independent verification recorded on ${run.evidence.head.slice(0, 8)}`
              : `Verification exit code ${run.evidence.exitCode} on ${run.evidence.head.slice(0, 8)}`}</div>}
            {terminal && <button type="button" className="ghost" disabled={busy}
              onClick={() => void execute(() => archiveObjective(run.id))}>Archive run</button>}
            {!terminal && (
              <div className="controller-actions">
                {live
                  ? <button className="ghost" disabled={busy} onClick={() => void execute(() => controlObjective("pause"))}>Pause</button>
                  : <button className="ghost" disabled={busy || Boolean(run.pending && run.pending !== "createWorktree")} onClick={() => void execute(() => controlObjective("resume"))}>Resume</button>}
                <button className="ghost" disabled={busy} onClick={() => void execute(() => controlObjective("stop"))}>Stop</button>
              </div>
            )}
          </div>
        )}
        {!conversation && (terminal || !live) && (
          <button type="button" className="ghost" disabled={busy || !ready || (live && !adopt)} onClick={() => setAdopt(value => !value)}>
            {adopt ? "Cancel conversation adoption" : "Adopt existing conversation"}
          </button>
        )}
        {(!conversation || !live) && (terminal || (adopt && !live && !conversation)) && (
          <form key={`${workspace.id}:${adopt ? "existing" : "new"}`} className="controller-form" onSubmit={start}>
            {adopt && !conversation && <label>Native conversation ID<input name="threadId" placeholder="Existing Codex thread ID" required /></label>}

            <label>Objective<textarea className="controller-objective-text" name="objective" rows={8} maxLength={2400} defaultValue={conversation?.objective} required /></label>
            <label>Acceptance criteria<textarea className="controller-objective-text" name="criteria" rows={7} maxLength={1100} required /></label>
            <label>Verification command
              <textarea className="controller-objective-text controller-verification-text" name="command" rows={6} placeholder={"Executable on the first line\nOne argument per line"} required />
            </label>
            <div className="controller-attachments">
              <button type="button" className="ghost" disabled={busy} onClick={() => void execute(async () => {
                const selected = await pickChatFiles();
                const next = [...new Set([...files, ...selected])];
                if (next.length > 20) throw new Error("An objective can attach up to 20 files.");
                setFiles(next);
              })}>Attach files</button>
              <SelectedFiles files={files} disabled={busy}
                onRemove={(path) => setFiles((previous) => previous.filter((file) => file !== path))} />
            </div>
            {session && <div className="settings-help">
              {session.email ?? "ChatGPT"} · {session.workspaces.find((item) =>
                item.accountId === session.selectedWorkspaceAccountId)?.name || "Selected workspace"}
            </div>}
            <ObjectiveModelFields models={environment?.models ?? []} defaults={conversation?.modelSettings} />
            <label className="controller-budget">{adopt ? "Token budget (optional)" : "Token budget"}<input name="budget" type="number" defaultValue={adopt ? undefined : 50000} min={1000} max={1_000_000_000_000} required={!adopt} /></label>
            <label className="controller-consent">
              <input type="checkbox" required key={session ? JSON.stringify([session.sessionId, session.selectedWorkspaceAccountId]) : "pending"} />
              {adopt
                ? "Authorize the original conversation and checkout."
                : "Authorize the objective in an isolated worktree and run its verification command."}
              {" "}Settings → Codex controls access. Full access allows commands outside the project without prompts.
            </label>
            <button type="submit" className="primary" disabled={submitDisabled}>{adopt ? "Queue and resume conversation" : "Start objective"}</button>
          </form>
        )}
        <div className="controller-environment">
          <button className="ghost" disabled={busy || (!workspace.connected && !newObjective)} onClick={() => void execute(refreshEnvironment)}>
            Refresh Codex account and usage
          </button>
          {environment && (
            <>
              <div>{environment.usage?.ordinaryUsageAllowed === true ? "Included usage available"
                : environment.usage?.ordinaryUsageAllowed === false ? "Included usage unavailable" : "Usage availability unknown"}</div>
              {Object.entries(environment.usage?.rateLimitsByLimitId ?? {}).map(([id, limit]) => (
                <div key={id}>{id}{limit.primary ? ` · ${limit.primary.usedPercent}% primary used` : ""}{limit.secondary ? ` · ${limit.secondary.usedPercent}% secondary used` : ""}</div>
              ))}
              {session && (
                <label>{session.email || "ChatGPT workspace"}
                  <select
                    value={session.selectedWorkspaceAccountId ?? ""}
                    disabled={busy || live}
                    onChange={(event) => {
                      const destination = event.target.value;
                      if (destination) void execute(async () => {
                        await switchControllerWorkspace(environment.executionProfile ? null : workspace.id, session.sessionId, destination);
                      });
                    }}
                  >
                    <option value="" disabled>Choose a workspace</option>
                    {session.workspaces.map((item) => <option key={item.accountId} value={item.accountId}>{item.name || "Personal workspace"}</option>)}
                  </select>
                </label>
              )}
              {environment.installedPlugins != null && environment.installedPlugins.length > 0 && (
                <div>Enabled plugins · {environment.installedPlugins.join(", ")}</div>
              )}
            </>
          )}
        </div>
        {error && <div role="alert" className="controller-error">{error}</div>}
      </div>
    </details>
  );
}
