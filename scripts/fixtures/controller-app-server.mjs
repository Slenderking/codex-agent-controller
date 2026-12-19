import { createInterface } from "node:readline";

const adopt = process.argv.includes("--adopt-fixture");
const originalThread = "5cf834db-d7fa-4976-aea5-563bc85fdcec";
const original = { id: originalThread, cwd: process.cwd(), modelProvider: "openai", ephemeral: false, status: { type: "idle" } };
let goal = adopt ? null : "complete";
let goalObjective = null;
let verifications = 0;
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
      respond(id, { thread: adopt ? original : { id: "fixture-thread", turns: [], status: { type: "idle" } } });
      break;
    case "thread/resume":
      if (!adopt || params.threadId !== originalThread || params.excludeTurns !== true || params.sandbox !== undefined) throw new Error("Incorrect native adoption");
      respond(id, { thread: original, cwd: original.cwd, model: "fixture-model", modelProvider: "openai" });
      break;
    case "account/read":
      respond(id, { account: { type: "chatgpt" } });
      break;
    case "accountSession/list":
      respond(id, { activeSessionId: "fixture-login", sessions: [{ sessionId: "fixture-login", userId: "fixture-user", selectedWorkspaceAccountId: "fixture-account", workspaces: [{ accountId: "fixture-account", name: "Fixture" }] }] });
      break;
    case "account/rateLimits/read":
      respond(id, { accountId: "fixture-account", ordinaryUsageAllowed: true });
      break;
    case "config/read":
      respond(id, { config: { model: "fixture-model" } });
      break;
    case "model/list":
      respond(id, { data: [{ model: "fixture-model", isDefault: true }], nextCursor: null });
      break;
    case "thread/start":
      if (adopt) throw new Error("Adoption attempted to create a conversation");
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
    case "thread/goal/set":
      goal = params.status;
      if (params.objective !== undefined) goalObjective = params.objective;
      respond(id, { goal: { status: goal, objective: goalObjective } });
      if (adopt && goal === "active") {
        process.stdout.write(JSON.stringify({ method: "turn/started", params: { threadId: originalThread, turn: { id: "adopted-turn" } } }) + "\n");
      } else if (goal === "active") goal = "complete";
      break;
    case "command/exec":
      respond(id, { exitCode: ++verifications === 1 ? 1 : 0 });
      break;
    default:
      process.stdout.write(JSON.stringify({ id, error: { code: -32601 } }) + "\n");
  }
}
