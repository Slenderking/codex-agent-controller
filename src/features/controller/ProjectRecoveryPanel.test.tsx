// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { approveProjectQueue, getProjectQueue, getProjectQueueScope } from "@services/tauri";
import type { WorkspaceInfo } from "@/types";
import { ProjectRecoveryPanel } from "./ProjectRecoveryPanel";

vi.mock("@services/tauri", () => ({
  approveProjectQueue: vi.fn(),
  connectWorkspace: vi.fn().mockResolvedValue(undefined),
  getProjectQueue: vi.fn(),
  getProjectQueueScope: vi.fn(),
  getProjectSources: vi.fn().mockResolvedValue([]),
}));
vi.mock("@services/events", () => ({
  subscribeProjectQueue: vi.fn(() => () => {}),
  subscribeAppServerEvents: vi.fn(() => () => {}),
}));
afterEach(cleanup);

it("approves selected saved projects in one request for the displayed workspace", async () => {
  vi.mocked(getProjectQueue).mockResolvedValue({
    enabled: false,
    items: ["one", "two", "needs-review"].map((id) => ({
      id,
      repo: `C:\\Projects\\${id}`,
      spec: { objective: id, criteria: "Tests pass", verificationCommand: ["test"], tokenBudget: 5000 },
      detail: "Paused",
      state: "needsAttention",
      recoveryReviewRequired: id === "needs-review",
    })),
  });
  vi.mocked(getProjectQueueScope).mockResolvedValue({ authorization: "scope", label: "Business" });
  render(<ProjectRecoveryPanel workspace={{ id: "local-project" } as WorkspaceInfo} />);

  fireEvent.click(screen.getByText("Project recovery and queue"));
  const approval = await screen.findByText("Approve projects for the current ChatGPT workspace");
  fireEvent.click(approval);
  expect(await screen.findByText("Signed in to Business")).toBeTruthy();
  const projects = screen.getAllByRole("checkbox", { name: "Include in queue approval" });
  expect(projects).toHaveLength(2);
  projects.forEach((project) => fireEvent.click(project));
  fireEvent.click(screen.getByRole("button", { name: "Approve selected and run" }));

  await waitFor(() => expect(approveProjectQueue).toHaveBeenCalledWith("local-project", ["one", "two"], "scope"));
  expect(approveProjectQueue).toHaveBeenCalledTimes(1);
});
