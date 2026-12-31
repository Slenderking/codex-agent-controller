import { createInterface } from "node:readline";
import { realpathSync } from "node:fs";
import { resolve } from "node:path";

const adopt = process.argv.includes("--adopt-fixture");
const startInProject = process.argv.includes("--start-in-project");
const savedWorktree = process.argv.includes("--saved-worktree-fixture");
let account = "fixture-account";
let exhausted = false;
let membershipFailure = null;
let renewals = 0;
let login = "fixture-login";
let user = "fixture-user";
const originalThread = "5cf834db-d7fa-4976-aea5-563bc85fdcec";
const original = { id: originalThread, path: resolve("value.txt"), cwd: process.cwd(), modelProvider: "openai", ephemeral: false, status: { type: "idle" } };
let originalThreadActive = false;
let threadReadUnavailable = false;
let accountReadUnavailable = false;
let denyWorkspaceResume = false;
let failSwitchBack = false;
let readOnlyWorkspace = false;
let loadedModel = "fixture-model";
let loadedEffort = "low";
let goal = adopt ? null : "complete";
let goalObjective = null;
let steeredMessage = null;
let verifications = 0;
let projectThreadStarts = 0;
const respond = (id, result) => process.stdout.write(JSON.stringify({ id, result }) + "\n");
const connectedHistory = process.argv.includes("--connected-history-fixture");

