# Upstream attribution

Codex Agent Controller extends CodexMonitor by Thomas Ricouard and its contributors. The repository retains its upstream commits, original MIT license, and source notices. The imported parent is `dd61b9abd37de5ded86e82b9fe8a83fd49d46fa5`. [Upstream source and history](https://github.com/Dimillian/CodexMonitor/tree/dd61b9abd37de5ded86e82b9fe8a83fd49d46fa5) · [MIT license](../LICENSE)

The controller uses the official Codex app-server installed by the user. Codex and Symphony are OpenAI projects licensed under Apache-2.0. Symphony informed the controller's scheduling and recovery design. [Codex notices](https://github.com/openai/codex/blob/50c90d2e9294930c2a5ee77eb106498f1e2a096e/NOTICE) · [Symphony notices](https://github.com/openai/symphony/blob/be10a1b79df723d6d7612b5651c8522704dafb2e/NOTICE)

Windows packaging, local desktop defaults, project identity and app-server compatibility are maintained here. Review upstream merges by commit on a branch and rerun Windows and protocol validation before adopting them.

Project recovery uses the MIT-licensed `zip` library for ZIP reads and bundles its license alongside the application. The optional GitHub CLI and rclone executables remain user-installed provider tools. [ZIP license](zip-license.txt) · [GitHub CLI v2.107.0 license](https://github.com/cli/cli/blob/402901daf95f1035868ff9b3ca73ed4e5a9c9e5c/LICENSE) · [rclone v1.76.1 license](https://github.com/rclone/rclone/blob/3f37f040b8c8eb13ec633489cf3a44ab60dca308/COPYING)
