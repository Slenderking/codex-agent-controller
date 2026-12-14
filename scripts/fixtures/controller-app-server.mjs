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
