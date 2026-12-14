# Project recovery roadmap

The [first project recovery release](project-recovery.md) uses approved local folders, named rclone connections and GitHub CLI to find backups and source revisions. It stages a selected source, extracts structured evidence from conversation backups and submits one approved project at a time to the existing supervisor. It persists the queue, advances after verified or blocked runs and leaves usage recovery to the active run supervisor.

1. Evaluate supported app-server capabilities for consented, automated transfer through already connected ChatGPT apps. Use existing authorization whenever those capabilities are available.
2. Compare candidate revisions, Git ancestry and file hashes across sources. Keep competing copies and surface ambiguities during review.
3. Use the existing native goal to reconcile more natural-language history when structured notes are insufficient. Preserve source evidence and the operator's reviewed acceptance criteria.
4. Verify live provider consent, refresh, revocation and policy across identities and workspaces.

## Local integration and plugin management

The Integrations page shows the current Codex session's local capabilities and account-bound apps. It manages settings through Codex and launches authorized provider flows. Expand provider-specific status, reauthorization and revocation only through supported operations on the correct grant. See [integration ownership and reuse](integration-manager.md).
