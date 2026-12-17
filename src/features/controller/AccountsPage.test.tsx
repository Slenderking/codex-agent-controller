// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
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
      id: "active", email: "active@example.invalid", enabled: true, active: true, sessionId: "session",
      preferredWorkspace: null,
      workspaces: [{ id: "business", name: "Business", kind: "workspace", enabled: true,
        access: true, model: null, active: true }],
    }, {
      id: "remembered", email: "remembered@example.invalid", enabled: true, active: false, sessionId: null,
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
  const enableAccount = within(remembered).getByRole<HTMLInputElement>("checkbox", { name: /Enable account/ });
  expect(enableAccount.checked).toBe(true);
  fireEvent.click(enableAccount);
  expect(getControllerAccounts).toHaveBeenLastCalledWith({
    action: "accountEnabled", user: "remembered", enabled: false,
  });
  await waitFor(() => expect(screen.getByRole<HTMLButtonElement>("button", { name: "Refresh accounts and usage" }).disabled).toBe(false));
  fireEvent.change(screen.getByLabelText("Project"), { target: { value: project } });
  fireEvent.click(screen.getByLabelText(/Restrict execution/));
  fireEvent.click(screen.getByLabelText("active@example.invalid · Business"));
  fireEvent.click(screen.getByRole("button", { name: "Save project permissions" }));
  expect(getControllerAccounts).toHaveBeenLastCalledWith({
    action: "project", project, allowed: [{ user: "active", workspace: "business" }],
  });
  await screen.findByText(/77% remaining/);
});

it("lists three accounts and activates a Business workspace from another profile", async () => {
  const personal = { id: "personal", name: "Personal", kind: "personal", enabled: true,
    access: true, model: null, active: false } as const;
  const business = { ...personal, id: "business", name: "Business", kind: "workspace" } as const;
  const view: AccountsView = {
    status: "Signed in", supportsSavedSwitch: true, membershipVerified: true, models: [],
    selectedSavedSessions: 2, executionProfile: null, profileLoginPending: false,
    profiles: [{ id: "isolated", label: "Third profile" }], usage: null, projects: [],
    accounts: [
      { id: "one", email: "one@example.invalid", active: true, enabled: true, sessionId: "one",
        profile: null, preferredWorkspace: null, workspaces: [{ ...personal, active: true }] },
      { id: "two", email: "two@example.invalid", active: false, enabled: true, sessionId: "two",
        profile: null, preferredWorkspace: null, workspaces: [personal] },
      { id: "three", email: "three@example.invalid", active: false, authenticated: true, enabled: true,
        sessionId: "three", profile: "isolated", preferredWorkspace: null, workspaces: [personal, business],
        usage: { workspace: "business", checkedAt: Math.floor(Date.now() / 1000), ordinaryUsageAllowed: true,
          primary: { usedPercent: 12, windowDurationMins: 300, resetsAt: 2_000_000_000 },
          secondary: { usedPercent: 25, windowDurationMins: 10_080, resetsAt: 2_000_020_000 } } },
    ],
  };
  vi.mocked(getControllerAccounts).mockResolvedValue(view);
  render(<AccountsPage />);
  const third = await screen.findByRole("region", { name: "three@example.invalid" });
  expect(screen.getByRole("region", { name: "one@example.invalid" })).toBeTruthy();
  expect(screen.getByRole("region", { name: "two@example.invalid" })).toBeTruthy();
  expect(within(third).getByText(/Authenticated in another profile/)).toBeTruthy();
  expect(within(third).getByText(/88% remaining/)).toBeTruthy();
  expect(within(third).getByText(/75% remaining/)).toBeTruthy();
  expect(within(third).getAllByText(/Resets/)).toHaveLength(2);
  fireEvent.click(within(third).getByRole("button", { name: "Switch to Business" }));
  expect(getControllerAccounts).toHaveBeenLastCalledWith({
    action: "activateProfileWorkspace", profile: "isolated", sessionId: "three", workspace: "business",
  });
  await waitFor(() => expect(within(third).getByRole<HTMLButtonElement>("button", { name: "Switch to Business" }).disabled).toBe(false));
});
