// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { controlObjective, getControllerRun, startObjective } from "@services/tauri";
import type { WorkspaceInfo } from "@/types";
import type { ControllerRun } from "./types";
import { ControllerPanel } from "./ControllerPanel";

vi.mock("@services/tauri", () => ({
  controlObjective: vi.fn(),
  getControllerEnvironment: vi.fn(),
  getControllerRun: vi.fn(),
  startObjective: vi.fn(),
  switchControllerWorkspace: vi.fn(),
}));
vi.mock("@services/events", () => ({ subscribeControllerRun: () => () => {} }));

const workspace = { id: "fixture", connected: true } as WorkspaceInfo;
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
    });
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
});
