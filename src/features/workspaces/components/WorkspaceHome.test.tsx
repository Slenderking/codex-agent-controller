// @vitest-environment jsdom
import { cleanup, render, screen } from "@testing-library/react";
import type { ComponentProps } from "react";
import { afterEach, expect, it, vi } from "vitest";
import type { WorkspaceInfo } from "@/types";
import { WorkspaceHome } from "./WorkspaceHome";

vi.mock("@tauri-apps/api/core", () => ({ convertFileSrc: (path: string) => path }));
vi.mock("@services/dragDrop", () => ({ subscribeWindowDragDrop: () => noop }));
vi.mock("@/features/controller/ControllerPanel", () => ({
  ControllerPanel: ({ workspace }: { workspace: WorkspaceInfo }) => <p>Objective for {workspace.name}</p>,
}));
vi.mock("@/features/controller/ProjectRecoveryPanel", () => ({
  ProjectRecoveryPanel: ({ workspace }: { workspace: WorkspaceInfo }) => <p>Recovery for {workspace.name}</p>,
}));

afterEach(cleanup);

const noop = () => {};
const props: Omit<ComponentProps<typeof WorkspaceHome>, "workspace"> = {
  showGitInitBanner: false,
  initGitRepoLoading: false,
  onInitGitRepo: noop,
  runs: [],
  recentThreadInstances: [],
  recentThreadsUpdatedAt: null,
  prompt: "",
  onPromptChange: noop,
  onStartRun: async () => true,
  runMode: "local",
  onRunModeChange: noop,
  models: [],
  selectedModelId: null,
  onSelectModel: noop,
  modelSelections: {},
  onToggleModel: noop,
  onModelCountChange: noop,
  collaborationModes: [],
  selectedCollaborationModeId: null,
  onSelectCollaborationMode: noop,
  reasoningOptions: [],
  selectedEffort: null,
  onSelectEffort: noop,
  reasoningSupported: false,
  error: null,
  isSubmitting: false,
  activeWorkspaceId: null,
  activeThreadId: null,
  threadStatusById: {},
  onSelectInstance: noop,
  skills: [],
  appsEnabled: false,
  apps: [],
  prompts: [],
  files: [],
  dictationEnabled: false,
  dictationState: "idle",
  dictationLevel: 0,
  onToggleDictation: noop,
  onOpenDictationSettings: noop,
  dictationError: null,
  onDismissDictationError: noop,
  dictationHint: null,
  onDismissDictationHint: noop,
  dictationTranscript: null,
  onDictationTranscriptHandled: noop,
  agentMdContent: "",
  agentMdExists: false,
  agentMdTruncated: false,
  agentMdLoading: false,
  agentMdSaving: false,
  agentMdError: null,
  agentMdDirty: false,
  onAgentMdChange: noop,
  onAgentMdRefresh: noop,
  onAgentMdSave: noop,
};

function project(name: string): WorkspaceInfo {
  return { id: name, name, path: `C:/Projects/${name}`, connected: true, settings: { sidebarCollapsed: false } };
}

it("replaces both project panels when switching workspaces", () => {
  const first = project("First");
  const second = project("Second");
  const { rerender } = render(<WorkspaceHome {...props} workspace={first} />);

  rerender(<WorkspaceHome {...props} workspace={second} />);

  expect(screen.getAllByText(/^Objective for /)).toHaveLength(1);
  expect(screen.getAllByText(/^Recovery for /)).toHaveLength(1);
  expect(screen.getByText("Objective for Second")).toBeTruthy();
  expect(screen.getByText("Recovery for Second")).toBeTruthy();
});
