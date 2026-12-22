// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { controlObjective, getControllerEnvironment, getControllerRun, getSavedObjectives, pickChatFiles, resumeSavedObjective, startObjective } from "@services/tauri";
import type { WorkspaceInfo } from "@/types";
import type { ControllerRun } from "./types";
import { ControllerPanel } from "./ControllerPanel";

vi.mock("@services/tauri", () => ({
  controlObjective: vi.fn(),
  getControllerEnvironment: vi.fn(),
  getControllerRun: vi.fn(),
  getSavedObjectives: vi.fn(),
  resumeSavedObjective: vi.fn(),
  pickChatFiles: vi.fn(),
  startObjective: vi.fn(),
  switchControllerWorkspace: vi.fn(),
}));
const events = vi.hoisted(() => ({ changed: () => {} }));
vi.mock("@services/events", () => ({
  subscribeControllerRun: () => () => {},
  subscribeControllerProfileLogin: () => () => {},
  subscribeAppServerEvents: () => () => {},
  subscribeControllerContext: (callback: () => void) => {
    events.changed = callback;
    return () => {};
  },
}));

const workspace = { id: "fixture", connected: true } as WorkspaceInfo;
const otherWorkspace = { ...workspace, id: "other-project" };
const run: ControllerRun = {
  id: "run", workspaceId: workspace.id, threadId: "thread", worktree: "C:/isolated/checkout",
  spec: { objective: "Fix the check", criteria: "The test passes", verificationCommand: ["node", "check.cjs"], tokenBudget: 50000 },
  intent: "running", phase: "running", detail: "Codex is editing the worktree.",
  nextRetryAt: null, tokensUsed: 130, evidence: null,
};

