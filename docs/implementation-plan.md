# Implementation plan for the Windows Codex controller

**Status — proposed, awaiting operator approval.** This is a documentation milestone. No source import, implementation or release work is authorized by this plan. See the [upstream audit](upstream-audit.md) for pinned revisions, test results and limitations.

## Decision requested

Approve extending [CodexMonitor at dd61b9a](https://github.com/Dimillian/CodexMonitor/commit/dd61b9abd37de5ded86e82b9fe8a83fd49d46fa5) with a small Rust supervisor and the existing React/Tauri interface. Use the user's installed official Codex app-server, initially validating [0.177.4](https://github.com/openai/codex/commit/50c90d2e9294930c2a5ee77eb106498f1e2a096e). Use native thread goals to let Codex plan, implement, test and debug. Adopt Symphony's single-owner reconciliation, backoff and workspace isolation.

Start with one selected Git project, one worktree, one goal and one active run per Windows user. Keep shared Codex configuration, authentication and service connections under Codex ownership. No new AI service, Python controller, database, tracker dependency, desktop click automation or additional network listener. Keep the official desktop available for host-only features.

## Ownership and data flow

| Owner | Responsibility |
| --- | --- |
| React in the existing desktop shell | Select the project and account context, capture objective and acceptance criteria, show effective access, controls, live work, costs, retry time, history and verification evidence. Rendering or closing a panel cannot schedule work. |
| One Tokio task in the shared Rust backend | Serialize commands, server events and timers. Own intent, checkpoints, exclusive execution, verification, policy, cancellation and retries. Reuse the IPC boundary, transport reader and Git helpers. Keep remote control disabled for this milestone. |
| Official app-server over local stdio | Own credentials, effective configuration, capabilities, thread history, goal progress, tool execution, approvals, streaming and model decisions. An active goal can start its own turns. Never enqueue parallel continuation prompts. |

Keep a versioned per-run JSON record outside the project in user-private application storage. Use a single-writer OS lock, flushed same-directory temporary file, atomic replacement and last-known-good recovery. Persist the run ID and generation, repository and worktree identities, branch and base revision, objective and criteria, approved scope, non-secret account/workspace binding, thread and turn IDs, desired and observed state, pending operation, retry deadline, budgets and compact evidence references. Keep credentials, raw RPC payloads, private tool output and copied transcripts out. On corruption, disk failure or ambiguous ownership, stop dispatch and preserve the worktree.

## Delivery sequence after approval

### 1. Prove a safe Windows foundation

- Integrate Monitor with history on a review branch. Preserve the controller brief, upstream notices and the audited merge base. Establish a clean Windows x64 CI baseline for frontend lint, types, unit tests, production build, Rust checks/tests and Tauri debug build. Reproduce the locale failure, then make the assertion portable.
- Address the Tauri advisory and triage lockfile findings before exposing real profiles. Replace upstream identity and update configuration, disable upstream telemetry, restrict assets, CSP and IPC, and separate controller preferences from global Codex writes.
- Confirm Windows packaging, process cleanup and WebView2 availability on a clean VM. Verify executable resolution including spaces, non-ASCII paths and missing dependencies.

**Gate.** Produce an installable test build and exercise launch, diagnostics and clean shutdown. If this fails, resolve the native blockers and reassess the foundation before expanding scope.

### 2. Establish environment and protocol compatibility

- Discover the existing executable, home, profile, Windows principal and trusted cwd. Check version, initialize with an honest client identity, generate fixtures from the supported schema and validate responses. Use the same user context for restarts. Never clone the authentication directory.
- Replace null `account/read` parameters and JWT fallback. Bind the run to the confirmed user and workspace. Refresh requirements and inventory on account or policy changes. Allow user-directed login or supported workspace switching only after quiescing work. Do not select another account to obtain capacity.
- Reuse the app, skill, history and MCP views. Fix `skills/list` to use `cwds`. Discover installed plugins, enabled skills, accessible and enabled apps, thread-specific MCP readiness and account-filtered history. Page and refresh asynchronously. Show unavailable, disabled and desktop-only items separately. Distinguish the ChatGPT workspace from the local project. Do not silently reinstall or reconnect services.
- Preserve managed policy and explicit grants. Route typed command, file, permission, user-input and MCP requests to existing approval UI. Block unsupported prompts or unavailable required integrations. Never inherit a broader command-prefix approval implicitly.

**Gate.** Compare discovery with a consenting desktop profile, a clean profile and two distinct projects. Confirm the shared profile works without reauthentication where supported, settings remain unchanged and no private data crosses accounts. Test a read-only service action only with explicit authorization. Require goal support for autonomous mode.

### 3. Deliver one verified objective end to end

- Preflight the selected repository, canonical path, worktree containment, trust, permissions, test commands, budgets and required integrations. Create an isolated branch/worktree using existing Git helpers. Grant commit, push and PR creation independently, off by default. Enforce grants on both controller actions and agent tools. Keep destructive cleanup, automatic merges and force pushes unavailable.
- Persist Start intent before effects. Create a durable thread under the effective sandbox, save its ID, set a paused goal containing the objective and criteria, then activate once. Subscribe before activation. Monitor goal status, turn IDs, terminal errors, diffs, approvals and worktree activity in Rust even with no visible panel.
- Once Codex reports completion, run the preapproved checks on the actual resulting tree under equal or stricter permissions. Record command, exit status, revision and working-tree fingerprint, plus a bounded redacted result. Invalidate evidence after edits. Return failed checks to the same thread for bounded repair only when idle. Block repeated identical failures or unverifiable criteria for review. Require all criteria to pass before marking success.

**Gate.** A deterministic fixture fails a test, receives a correction and passes on the final tree. A false success, stale result or unauthorized publication cannot complete the run.

### 4. Prove control, crash recovery and capacity handling

| Trigger | Durable behavior |
| --- | --- |
| Pause | Save paused intent and cancel timers first. Pause the goal, interrupt any current turn, await or reconcile terminal status and retain the worktree. A late event cannot restart work. If a crash leaves the stored goal active despite paused intent, verify ownership, pause it before attach and confirm the new status. If that cannot be confirmed, stay detached. |
| Stop | Invalidate the generation and persist terminal intent. Quiesce the goal and active turn, stop owned checks and release resources. Preserve history and changes. Starting again requires an explicit new run. |
| Resume or restart | Acquire the lock. Verify intent, account, workspace, grants, budget, capacity and tree identity first. Inspect `thread/read` with turns and `thread/goal/get` before attaching. An active goal can continue on `thread/resume`. Do not also start a turn. Reactivate a paused goal only after authorization. |
| Crash, disconnect or lost acknowledgement | Reconnect with capped exponential backoff and jitter. Use a retry count and wall-clock limit, then block with the last diagnosis. Respect server retries. Reconcile session, files, Git and any remote effect before repeating an operation. Never rely on request IDs for exactly-once execution. If a thread or side effect cannot be identified safely, block for review. |
| Quota exhausted | Persist waiting state and a bounded wake time. Recheck on wake, reconnect or limit change. Require fresh affirmative ordinary usage for the same identity and no remaining block. Unknown stays waiting. A goal token budget or repeated failure requires review, independently of quota reset. |
| Process exit or reboot | Offer minimize-to-tray. In opt-in persistence mode, launch the same GUI through Windows Task Scheduler under the signed-in user, with bounded restart on failure and an explicit lifetime. Route manual starts through the same task while enabled. An intentional Quit records pause and suppresses restart. Close stdin and wait before terminating only owned descendants. Reconcile after sleep. |

**Gate.** With a fake clock and mocked protocol, test duplicate and reordered events, two launches, crash before and after each write or acknowledgement, network loss, exhausted and restored quota, wrong identity, revoked access, interrupted tests, budget limits, stop during backoff and restart while paused. Reproduce with real Windows child termination and the loopback provider. No duplicate prompts, commits, pushes or orphaned workers.

### 5. Release validation

Build an x64 NSIS installer with project-owned signing and notices. Test clean install, upgrade, rollback, uninstall, sign-in restart, long paths, junctions and locked files. Measure process-tree memory, CPU, disk, IPC backlog and recovery latency during idle and overnight runs. Verify bounded retention, responsive controls and no unexpected outbound telemetry. Complete authorized live subscription, integration and recovery checks separately from mocks. Keep concurrency and remote hosting deferred until these gates pass.

## Maintenance

Keep the delta concentrated in the shared supervisor, existing protocol adapter and run UI. Record upstream commits and changes. Review Monitor updates on a separate branch, compare Codex schemas before widening supported versions and rerun the compatibility, security and Windows matrices. Revisit the Symphony adapter only if real multi-issue scheduling becomes a requirement.
