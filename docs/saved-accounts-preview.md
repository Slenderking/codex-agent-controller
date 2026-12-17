# Windows saved-accounts preview

The preview installer uses a separate Windows application identifier, executable name, Start menu entry and settings directory. The regular Controller can stay installed. The preview uses the existing Accounts & Workspaces page and Codex's native account-session protocol.

Use the reviewed Codex app-server build at `aa265005caab87968f6ac4696e8cec79e9912683`. Its Windows x64 executable is named `codex-app-server.exe`, with SHA-256 `949d7c542f101a43212b9b1149601270eac336ab7400b22b1ebc49d2b08d13ff` for the locally validated binary. Set that executable as the Codex binary in the preview's settings and leave extra Codex arguments empty. The preview defaults to a dedicated Codex home. To reuse the two authorized test profiles, close the preview and launch it with `CODEX_AGENT_CONTROLLER_PREVIEW_HOME` pointing to the existing disposable validation home. Keep one app-server driver active in that home during the test.

```powershell
$env:CODEX_AGENT_CONTROLLER_PREVIEW_HOME = Join-Path $env:LOCALAPPDATA 'Temp/codex-native-saved-account-keyring-live-20261217'
$runtimeTools = Join-Path $env:LOCALAPPDATA 'Temp/codex-upstream-rust-test'
$env:PATH = (Join-Path $runtimeTools 'llvm-mingw-20261215-msvcrt-x86_64/bin') + ';' + $env:PATH
& 'C:/path/to/preview/codex-agent-controller-preview.exe'
```

The local GNU LLVM build imports `libunwind.dll` from its existing toolchain. The preview installer packages the Controller. It uses the experimental Codex runtime from the configured path.

Open **Settings → Accounts & Workspaces** to discover ChatGPT accounts and Personal and organization workspaces across the shared environment and independently authorized profiles. Each home keeps its own Codex-managed credential store. Use **Add account to selected profile** when that runtime offers a native saved-account slot, or **Add isolated profile** for additional accounts. The controller places no total limit on isolated profiles. The current native saved-account protocol allows two accounts per home.

Accounts and workspaces are enabled when discovered. The account manager verifies the active login and workspace in each home and refreshes its five-hour and weekly allowances where reported. For an inactive native saved login, its workspace list comes from the last successful authorization or activation. Select it to verify its current access and fetch usage. Some workspaces require their organization's browser sign-in.

Switching selects a verified context for new work. Existing queued jobs retain their previously approved profile, worktree and thread. The preview's state, the permanent installation and each Codex home have their own storage.

The app-server applies its creator account and workspace check to saved-account conversation resumption. A project can be available in the local filesystem while an existing conversation still requires its creator context. The preview can display that restriction. It preserves the original thread checkpoint when Codex denies resumption. Home-wide background memory generation remains disabled in the shared-home app-server.
