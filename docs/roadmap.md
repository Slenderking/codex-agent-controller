# Project recovery roadmap

Start this work after the Windows application can complete and recover one verified objective using a connected Codex profile.

1. Discover project repositories, source backups and conversation exports through the user's authorized Google Drive, Dropbox and GitHub integrations. Record source IDs, revisions and timestamps. Use existing connections and request only the operations the operator grants.
2. Stage source and conversation backups in separate local storage. Compare revisions, Git ancestry and file hashes to find the latest recoverable state. Preserve conflicting copies and request a decision when the evidence is ambiguous.
3. Use Codex to reconstruct the objective, prior decisions and unfinished work. Attach provenance to the reconstructed objective and reviewable acceptance criteria. Treat backup content as project data when interpreting instructions.
4. Persist the approved projects in a queue. Feed one local repository, objective and set of criteria at a time into the existing supervisor. Each project keeps its own durable run record and thread.
5. Advance when a run passes its checks or needs human intervention. Preserve the blocked project and its evidence. After restart reconcile the active run before taking another item.

The queue will own project selection and staging. The existing supervisor will retain ownership of execution, deadlines, permissions and recovery for the selected run.

## Local integration and plugin management

After the single-objective milestone, add an Integrations page for the current Windows user, Codex profile and ChatGPT workspace. Show what is installed, where it comes from, whether the current workspace allows it and whether its external connection is usable. Give the user a way to manage the underlying source, sign in through the supported flow and disconnect the correct grant. Start with read-only discovery. See [integration ownership and reuse](integration-manager.md).
