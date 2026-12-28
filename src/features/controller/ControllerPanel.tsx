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
  getSavedObjectives,
  pickChatFiles,
  readObjectiveZip,
  resumeSavedObjective,
  startObjective,
  switchControllerWorkspace,
} from "@services/tauri";
import type { AccessMode, WorkspaceInfo } from "@/types";
import { SelectedFiles } from "@/features/composer/components/SelectedFiles";
import type { ControllerEnvironment, ControllerRun, ObjectiveModelOption, ObjectiveModelSettings, RunPhase, RunSpec } from "./types";
import { ObjectiveZipReview } from "./ObjectiveZipReview";
import { useObjectiveDraft } from "./useObjectiveDraft";
import "./controller.css";

const phaseLabels: Record<RunPhase, string> = {
  preparing: "Preparing",
  running: "Running",
  waitingForUsage: "Waiting for usage",
  waitingForAuthentication: "Waiting for sign-in",
  waitingForConversation: "Conversation open elsewhere",
  reconnecting: "Reconnecting",
  verifying: "Verifying",
  paused: "Paused",
  stopped: "Stopped",
  completed: "Verified",
  blocked: "Needs attention",
};

const effortLabel = (effort: string) => effort === "xhigh" ? "Extra high" : effort.charAt(0).toUpperCase() + effort.slice(1);

type ObjectiveDraft = ReturnType<typeof useObjectiveDraft>;

function SavedSetup({ run }: { run: ControllerRun }) {
  const { criteria, verificationCommand, tokenBudget, modelSettings, attachmentFolder } = run.spec;
  return <details>
    <summary>Saved setup</summary>
    <div>{criteria}</div>
    <pre className="controller-path">{verificationCommand.join("\n")}</pre>
    <div>{tokenBudget > 0 ? `Token budget · ${tokenBudget.toLocaleString()}` : "No objective token budget"}</div>
    {modelSettings?.model && <div>Preferred model · {modelSettings.model}</div>}
    {modelSettings?.reasoningEffort && <div>Reasoning effort · {effortLabel(modelSettings.reasoningEffort)}</div>}
    {modelSettings && <div>{modelSettings.fallback === "requireSelection" ? "Pause if selection is unavailable" : "Eligible fallback allowed"}</div>}
    {attachmentFolder && <div className="controller-path">Objective files · {attachmentFolder}</div>}
  </details>;
}

