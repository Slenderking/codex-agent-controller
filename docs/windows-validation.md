# Windows validation

The implementation branch preserves the audited CodexMonitor history. Windows Actions builds an x64 NSIS artifact. The workflow tests a fresh install, main-window launch, clean shutdown and uninstall. Use the artifact from the specific revision under review. The CI installer is unsigned.

For daily use, install in a stable per-user directory. Run subsequent installers against that same location. Settings and saved workspaces are under `%APPDATA%\io.github.slenderking.codex-agent-controller`. The integration registry, queue and recovery checkpoints are in `%LOCALAPPDATA%\io.github.slenderking.codex-agent-controller\controller`. Keep these directories when updating and keep recovered repositories in their existing locations. Settings → About shows the running version, full source commit and executable path.

## Verified locally on Windows

- The frontend type check and production build passed. Vitest 5.1.2 passed all 999 frontend tests. The production npm audit reported zero advisories. The full npm audit reported 11 moderate tooling findings.
- The installed official Codex 0.177.4 resolved through its Windows package when the CLI was absent from the ordinary user and machine PATH. A read-only probe matched the signed-in ChatGPT workspace with the account-bound usage response. Interactive account switching and service reconnection were outside the probe.
- A disposable repository exercised restricted app-server execution with the existing ChatGPT login. External MCP registrations were disabled for that thread, and networked shell execution was disabled. The native goal completed in one turn. The same independent check returned exit code 1 before the goal and 0 after it. This tested the app-server contract using a standalone driver. It did not use the packaged desktop controls.
- An initial verification under AppData failed because the Windows sandbox denied Node's access to a parent directory. The controller places the worktree alongside the repository while keeping checkpoints in private application data. A deliberately smaller goal budget hit the native budget limit and stopped.
- The optional Task Scheduler helper passed PowerShell parsing and its registration dry run. The local machine's task remains disabled. Local Cargo verification reached the missing MSVC linker, so Windows Actions is the native build and test environment.

## Windows CI

- The foundation passed the Windows installer and smoke checks. [Foundation run](https://github.com/Slenderking/codex-agent-controller/actions/runs/49375433951)
- Initial supervisor runs found missing Tokio macro features and API changes in Git2 0.21. The branch enables the macros and adapts the Git callers to the new fallible return types. The pull request tracks current results. [Implementation PR](https://github.com/Slenderking/codex-agent-controller/pull/2)

Production signing, upgrade and rollback, prolonged resource use, real usage exhaustion and restoration, cross-workspace switching, and unattended relaunch after a whole application crash require further verification.

## Preview review

- The packaged desktop completed a real native goal in a disposable repository using the existing ChatGPT login. The UI showed Verified, the checkpoint recorded exit code 0, and a second independent check passed. The original source checkout stayed clean.
- Install, forced process termination and relaunch, normal Quit, and uninstall passed on the Windows runner. [Preview run](https://github.com/Slenderking/codex-agent-controller/actions/runs/49390579215)
- The standalone app-server removes inherited Codex desktop routing and IPC variables while retaining the user's Codex home. Objective preflight, worktree checkout and fingerprinting use the shipped libgit2 binding so those operations do not invoke external Git hooks or filters before the sandbox.
