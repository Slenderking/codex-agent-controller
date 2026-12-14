# Codex Agent Controller — engineering instructions

The [CodexMonitor guide](docs/codexmonitor-agent-guide.md) applies to the imported source. Follow the controller requirements below when they differ.

## Goal
Build a local-first Windows desktop application for persistent, unattended Codex development. The operator selects a repository, defines an objective and acceptance criteria, starts the agent, and can monitor, pause, stop, and resume work. Reuse mature upstream software rather than creating a second Codex client.

## Phase 1 — audit before implementation
- Primary candidate: https://github.com/Dimillian/CodexMonitor — existing desktop UI, Codex integration, Git tooling and workspace/thread management.
- Architecture reference: https://github.com/openai/symphony and its SPEC.md — orchestration, isolation, scheduling and recovery.
- Protocol authority: https://developers.openai.com/codex/app-server/ and the official openai/codex app-server README.
- Inspect current upstream source, releases, licenses, dependencies, Windows support and existing tests. Record exact commit SHAs. Check whether CodexMonitor already has orchestration or Symphony-related features before designing replacements.
- Build and run upstream test suites in an isolated checkout where possible. Record commands, results, blockers, and unverified claims in docs/upstream-audit.md.
- Select the smallest viable architecture based on evidence. Prefer extending CodexMonitor if its Windows build and architecture are suitable; retain upstream history, attribution and notices when importing. Do not copy entire unrelated services or duplicate working functionality.

## Target capabilities
- Native graphical interface with project selection, objective, acceptance criteria, live logs, current state, session history, and start/pause/stop/resume controls.
- Persistent autonomous loop: use Codex to plan, implement, test, diagnose and finish tasks; ordinary application code handles scheduling and state transitions.
- Durable checkpoints, official thread resumption, crash and network recovery, idempotency, bounded retries, and clean process shutdown.
- Official authentication, user-directed account/workspace selection, isolated workspace data, and documented usage monitoring. On exhausted usage, persist state and resume when authorized capacity becomes available; never bypass service limits or transfer private workspace data without authorization.
- Git integration, isolated worktrees where useful, explicit configurable commit/push permissions. No forced pushes or destructive operations by default.
- Run locally without a second AI service or subscription in the normal subscription-backed mode.

## Engineering rules
- Keep the implementation simple, minimal and compatible with the upstream stack. Do not add a separate Python controller, database, framework, or AI service unless a demonstrated need justifies it.
- Reuse existing UI components and protocol adapters. Keep credentials out of source, logs, checkpoints, and Git.
- Preserve upstream license and notices; document modifications and upstream synchronization strategy.
- Start with one project and one running agent; add concurrency only after the core lifecycle is reliable.
- Ensure automatic operation is scoped to an explicitly selected repository and permissions; do not silently elevate sandbox or approval settings.
- Verify completion against acceptance criteria and actual test results, not an agent's self-reported success alone. Surface repeated failure and stop conditions.
- Use mocked protocol events and deterministic state-machine tests for normal completion, quota exhaustion/reset, pause/stop, failed tests, interrupted turns, process crashes and restart.
- Run relevant lint, type checks, unit/integration tests and production build. Configure Windows CI when appropriate. Report skipped tests and unavailable dependencies; do not claim a live authenticated run or Windows verification without evidence.
- Never commit secrets, local authentication files, real user session logs, or generated dependency directories.
- Keep commits focused and avoid unrelated modifications. Do not push implementation changes to main without explicit authorization.

## First milestone
Deliver the upstream audit, a reasoned choice of foundation, and a concise implementation plan. Do not import or modify application source until the audit is complete and the operator approves the choice. The previous standalone prototype is not part of this repository and is not the selected architecture.