for await (const line of createInterface({ input: process.stdin })) {
  const { id, method, params } = JSON.parse(line);
  if (id == null) continue;
  switch (method) {
    case "initialize":
      respond(id, { userAgent: "controller fixture" });
      break;
    case "thread/read":
      if (threadReadUnavailable) break;
      original.status.type = originalThreadActive ? "active" : "idle";
      original.model = loadedModel;
      original.reasoningEffort = loadedEffort;
      if (savedWorktree && params.includeTurns) {
        original.turns = [{ id: "adopted-turn", status: "inProgress", items: steeredMessage ? [
          { type: "userMessage", id: "steer-1", content: steeredMessage },
        ] : [] }];
      }
      respond(id, { thread: adopt || savedWorktree ? original : { id: "fixture-thread", turns: [], status: { type: "idle" } } });
      break;
    case "thread/loaded/list":
      respond(id, { data: [], nextCursor: null });
      break;
    case "fixture/thread-read-unavailable":
      threadReadUnavailable = params.enabled;
      respond(id, {});
      break;
    case "thread/settings/update":
      if (!adopt || params.threadId !== originalThread || params.sandboxPolicy || params.approvalPolicy || originalThreadActive) {
        throw new Error("Changed an active thread or modified the original permissions");
      }
      loadedModel = params.model;
      loadedEffort = params.effort;
      respond(id, {});
      break;
    case "thread/resume":
      if (exhausted && account !== "business") throw new Error("Resume attempted in an exhausted workspace");
      if (savedWorktree) {
        if (params.threadId !== originalThread || params.cwd !== original.cwd ||
            params.sandbox !== "workspace-write" || params.approvalPolicy !== "on-request") {
          throw new Error("Worktree resume changed the thread, checkout or permissions");
        }
        if (denyWorkspaceResume) {
          process.stdout.write(JSON.stringify({ id, error: {
            code: -32600, message: "This thread was created with a different ChatGPT account or workspace.",
          } }) + "\n");
          break;
        }
        loadedModel = params.model;
        loadedEffort = params.config.model_reasoning_effort;
        respond(id, { thread: original, cwd: original.cwd, model: loadedModel, reasoningEffort: loadedEffort,
          modelProvider: "openai", approvalPolicy: params.approvalPolicy, approvalsReviewer: params.approvalsReviewer,
          sandbox: readOnlyWorkspace ? { type: "readOnly", networkAccess: false } :
            { type: "workspaceWrite", networkAccess: false, writableRoots: [], excludeTmpdirEnvVar: true, excludeSlashTmp: true } });
        break;
      }
      if (params.sandbox === "workspace-write" && user === "another-user" && params.threadId === originalThread) {
        respond(id, { thread: original, cwd: original.cwd, model: loadedModel, reasoningEffort: loadedEffort, modelProvider: "openai",
          approvalPolicy: params.approvalPolicy, approvalsReviewer: params.approvalsReviewer,
          sandbox: { type: "workspaceWrite", networkAccess: false, writableRoots: [], excludeTmpdirEnvVar: true, excludeSlashTmp: true } });
        break;
      }
      if (!adopt || params.threadId !== originalThread || params.excludeTurns !== true || params.sandbox !== undefined) throw new Error("Incorrect native adoption");
      respond(id, { thread: original, cwd: original.cwd, model: loadedModel, reasoningEffort: loadedEffort, modelProvider: "openai" });
      break;
    case "account/read":
      if (accountReadUnavailable) break;
      if (params.refreshToken) {
        renewals++;
        if (membershipFailure === "changed") user = "unexpected-user";
        if (membershipFailure !== "expired") membershipFailure = null;
      }
      respond(id, { account: { type: "chatgpt" } });
      break;
    case "accountSession/list":
      if (params.refreshWorkspaceMetadata && membershipFailure) {
        const message = membershipFailure === "busy"
          ? "Finish or cancel the current login before refreshing workspaces"
          : "This account needs to sign in again";
        process.stdout.write(JSON.stringify({ id, error: { code: -32600, message } }) + "\n");
        break;
      }
      respond(id, { activeSessionId: login, sessions: [{ sessionId: login, userId: user, selectedWorkspaceAccountId: account, workspaces: [
        { accountId: "fixture-account", name: "Fixture", canAccessWithSession: true },
        { accountId: "browser-required", name: "Reauthentication only", canAccessWithSession: false },
        { accountId: "business", name: "Business", canAccessWithSession: true },
      ] }] });
      break;
    case "accountSession/switch":
      if (params.allowBrowserLogin !== false || params.sessionId !== "fixture-login" ||
          (params.accountId !== "business" && !(savedWorktree && params.accountId === "fixture-account"))) {
        throw new Error("Invalid workspace handoff");
      }
      if (failSwitchBack && params.accountId === "fixture-account") {
        process.stdout.write(JSON.stringify({ id, error: {
          code: -32600, message: "Workspace switch rejected",
        } }) + "\n");
        break;
      }
      account = params.accountId;
      respond(id, {});
      break;
    case "fixture/exhaust":
      exhausted = true;
      respond(id, {});
      break;
    case "fixture/account-read-unavailable":
      accountReadUnavailable = params.enabled;
      respond(id, {});
      break;
    case "fixture/finish-turn-at-limit":
      exhausted = true;
      originalThreadActive = false;
      respond(id, {});
      process.stdout.write(JSON.stringify({
        method: "turn/completed",
        params: { threadId: originalThread, turn: { id: "adopted-turn", status: "completed" } },
      }) + "\n");
      break;
    case "fixture/deny-workspace-resume":
      denyWorkspaceResume = params.denied;
      respond(id, {});
      break;
    case "fixture/fail-switch-back":
      failSwitchBack = params.enabled;
      respond(id, {});
      break;
    case "fixture/read-only-workspace":
      readOnlyWorkspace = params.enabled;
      respond(id, {});
      break;
    case "fixture/membership-failure":
      membershipFailure = params.kind;
      renewals = 0;
      respond(id, {});
      break;
    case "fixture/renewals":
      respond(id, { renewals });
      break;
    case "fixture/thread-active":
      originalThreadActive = params.active === true;
      respond(id, {});
      break;
    case "fixture/change-login":
      login = "another-login";
      user = "another-user";
      respond(id, {});
      break;
    case "account/rateLimits/read":
      respond(id, { accountId: account, ordinaryUsageAllowed: !exhausted || account === "business",
        rateLimits: { primary: { usedPercent: exhausted && account !== "business" ? 100 : 0, resetsAt: Math.floor(Date.now()/1000) + 600 } }
      });
      break;
    case "config/read":
      respond(id, { config: { model: "fixture-model" } });
      break;
    case "model/list":
      if (params.cursor === "more") {
        respond(id, { data: [{ model: "project-model", defaultReasoningEffort: "high" }], nextCursor: null });
      } else {
        respond(id, { data: [{ model: "fixture-model", isDefault: true, defaultReasoningEffort: "low" }],
          nextCursor: adopt && account !== "business" ? "more" : null });
      }
      break;
    case "thread/start":
      if (adopt && startInProject) {
        if (++projectThreadStarts !== 1 || realpathSync.native(params.cwd) !== realpathSync.native(original.cwd)) {
          throw new Error("Expected one native conversation in the selected checkout");
        }
        respond(id, { thread: original, cwd: original.cwd });
        break;
      }
      if (adopt || savedWorktree) throw new Error("Resumption attempted to create a conversation");
      respond(id, { thread: { id: "fixture-recovery" }, modelProvider: "openai", approvalPolicy: params.approvalPolicy, sandbox: { type: "readOnly" } });
      break;
    case "mcpServerStatus/list":
      respond(id, {
        data: connectedHistory ? [{
          name: "codex_apps",
          tools: {
            "google_drive.list_folder_page": { annotations: { readOnlyHint: true } },
            "google_drive.fetch": { annotations: { readOnlyHint: true } },
            "dropbox.list_folder": { annotations: { readOnlyHint: true } },
            "dropbox.fetch": { annotations: { readOnlyHint: false } },
          },
        }] : [],
        nextCursor: null,
      });
      break;
    case "mcpServer/tool/call": {
      if (!connectedHistory) throw new Error("Unexpected connected app call");
      const { tool, arguments: args } = params;
      if (tool === "google_drive.list_folder_page" && args.url === "https://drive.google.com/drive/folders/allowed-folder") {
        if (!args.page_token) {
          respond(id, { structuredContent: { files: [], next_page_token: "next" } });
        } else if (args.page_token === "next") {
          respond(id, { structuredContent: { files: [
            { id: "approved-file", file_or_folder: "file", title: "Atlas backup.md", size: "20" },
            { id: "binary-file", file_or_folder: "file", title: "Atlas archive.zip", size: "100" },
          ] } });
        }
      } else if (tool === "google_drive.fetch" && args.url === "https://drive.google.com/file/d/approved-file/view") {
        respond(id, { structuredContent: { id: "approved-file", content: "An approved backup." } });
      } else if (tool === "dropbox.list_folder" && args.path === "/Atlas backups" && args.recursive === false) {
        respond(id, { structuredContent: { entries: [
          { file_id: "approved-file", object_type: "file", name: "Atlas backup.txt", file: { size: 20 } },
        ], has_more: false } });
      } else {
        throw new Error("Unexpected connected app request");
      }
      break;
    }
    case "thread/unsubscribe":
      respond(id, {});
      break;
    case "turn/start":
      if (!params.outputSchema) {
        process.stdout.write(JSON.stringify({ id, error: { code: -32602 } }) + "\n");
        break;
      }
      respond(id, { turn: { id: "fixture-analysis" } });
      for (const [itemId, phase, text] of [
        ["progress", "commentary", "I am reviewing the backed-up evidence."],
        ["answer", "final_answer", '{"objective":"Repair Atlas search"}'],
      ]) {
        process.stdout.write(JSON.stringify({
          method: "item/agentMessage/delta",
          params: { threadId: "fixture-recovery", turnId: "fixture-analysis", itemId, delta: text },
        }) + "\n");
        process.stdout.write(JSON.stringify({
          method: "item/completed",
          params: { threadId: "fixture-recovery", turnId: "fixture-analysis", item: { id: itemId, type: "agentMessage", phase, text } },
        }) + "\n");
      }
      process.stdout.write(JSON.stringify({
        method: "turn/completed",
        params: { threadId: "fixture-recovery", turn: { id: "fixture-analysis", status: "completed" } },
      }) + "\n");
      break;
    case "thread/goal/get":
      respond(id, { goal: goal == null ? null : { status: goal, tokensUsed: 130, objective: goalObjective } });
      break;
    case "thread/goal/clear":
      if (params.threadId !== originalThread || params.origin !== "user" || !["complete", "paused"].includes(goal)) {
        throw new Error("Follow-up attempted to clear the wrong or active goal");
      }
      goal = null;
      goalObjective = null;
      respond(id, { cleared: true });
      break;
    case "thread/goal/set":
      goal = params.status;
      if (params.objective !== undefined) goalObjective = params.objective;
      respond(id, { goal: { status: goal, objective: goalObjective } });
      if ((adopt || savedWorktree) && goal === "active") {
        process.stdout.write(JSON.stringify({ method: "turn/started", params: { threadId: originalThread, turn: { id: "adopted-turn" } } }) + "\n");
      } else if (goal === "active") goal = "complete";
      break;
    case "turn/steer":
      if (!savedWorktree || account !== "business" || goal !== "active" ||
          params.threadId !== originalThread || params.expectedTurnId !== "adopted-turn") {
        throw new Error("Steer targeted the wrong controller session or turn");
      }
      steeredMessage = params.input;
      respond(id, { turnId: "adopted-turn" });
      break;
    case "command/exec":
      respond(id, { exitCode: ++verifications === 1 ? 1 : 0 });
      break;
    default:
      process.stdout.write(JSON.stringify({ id, error: { code: -32601 } }) + "\n");
  }
}
