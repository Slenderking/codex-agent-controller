import { createInterface } from "node:readline";

let goal = "complete";
let verifications = 0;
const respond = (id, result) => process.stdout.write(JSON.stringify({ id, result }) + "\n");

for await (const line of createInterface({ input: process.stdin })) {
  const { id, method, params } = JSON.parse(line);
  if (id == null) continue;
  switch (method) {
    case "initialize":
      respond(id, { userAgent: "controller fixture" });
      break;
    case "thread/read":
      respond(id, { thread: { id: "fixture-thread", turns: [], status: { type: "idle" } } });
      break;
    case "thread/start":
      respond(id, { thread: { id: "fixture-recovery" }, modelProvider: "openai", approvalPolicy: params.approvalPolicy, sandbox: { type: "readOnly" } });
      break;
    case "mcpServerStatus/list":
      respond(id, { data: [], nextCursor: null });
      break;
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
      respond(id, { goal: { status: goal, tokensUsed: 130 } });
      break;
    case "thread/goal/set":
      goal = params.status;
      respond(id, { goal: { status: goal } });
      if (goal === "active") goal = "complete";
      break;
    case "command/exec":
      respond(id, { exitCode: ++verifications === 1 ? 1 : 0 });
      break;
    default:
      process.stdout.write(JSON.stringify({ id, error: { code: -32601 } }) + "\n");
  }
}