describe("ControllerPanel", () => {
  afterEach(cleanup);
  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
    vi.mocked(getSavedObjectives).mockResolvedValue([]);
    vi.mocked(getControllerEnvironment).mockResolvedValue({
      accounts: null, usage: null, installedPlugins: null, models: [],
    });
  });

  it("submits the selected repository and executable argument array", async () => {
    vi.mocked(getControllerRun).mockResolvedValue(null);
    render(<ControllerPanel workspace={workspace} />);
    fireEvent.click(screen.getByText("Autonomous objective"));
    fireEvent.change(screen.getByLabelText("Objective"), { target: { value: "Fix the check" } });
    fireEvent.change(screen.getByLabelText("Acceptance criteria"), { target: { value: "The test passes" } });
    fireEvent.change(screen.getByLabelText("Verification command"), { target: { value: "node\ncheck file.cjs\n" } });
    const start = screen.getByRole("button", { name: "Start objective" }) as HTMLButtonElement;
    await waitFor(() => expect(start.disabled).toBe(false));
    fireEvent.click(start);
    expect(startObjective).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("checkbox"));
    fireEvent.click(start);
    expect(startObjective).toHaveBeenCalledWith(workspace.id, {
      objective: "Fix the check",
      criteria: "The test passes",
      verificationCommand: ["node", "check file.cjs"],
      tokenBudget: 50000,
    }, undefined, undefined, true);
  });

  it("submits a trillion-token objective budget as an exact number", async () => {
    vi.mocked(getControllerRun).mockResolvedValue(null);
    vi.mocked(startObjective).mockResolvedValue(undefined);
    render(<ControllerPanel workspace={workspace} />);
    fireEvent.click(screen.getByText("Autonomous objective"));
    fireEvent.change(screen.getByLabelText("Objective"), { target: { value: "Finish the goal" } });
    fireEvent.change(screen.getByLabelText("Acceptance criteria"), { target: { value: "Tests pass" } });
    fireEvent.change(screen.getByLabelText("Verification command"), { target: { value: "node\ncheck.cjs" } });
    const budget = screen.getByLabelText("Token budget") as HTMLInputElement;
    expect(budget.max).toBe("1000000000000");
    fireEvent.change(budget, { target: { value: "1000000000000" } });
    expect(budget.validity.valid).toBe(true);
    fireEvent.click(screen.getByRole("checkbox"));
    const start = screen.getByRole("button", { name: "Start objective" }) as HTMLButtonElement;
    await waitFor(() => expect(start.disabled).toBe(false));
    fireEvent.click(start);
    await waitFor(() => expect(startObjective).toHaveBeenCalledWith(workspace.id, {
      objective: "Finish the goal",
      criteria: "Tests pass",
      verificationCommand: ["node", "check.cjs"],
      tokenBudget: 1_000_000_000_000,
    }, undefined, undefined, true));
  });

  it("submits selected files with the objective and omits removed files", async () => {
    vi.mocked(getControllerRun).mockResolvedValue(null);
    vi.mocked(pickChatFiles).mockResolvedValue(["C:/attachments/roadmap.md", "C:/attachments/optional.pdf"]);
    vi.mocked(startObjective).mockResolvedValue(undefined);
    render(<ControllerPanel workspace={workspace} />);
    fireEvent.click(screen.getByText("Autonomous objective"));
    fireEvent.click(screen.getByRole("button", { name: "Attach files" }));
    fireEvent.click(await screen.findByRole("button", { name: "Remove optional.pdf" }));
    fireEvent.change(screen.getByLabelText("Objective"), { target: { value: "Review the roadmap" } });
    fireEvent.change(screen.getByLabelText("Acceptance criteria"), { target: { value: "Record the review" } });
    fireEvent.change(screen.getByLabelText("Verification command"), { target: { value: "node\ncheck.cjs" } });
    fireEvent.click(screen.getByRole("checkbox"));
    const start = screen.getByRole("button", { name: "Start objective" }) as HTMLButtonElement;
    await waitFor(() => expect(start.disabled).toBe(false));
    fireEvent.click(start);
    await waitFor(() => expect(startObjective).toHaveBeenCalledWith(
      workspace.id, expect.objectContaining({ objective: "Review the roadmap" }), undefined, ["C:/attachments/roadmap.md"], true,
    ));
  });

  it("selects explicit model and supported reasoning effort for this objective", async () => {
    vi.mocked(getControllerRun).mockResolvedValue(null);
    vi.mocked(startObjective).mockResolvedValue(undefined);
    vi.mocked(getControllerEnvironment).mockResolvedValue({
      accounts: null, usage: null, installedPlugins: null,
      models: [
        { model: "fixture-model", displayName: "fixture-model", reasoningEfforts: ["medium", "high", "xhigh"], defaultReasoningEffort: "medium" },
        { model: "other-model", displayName: "other-model", reasoningEfforts: ["low"], defaultReasoningEffort: "low" },
      ],
    });
    render(<ControllerPanel workspace={workspace} />);
    fireEvent.click(screen.getByText("Autonomous objective"));
    await screen.findByRole("option", { name: "fixture-model" });
    fireEvent.change(screen.getByLabelText("Preferred model"), { target: { value: "fixture-model" } });
    expect(screen.queryByRole("option", { name: "Low" })).toBeNull();
    fireEvent.change(screen.getByLabelText("Reasoning effort"), { target: { value: "xhigh" } });
    fireEvent.change(screen.getByLabelText("Model fallback"), { target: { value: "requireSelection" } });
    fireEvent.change(screen.getByLabelText("Objective"), { target: { value: "Finish the goal" } });
    fireEvent.change(screen.getByLabelText("Acceptance criteria"), { target: { value: "Tests pass" } });
    fireEvent.change(screen.getByLabelText("Verification command"), { target: { value: "node\ncheck.cjs" } });
    fireEvent.click(screen.getByRole("checkbox"));
    const start = screen.getByRole("button", { name: "Start objective" }) as HTMLButtonElement;
    await waitFor(() => expect(start.disabled).toBe(false));
    fireEvent.click(start);
    await waitFor(() => expect(startObjective).toHaveBeenCalledWith(workspace.id, {
      objective: "Finish the goal", criteria: "Tests pass", verificationCommand: ["node", "check.cjs"],
      tokenBudget: 50000, modelSettings: { model: "fixture-model", reasoningEffort: "xhigh", fallback: "requireSelection" },
    }, undefined, undefined, true));
  });

  it("reloads the execution catalog on account changes and uses the project session for adoption", async () => {
    vi.mocked(getControllerRun).mockResolvedValue(null);
    const catalog = (model: string) => ({
      accounts: null, usage: null, installedPlugins: null,
      models: [{ model, displayName: model, reasoningEfforts: ["low"], defaultReasoningEffort: "low" }],
    });
    vi.mocked(getControllerEnvironment).mockResolvedValueOnce(catalog("direct")).mockResolvedValueOnce(catalog("private"))
      .mockResolvedValueOnce(catalog("changed")).mockResolvedValue(catalog("original"));
    render(<ControllerPanel workspace={workspace} />);
    fireEvent.click(screen.getByText("Autonomous objective"));
    await screen.findByRole("option", { name: "direct" });
    expect(getControllerEnvironment).toHaveBeenLastCalledWith(workspace.id, false);
    fireEvent.change(screen.getByLabelText("Working folder"), { target: { value: "isolated" } });
    await screen.findByRole("option", { name: "private" });
    expect(getControllerEnvironment).toHaveBeenLastCalledWith(workspace.id, true);
    act(() => events.changed());
    await screen.findByRole("option", { name: "changed" });
    expect(screen.queryByRole("option", { name: "private" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Adopt existing conversation" }));
    await screen.findByRole("option", { name: "original" });
    expect(getControllerEnvironment).toHaveBeenLastCalledWith(workspace.id, false);
    fireEvent.change(screen.getByLabelText("Preferred model"), { target: { value: "original" } });
    fireEvent.change(screen.getByLabelText("Reasoning effort"), { target: { value: "low" } });
    fireEvent.change(screen.getByLabelText("Token budget (optional)"), { target: { value: "1000000000000" } });
    fireEvent.change(screen.getByLabelText("Native conversation ID"), { target: { value: "5cf834db-d7fa-4976-aea5-563bc85fdcec" } });
    fireEvent.change(screen.getByLabelText("Objective"), { target: { value: "Finish" } });
    fireEvent.change(screen.getByLabelText("Acceptance criteria"), { target: { value: "Verify" } });
    fireEvent.change(screen.getByLabelText("Verification command"), { target: { value: "node" } });
    fireEvent.click(screen.getByRole("checkbox"));
    fireEvent.click(screen.getByRole("button", { name: "Queue and resume conversation" }));
    expect(startObjective).toHaveBeenCalledWith(workspace.id, expect.objectContaining({
      tokenBudget: 1_000_000_000_000, existingThreadId: "5cf834db-d7fa-4976-aea5-563bc85fdcec",
      modelSettings: { model: "original", reasoningEffort: "low", fallback: "eligibleAlternative" },
    }));
  });

  it("adopts the explicit original thread using an unlimited goal when budget is blank", async () => {
    vi.mocked(getControllerRun).mockResolvedValue(null);
    vi.mocked(startObjective).mockResolvedValue(undefined);
    render(<ControllerPanel workspace={workspace} />);
    fireEvent.click(screen.getByText("Autonomous objective"));
    const adopt = screen.getByRole("button", { name: "Adopt existing conversation" });
    await waitFor(() => expect((adopt as HTMLButtonElement).disabled).toBe(false));
    fireEvent.click(adopt);
    const id = "5cf834db-d7fa-4976-aea5-563bc85fdcec";
    fireEvent.change(screen.getByLabelText("Native conversation ID"), { target: { value: id } });
    fireEvent.change(screen.getByLabelText("Objective"), { target: { value: "Finish the roadmap" } });
    fireEvent.change(screen.getByLabelText("Acceptance criteria"), { target: { value: "Verify all checkpoints" } });
    fireEvent.change(screen.getByLabelText("Verification command"), { target: { value: "node\ncheck.cjs" } });
    fireEvent.click(screen.getByRole("checkbox"));
    fireEvent.click(screen.getByRole("button", { name: "Queue and resume conversation" }));
    await waitFor(() => expect(startObjective).toHaveBeenCalledWith(workspace.id, {
      objective: "Finish the roadmap", criteria: "Verify all checkpoints", verificationCommand: ["node", "check.cjs"], tokenBudget: 0, existingThreadId: id,
    }));
  });

  it("offers pause and stop for a recovered running objective", async () => {
    vi.mocked(getControllerRun).mockResolvedValue(run);
    render(<ControllerPanel workspace={workspace} />);
    expect(await screen.findByText(run.detail)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Pause" }));
    expect(controlObjective).toHaveBeenCalledWith("pause");
    const stop = screen.getByRole("button", { name: "Stop" }) as HTMLButtonElement;
    await waitFor(() => expect(stop.disabled).toBe(false));
    fireEvent.click(stop);
    expect(controlObjective).toHaveBeenCalledWith("stop");
  });

  it("opens the objective's existing thread in the normal project conversation", async () => {
    vi.mocked(getControllerRun).mockResolvedValue(run);
    const open = vi.fn();
    render(<ControllerPanel workspace={workspace} onOpenConversation={open} />);
    fireEvent.click(await screen.findByRole("button", { name: "Open conversation" }));
    expect(open).toHaveBeenCalledWith(workspace.id, run.threadId);
  });

  it("shows a blank form in another project after the previous objective stops", async () => {
    vi.mocked(getControllerRun).mockResolvedValue({ ...run, intent: "stopped", phase: "stopped" });
    render(<ControllerPanel workspace={otherWorkspace} />);
    fireEvent.click(screen.getByText("Autonomous objective"));
    const start = screen.getByRole("button", { name: "Start objective" }) as HTMLButtonElement;
    await waitFor(() => expect(start.disabled).toBe(false));
    expect(screen.queryByText(run.spec.objective)).toBeNull();
    expect(screen.queryByText(run.worktree)).toBeNull();
    expect((screen.getByLabelText("Objective") as HTMLTextAreaElement).value).toBe("");
    fireEvent.change(screen.getByLabelText("Objective"), { target: { value: "Fix the programmer" } });
    fireEvent.change(screen.getByLabelText("Acceptance criteria"), { target: { value: "The new check passes" } });
    fireEvent.change(screen.getByLabelText("Verification command"), { target: { value: "node\nverify.cjs" } });
    fireEvent.click(screen.getByRole("checkbox"));
    fireEvent.click(start);
    expect(startObjective).toHaveBeenCalledWith(otherWorkspace.id, {
      objective: "Fix the programmer", criteria: "The new check passes",
      verificationCommand: ["node", "verify.cjs"], tokenBudget: 50000,
    }, undefined, undefined, true);
  });

  it("lets a different project draft a goal without controlling the active objective", async () => {
    vi.mocked(getControllerRun).mockResolvedValue(run);
    render(<ControllerPanel workspace={otherWorkspace} />);
    fireEvent.click(screen.getByText("Autonomous objective"));
    expect(await screen.findByText(/Another project has an unfinished objective/)).toBeTruthy();
    expect(screen.queryByText(run.spec.objective)).toBeNull();
    expect(screen.queryByRole("button", { name: "Pause" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Stop" })).toBeNull();
    expect(screen.getByLabelText("Objective")).toBeTruthy();
    expect((screen.getByRole("button", { name: "Start objective" }) as HTMLButtonElement).disabled).toBe(true);
  });

  it("restores a project draft after remount without carrying over approval or leaking it to another project", async () => {
    vi.mocked(getControllerRun).mockResolvedValue(null);
    vi.mocked(pickChatFiles).mockResolvedValue(["C:/attachments/roadmap.md"]);
    const first = render(<ControllerPanel workspace={workspace} />);
    fireEvent.click(screen.getByText("Autonomous objective"));
    fireEvent.click(screen.getByRole("button", { name: "Attach files" }));
    await screen.findByRole("button", { name: "Remove roadmap.md" });
    fireEvent.change(screen.getByLabelText("Objective"), { target: { value: "Keep the original draft" } });
    fireEvent.change(screen.getByLabelText("Acceptance criteria"), { target: { value: "Saved criteria" } });
    fireEvent.change(screen.getByLabelText("Verification command"), { target: { value: "node\ncheck.cjs" } });
    fireEvent.change(screen.getByLabelText("Token budget"), { target: { value: "9000" } });
    fireEvent.change(screen.getByLabelText("Working folder"), { target: { value: "isolated" } });
    fireEvent.click(screen.getByRole("checkbox"));
    first.unmount();

    const unrelated = render(<ControllerPanel workspace={otherWorkspace} />);
    expect((screen.getByLabelText("Objective") as HTMLTextAreaElement).value).toBe("");
    unrelated.unmount();
    render(<ControllerPanel workspace={workspace} />);
    fireEvent.click(screen.getByText("Autonomous objective"));
    expect((screen.getByLabelText("Objective") as HTMLTextAreaElement).value).toBe("Keep the original draft");
    expect((screen.getByLabelText("Acceptance criteria") as HTMLTextAreaElement).value).toBe("Saved criteria");
    expect((screen.getByLabelText("Verification command") as HTMLTextAreaElement).value).toBe("node\ncheck.cjs");
    expect((screen.getByLabelText("Token budget") as HTMLInputElement).value).toBe("9000");
    expect((screen.getByLabelText("Working folder") as HTMLSelectElement).value).toBe("isolated");
    expect((screen.getByRole("checkbox") as HTMLInputElement).checked).toBe(false);
    expect(screen.getByRole("button", { name: "Remove roadmap.md" })).toBeTruthy();
  });

  it("uses the isolated start path only when the user chooses a separate worktree", async () => {
    vi.mocked(getControllerRun).mockResolvedValue(null);
    render(<ControllerPanel workspace={workspace} />);
    fireEvent.click(screen.getByText("Autonomous objective"));
    fireEvent.change(screen.getByLabelText("Working folder"), { target: { value: "isolated" } });
    fireEvent.change(screen.getByLabelText("Objective"), { target: { value: "Use a separate checkout" } });
    fireEvent.change(screen.getByLabelText("Acceptance criteria"), { target: { value: "Verify the worktree" } });
    fireEvent.change(screen.getByLabelText("Verification command"), { target: { value: "node\ncheck.cjs" } });
    const start = screen.getByRole("button", { name: "Start objective" }) as HTMLButtonElement;
    await waitFor(() => expect(start.disabled).toBe(false));
    fireEvent.click(screen.getByRole("checkbox"));
    fireEvent.click(start);
    expect(startObjective).toHaveBeenCalledWith(workspace.id, expect.objectContaining({ objective: "Use a separate checkout" }));
  });

  it("reopens and resumes the original saved checkpoint when a different project occupies the active slot", async () => {
    vi.mocked(getControllerRun).mockResolvedValue({ ...run, intent: "paused", phase: "blocked" });
    const savedRun = { ...run, id: "saved", workspaceId: otherWorkspace.id, threadId: "original",
      intent: "paused", phase: "blocked", spec: { ...run.spec, objective: "Restore the renderer" } } as const;
    vi.mocked(getSavedObjectives).mockResolvedValue([savedRun]);
    const open = vi.fn();
    render(<ControllerPanel workspace={otherWorkspace} onOpenConversation={open} />);
    expect(await screen.findByText("Restore the renderer")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Open conversation" }));
    expect(open).toHaveBeenCalledWith(otherWorkspace.id, "original");
    const resume = screen.getByRole("button", { name: "Resume saved objective" }) as HTMLButtonElement;
    await waitFor(() => expect(resume.disabled).toBe(false));
    fireEvent.click(resume);
    expect(resumeSavedObjective).toHaveBeenCalledWith(otherWorkspace.id, "saved");
    expect(startObjective).not.toHaveBeenCalled();
  });
});
