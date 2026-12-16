// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { getControllerAccounts, listWorkspaces } from "@services/tauri";
import { AccountsPage } from "./AccountsPage";
import type { AccountsView } from "./types";

vi.mock("@services/tauri", () => ({
  getControllerAccounts: vi.fn(),
  listWorkspaces: vi.fn().mockResolvedValue([]),
}));
vi.mock("@services/events", () => ({
  subscribeAppServerEvents: vi.fn(() => () => {}),
  subscribeControllerProfileLogin: vi.fn(() => () => {}),
}));
afterEach(cleanup);

it("keeps a remembered profile distinct from the active session and saves exact project scopes", async () => {
  const project = "C:\\Projects\\fixture";
  const view: AccountsView = {
    status: "Signed in", supportsSavedSwitch: false, membershipVerified: true, models: ["eligible-model"],
    executionProfile: null, profiles: [], profileLoginPending: false,
    usage: { workspace: "business", checkedAt: Math.floor(Date.now() / 1000),
      ordinaryUsageAllowed: true, primary: { usedPercent: 23, windowDurationMins: 300 }, secondary: null },
    projects: [{ path: project, name: "Fixture", allowed: null }],
    accounts: [{
      id: "active", email: "active@example.invalid", active: true, sessionId: "session",
      preferredWorkspace: null,
      workspaces: [{ id: "business", name: "Business", kind: "workspace", enabled: true,
        access: true, model: null, active: true }],
    }, {
      id: "remembered", email: "remembered@example.invalid", active: false, sessionId: null,
      preferredWorkspace: "personal",
      workspaces: [{ id: "personal", name: null, kind: "personal", enabled: true,
        access: null, model: "saved-model", active: false }],
    }],
  };
  vi.mocked(getControllerAccounts).mockResolvedValue(view);
  vi.mocked(listWorkspaces).mockResolvedValue([]);
  render(<AccountsPage />);

  expect(await screen.findByText(/77% remaining/)).toBeTruthy();
  const remembered = screen.getByRole("region", { name: "remembered@example.invalid" });
  expect(within(remembered).getByText(/authentication unverified here/)).toBeTruthy();
  expect(within(remembered).queryByRole("button", { name: /Switch/ })).toBeNull();
  fireEvent.change(screen.getByLabelText("Project"), { target: { value: project } });
  fireEvent.click(screen.getByLabelText(/Restrict execution/));
  fireEvent.click(screen.getByLabelText("active@example.invalid · Business"));
  fireEvent.click(screen.getByRole("button", { name: "Save project permissions" }));
  expect(getControllerAccounts).toHaveBeenLastCalledWith({
    action: "project", project, allowed: [{ user: "active", workspace: "business" }],
  });
  await screen.findByText(/77% remaining/);
});
