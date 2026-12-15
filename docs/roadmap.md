# Project recovery roadmap

The [current project recovery workflow](project-recovery.md) groups approved local, rclone and GitHub sources. It compares source files, preserves unique files from older backups and passes relevant history in bounded segments to Codex for objective reconstruction. The existing supervisor persists and executes approved projects in order.

1. Extend connected-app retrieval when the current workspace exposes documented, read-only download tools for the approved source. Verify consistent private GitHub archive transfer and Drive and Dropbox connector compatibility.
2. Compare Git ancestry for diverging source repositories and surface deletions explicitly in the recovered-file review.
3. Check provider consent, refresh, revocation, provider-account identity and managed policy across real workspaces.

## Local integration and plugin management

The Integrations page shows the current Codex session's local capabilities and account-bound apps. It manages settings through Codex and launches authorized provider flows. Expand provider-specific status, reauthorization and revocation only through supported operations on the correct grant. See [integration ownership and reuse](integration-manager.md).
