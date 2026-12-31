# Codex Agent Controller

A Windows desktop controller for Codex, built on CodexMonitor by Thomas Ricouard and its contributors. The upstream MIT license is included in the repository and installer. See [upstream attribution](docs/upstream-attribution.md).

Windows validation runs in GitHub Actions. The Windows job publishes the NSIS installer as a workflow artifact after the build and smoke checks. Install or update the official Codex application or CLI separately if it is unavailable on the system.

Development installer uploads expire after two days. Use `retention-days: 1` for temporary test artifacts. The current smoke test uses runner-local files and uploads only the installer.

```powershell
npm ci
npm run tauri:dev:win
npm run tauri:build:win -- --bundles nsis --target x86_64-pc-windows-msvc
```

The [implementation plan](docs/implementation-plan.md) describes the acceptance gates. The [roadmap](docs/roadmap.md) covers project recovery from connected services.

## Chat with Codex

Open **Chats** in local mode. Choose **New chat** for a chat without a project, or choose a project folder before sending. The composer uses the installed Codex runtime and its model, reasoning, access, skills and connected app controls. The paperclip attaches local files before sending. In Chats and conversation views, images selected with the picker are passed to Codex as image inputs. The objective form accepts attachments next to the verification command. The controller copies selected documents and objective files into local app storage and gives Codex access through its existing file tools. These copies remain available for saved conversations and objectives.

The chat library checks read access with Codex before listing conversations, including older local threads that lack workspace ownership metadata. It uses Codex's native project list when available and reads older local project metadata as a fallback. It keeps the original conversation IDs. Use **Refresh local chats** after changing projects in the official app. Importing the list does not start a conversation or an objective.

Open a saved chat to see its messages. **Load older messages** fetches earlier native history when more is available. If the original folder is missing, the transcript opens in history-only mode. Opening a chat or picking a folder for normal chat does not register a project. Right-click a conversation to archive or delete it. Use **Archived chats** to view and restore archived history. Conversations with saved run checkpoints are protected. Right-click a run or a queue row to access its available controls. **Archive run** removes a finished or stopped run from the active view and keeps its checkpoint, conversation, and worktree.

In an existing chat from a Git checkout, choose **Add objective** or send a directive such as `/goal Fix the failing import tests`. Review the objective, enter criteria and a verification command, and authorize the same native thread. Use a project folder before starting a conversation that you plan to hand to the scheduler. The controller checks that the original conversation belongs to the selected checkout.

To start an objective from a ZIP, attach it in **Chats** with a project folder selected. Send the ZIP by itself, send `/goal` with it, or choose **Start from ZIP**. Review the imported settings and exact verification arguments, then select **Authorize and start**. In the chat of a verified objective, this applies the follow-up to the same conversation and checkout. Codex must still be able to open the original conversation under its authorized workspace.

A ZIP can contain an `objective.json` at its root:

```json
{
  "objective": "Finish the import migration.",
  "acceptanceCriteria": "The migration preserves existing records and its regression tests pass.",
  "verificationCommand": ["npm.cmd", "test"],
  "tokenBudget": 50000
}
```

In JSON, `modelSettings` can set `model`, `reasoningEffort`, and `fallback` (`eligibleAlternative` or `requireSelection`). Markdown setup files can use **Objective**, **Acceptance criteria**, **Verification command**, and **Token budget** headings. Put the command in a JSON array or put each argument on its own line after the executable. Optional headings are **Preferred model**, **Reasoning effort**, and **Model fallback**. Give a ZIP containing several setup files one root `objective.json` to choose which to import. To send a ZIP for discussion, attach it to a regular message.

When Codex reports a usage limit during a normal chat, the controller can check enabled, permitted workspaces and saved sessions exposed by that Codex home. It verifies live usage and native thread access before continuing. If Codex denies access to that thread, requires sign-in or cannot confirm a matching model, the reason is shown in the original conversation. Separately stored profiles continue to use the autonomous scheduler's existing recovery path.

## Run a coding objective

1. Sign in through the official Codex application and configure its Windows sandbox. The controller discovers the installed CLI, uses the current Windows user's Codex home and checks the effective sandbox before activating a goal.
2. Add a clean Git repository with an existing commit. Open **Autonomous objective** on its workspace page and enter the objective, testable acceptance criteria and token budget.
3. Enter a verification executable on the first line and each argument on its own line. For a Node project, for example, use the local executable and the path to its test script. Use checks that can run with existing dependencies inside the isolated worktree.
4. Grant worktree access and select **Start objective**. The panel shows progress, the separate worktree path and the verification exit code. Use **Pause**, **Resume** or **Stop** to manage the run.

In the objective form, choose a preferred model and reasoning effort from the connected workspace's catalog, or leave either at its workspace/configured default. The choices and fallback behavior are saved with the objective. An eligible fallback may use the approved workspace's model or a supported reasoning effort; select **Pause if selection is unavailable** to require your explicit selection and resume when it becomes available. The status shows the last confirmed model and reasoning effort (when reported). Model choices do not change provider usage or project execution permissions.

The controller keeps checkpoints in the current user's local application data. It creates `.codex-agent-worktrees` alongside the selected repository so the Windows sandbox can traverse the path when running project tools. Restarting after a crash reconciles the saved thread and permissions before any new work. A normal app exit pauses the run. The controller keeps source changes in the worktree for review and uses a repository-only execution policy. The interactive Codex views use the original profile and its authorized integrations.

## Optional Windows restart

The [restart helper](scripts/windows-restart.ps1) registers a Task Scheduler entry for the signed-in user. It starts the installed app's watchdog mode, which can relaunch the GUI after a crash, up to three times. Launch through the task while enabled. A normal Quit saves a pause and exits successfully. The installer does not enable startup automatically.

```powershell
./scripts/windows-restart.ps1 -Action Enable -ControllerExe 'C:\path\to\installed\codex-monitor.exe'
./scripts/windows-restart.ps1 -Action Start
```

Use `-Action Status` to see the task and `-Action Disable` after quitting to remove it. Worktrees and checkpoints are independent of this task. [Windows Task Scheduler restart settings](https://learn.microsoft.com/en-us/windows/win32/taskschd/tasksettings-restartcount)

On Windows, the controller uses software rendering for its WebView2 window when it detects the RivaTuner Statistics Server overlay in Program Files. This avoids an overlay crash that can leave the controller running with a blank window.

The local recovery log is at `%LOCALAPPDATA%\io.github.slenderking.codex-agent-controller\controller\recovery.jsonl`. It records checkpoint transitions, retry times, conversation locks and managed Codex session restarts. It keeps one previous file and excludes credentials, prompts, tool output and account details.