function ObjectiveModelFields({ models, draft, updateDraft }: {
  models: ObjectiveModelOption[];
  draft: ObjectiveDraft["draft"];
  updateDraft: ObjectiveDraft["updateDraft"];
}) {
  const { objectiveModel: model, objectiveEffort: effort, modelFallback } = draft;
  const selected = models.find((option) => option.model === model);
  const efforts = model ? selected?.reasoningEfforts ?? []
    : Array.from(new Set(models.flatMap((option) => option.reasoningEfforts)));
  return <>
    <label>Preferred model
      <select name="objectiveModel" value={model} onChange={(event) => {
        const next = event.target.value;
        const supported = !next || models.find((option) => option.model === next)?.reasoningEfforts.includes(effort);
        updateDraft({ objectiveModel: next, objectiveEffort: supported ? effort : "" });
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
      <select name="objectiveEffort" value={effort} onChange={(event) => updateDraft({ objectiveEffort: event.target.value })}>
        <option value="">Use configured/model default</option>
        {effort && !efforts.includes(effort) && <option value={effort}>{effortLabel(effort)} (unavailable)</option>}
        {efforts.map((value) => <option key={value} value={value}>{effortLabel(value)}</option>)}
      </select>
    </label>
    <label>Model fallback
      <select name="modelFallback" disabled={!model && !effort} value={modelFallback}
        onChange={(event) => updateDraft({ modelFallback: event.target.value })}>
        <option value="eligibleAlternative">Use an eligible alternative</option>
        <option value="requireSelection">Pause if selection is unavailable</option>
      </select>
    </label>
  </>;
}

type PanelProps = {
  workspace: WorkspaceInfo;
  onOpenConversation?: (workspaceId: string, threadId: string) => void;
  conversation?: { id: string; objective: string; accessMode: AccessMode; modelSettings?: ObjectiveModelSettings };
};

export function ControllerPanel(props: PanelProps) {
  return <ProjectObjectivePanel key={JSON.stringify([props.workspace.id, props.conversation?.id])} {...props} />;
}

function ProjectObjectivePanel({ workspace, onOpenConversation, conversation }: PanelProps) {
  const [currentRun, setCurrentRun] = useState<ControllerRun | null>(null);
  const [ready, setReady] = useState(false);
  const [busy, setBusy] = useState(false);
  const { draft, draftError, adopt, setAdopt, updateDraft, clearDraft } = useObjectiveDraft(workspace.id, conversation);
  const { files } = draft;
  const [savedRuns, setSavedRuns] = useState<ControllerRun[]>([]);
  const [savedError, setSavedError] = useState("");
  const [expanded, setExpanded] = useState(Boolean(conversation));
  const [error, setError] = useState("");
  const [followUp, setFollowUp] = useState<{ path: string; spec: RunSpec; checkout: string } | null>(null);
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
  const currentRunId = currentRun?.id;
  const currentRunPhase = currentRun?.phase;
  useEffect(() => {
    let active = true;
    void getSavedObjectives(workspace.id).then((runs) => {
      if (active) {
        setSavedRuns(runs);
        setSavedError("");
      }
    }).catch((failure) => {
      if (active) setSavedError(String(failure));
    });
    return () => { active = false; };
  }, [workspace.id, currentRunId, currentRunPhase]);

  const run = currentRun?.workspaceId === workspace.id &&
    (!conversation || currentRun.threadId === conversation.id) ? currentRun : null;
  const saved = savedRuns.filter((item) => item.id !== currentRunId
    && (!conversation || item.threadId === conversation.id));
  const live = currentRun?.intent === "running";
  const currentRunFinished = !currentRun || currentRun.phase === "completed" || currentRun.phase === "stopped";
  const terminal = !run || currentRunFinished;
  const isolated = !adopt && draft.isolated === true;
  const newObjective = terminal && isolated;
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
  const followUpButton = (item: ControllerRun) => {
    const thread = item.threadId;
    if (!thread || (item.phase !== "completed" &&
        !(item.phase === "blocked" && (item.detail.startsWith("Verification could not finish.") || item.detail.startsWith("Codex marked the native goal blocked."))))) return null;
    return <button type="button" className="ghost" disabled={busy || live} onClick={() => void execute(async () => {
      const selected = await pickChatFiles();
      if (!selected.length) return;
      if (selected.length !== 1 || !/\.zip$/i.test(selected[0])) throw new Error("Choose one objective ZIP.");
      const spec = await readObjectiveZip(selected[0]);
      if (!spec) throw new Error("The ZIP has no objective setup.");
      setFollowUp({ path: selected[0], checkout: item.worktree, spec: {
        ...spec, existingThreadId: thread, tokenBudget: spec.tokenBudget || item.spec.tokenBudget,
        modelSettings: spec.modelSettings ?? item.spec.modelSettings,
      } });
    })}>Follow up from ZIP</button>;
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
      if (!adopt && !isolated) await startObjective(workspace.id, spec, undefined, files.length ? files : undefined, true);
      else if (files.length) await startObjective(workspace.id, spec, conversation?.accessMode, files);
      else if (conversation) await startObjective(workspace.id, spec, conversation.accessMode);
      else await startObjective(workspace.id, spec);
      clearDraft();
    });
  };

  return (
    <details className="controller-panel" open={conversation || saved.length > 0 || (run != null && !terminal) ? true : undefined}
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
        {followUp && <ObjectiveZipReview spec={followUp.spec} checkout={followUp.checkout}
          accessMode={conversation?.accessMode} busy={busy || live}
          onCancel={() => setFollowUp(null)} onStart={() => void execute(async () => {
            await startObjective(workspace.id, followUp.spec, conversation?.accessMode, [followUp.path], false, true);
            setFollowUp(null);
          })} />}
        {otherRun && (
          <div role="status">
            Another project has an unfinished objective. Open that project to manage it.
            {newObjectiveUnavailable && " Finish or stop it before starting a new objective here."}
          </div>
        )}
        {saved.map((item) => (
          <section key={item.id} className="controller-status">
            <strong>{item.spec.objective}</strong>
            <div>{phaseLabels[item.phase]} · Saved objective</div>
            <div>{item.detail}</div>
            <div className="controller-path">{item.worktree}</div>
            <div>{item.tokensUsed.toLocaleString()} tokens used</div>
            <SavedSetup run={item} />
            <div className="controller-actions">
              {item.threadId && onOpenConversation && <button type="button" className="ghost"
                onClick={() => item.threadId && onOpenConversation(workspace.id, item.threadId)}>Open conversation</button>}
              {item.threadId && item.phase !== "completed" && <button type="button" className="ghost"
                disabled={!ready || busy || live || Boolean(item.pending)}
                onClick={() => void execute(() => resumeSavedObjective(workspace.id, item.id))}>Resume saved objective</button>}
              {followUpButton(item)}
            </div>
          </section>
        ))}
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
            <SavedSetup run={run} />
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
            {followUpButton(run)}
            {!terminal && (
              <div className="controller-actions">
                {live && (run.phase === "waitingForUsage" || run.phase === "waitingForAuthentication") &&
                  <button className="ghost" disabled={busy} onClick={() => void execute(() => controlObjective("resume"))}>Check workspaces and resume now</button>}
                {live && run.phase === "waitingForConversation" &&
                  <button className="ghost" disabled={busy} onClick={() => void execute(() => controlObjective("resume"))}>Check conversation and resume now</button>}
                {live
                  ? <button className="ghost" disabled={busy} onClick={() => void execute(() => controlObjective("pause"))}>Pause</button>
                  : <button className="ghost" disabled={busy || Boolean(run.pending && run.pending !== "createWorktree")} onClick={() => void execute(() => controlObjective("resume"))}>Resume</button>}
                <button className="ghost" disabled={busy} onClick={() => void execute(() => controlObjective("stop"))}>Stop</button>
              </div>
            )}
          </div>
        )}
        {!conversation && (terminal || !live) && (
          <button type="button" className="ghost" disabled={busy || !ready || (live && !adopt)} onClick={() => setAdopt(!adopt)}>
            {adopt ? "Cancel conversation adoption" : "Adopt existing conversation"}
          </button>
        )}
        {(!conversation || !live) && (terminal || (adopt && !live && !conversation)) && (
          <form key={`${workspace.id}:${adopt ? "existing" : "new"}`} className="controller-form" onSubmit={start}>
            {adopt && !conversation && <label>Native conversation ID<input name="threadId" placeholder="Existing Codex thread ID"
              value={draft.threadId} onChange={(event) => updateDraft({ threadId: event.target.value })} required /></label>}

            <label>Objective<textarea className="controller-objective-text" name="objective" rows={8} maxLength={2400}
              value={draft.objective} onChange={(event) => updateDraft({ objective: event.target.value })} required /></label>
            <label>Acceptance criteria<textarea className="controller-objective-text" name="criteria" rows={7} maxLength={1100}
              value={draft.criteria} onChange={(event) => updateDraft({ criteria: event.target.value })} required /></label>
            <label>Verification command
              <textarea className="controller-objective-text controller-verification-text" name="command" rows={6}
                placeholder={"Executable on the first line\nOne argument per line"} value={draft.command}
                onChange={(event) => updateDraft({ command: event.target.value })} required />
            </label>
            <div className="controller-attachments">
              <button type="button" className="ghost" disabled={busy} onClick={() => void execute(async () => {
                const selected = await pickChatFiles();
                const next = [...new Set([...files, ...selected])];
                if (next.length > 20) throw new Error("An objective can attach up to 20 files.");
                updateDraft({ files: next });
              })}>Attach files</button>
              <SelectedFiles files={files} disabled={busy}
                onRemove={(path) => updateDraft({ files: files.filter((file) => file !== path) })} />
            </div>
            {session && <div className="settings-help">
              {session.email ?? "ChatGPT"} · {session.workspaces.find((item) =>
                item.accountId === session.selectedWorkspaceAccountId)?.name || "Selected workspace"}
            </div>}
            <ObjectiveModelFields models={environment?.models ?? []} draft={draft} updateDraft={updateDraft} />
            <label className="controller-budget">{adopt ? "Token budget (optional)" : "Token budget"}<input name="budget" type="number"
              value={draft.budget} onChange={(event) => updateDraft({ budget: event.target.value })}
              min={1000} max={1_000_000_000_000} required={!adopt} /></label>
            {!adopt && <>
              <label>Working folder
                <select value={isolated ? "isolated" : "project"} onChange={(event) => updateDraft({ isolated: event.target.value === "isolated" })}>
                  <option value="project">Selected project folder</option>
                  <option value="isolated">Separate Git worktree</option>
                </select>
              </label>
              {!isolated && <div className="controller-path">{workspace.path}</div>}
            </>}
            <label className="controller-consent">
              <input type="checkbox" required key={JSON.stringify([isolated, session?.sessionId, session?.selectedWorkspaceAccountId])} />
              {adopt
                ? "Authorize the original conversation and checkout."
                : isolated
                  ? "Authorize the objective in an isolated worktree and run its verification command."
                  : "Authorize edits in the selected project folder and run its verification command."}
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
        {savedError && <div role="alert" className="controller-error">Could not list saved objectives. {savedError}</div>}
        {draftError && <div role="alert" className="controller-error">{draftError}</div>}
      </div>
    </details>
  );
}
