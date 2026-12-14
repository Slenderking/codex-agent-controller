# Codex Agent Controller

A Windows desktop controller for Codex, built on CodexMonitor by Thomas Ricouard and its contributors. The upstream MIT license is included in the repository and installer. See [upstream attribution](docs/upstream-attribution.md).

Windows validation runs in GitHub Actions. The Windows job publishes the NSIS installer as a workflow artifact after the build and smoke checks. Install or update the official Codex application or CLI separately if it is unavailable on the system.

```powershell
npm ci
npm run tauri:dev:win
npm run tauri:build:win -- --bundles nsis --target x86_64-pc-windows-msvc
```

The [implementation plan](docs/implementation-plan.md) describes the acceptance gates. The [roadmap](docs/roadmap.md) covers project recovery from connected services.
