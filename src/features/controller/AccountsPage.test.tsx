// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { getControllerAccounts, getSavedControllerAccounts, listWorkspaces, manageControllerProfileLogin, reconnectControllerAccount } from "@services/tauri";
import { AccountsPage } from "./AccountsPage";
import type { AccountsView } from "./types";

vi.mock("@services/tauri", () => ({
  getControllerAccounts: vi.fn(),
  getSavedControllerAccounts: vi.fn().mockResolvedValue(null),
  listWorkspaces: vi.fn().mockResolvedValue([]),
  manageControllerProfileLogin: vi.fn().mockResolvedValue(undefined),
  reconnectControllerAccount: vi.fn().mockResolvedValue(undefined),
}));
vi.mock("@services/events", () => ({
  subscribeAppServerEvents: vi.fn(() => () => {}),
  subscribeControllerProfileLogin: vi.fn(() => () => {}),
}));
afterEach(cleanup);

it("shows saved profiles while the live usage check is pending", async () => {
  const saved: AccountsView = {
    status: "Checking Codex sign-in…", supportsSavedSwitch: null, membershipVerified: false,
    executionProfile: "local", profiles: [{ id: "local", label: "Saved profile" }],
    profileLoginPending: false, accounts: [], usage: null, projects: [], models: [],
  };
  vi.mocked(getSavedControllerAccounts).mockResolvedValueOnce(saved);
  vi.mocked(getControllerAccounts).mockImplementationOnce(() => new Promise(() => {}));
  render(<AccountsPage />);
  expect(await screen.findByRole("option", { name: "Saved profile" })).toBeTruthy();
  expect(screen.queryByText(/% remaining/)).toBeNull();
});

it("reports the selected profile while other profile probes are still pending", async () => {
  const saved: AccountsView = {
    status: "Checking Codex sign-in…", supportsSavedSwitch: null, membershipVerified: false,
    executionProfile: null, profiles: [{ id: "local", label: "Saved profile" }],
    profileLoginPending: false, accounts: [], usage: null, projects: [], models: [],
  };
  vi.mocked(getSavedControllerAccounts).mockResolvedValueOnce(saved);
  vi.mocked(getControllerAccounts).mockClear().mockImplementation((change, selectedOnly) => {
    if (change) return Promise.resolve(null);
    if (selectedOnly) return Promise.resolve({
      ...saved, executionProfile: "local", status: "Signed out",
    });
    return new Promise(() => {});
  });
  render(<AccountsPage />);

  const selector = await screen.findByRole<HTMLSelectElement>("combobox", { name: /Codex profile for/ });
  await within(selector).findByRole("option", { name: "Saved profile" });
  await waitFor(() => expect(getControllerAccounts).toHaveBeenCalledWith(undefined));
  fireEvent.change(selector, { target: { value: "local" } });

  expect(await screen.findByText("Signed out")).toBeTruthy();
  expect(selector.value).toBe("local");
  expect(getControllerAccounts).toHaveBeenCalledWith(undefined, true);
});

it("reconnects a specific remembered identity and asks before forgetting its entry", async () => {
  const view: AccountsView = {
    status: "Signed out", supportsSavedSwitch: false, membershipVerified: false, models: [],
    executionProfile: null, profiles: [], profileLoginPending: false, usage: null, projects: [],
    accounts: [{
      id: "remembered-user", email: "remembered@example.invalid",
      active: false, enabled: true, sessionId: null, preferredWorkspace: null, workspaces: [],
    }],
  };
  vi.mocked(getControllerAccounts).mockImplementation(async (edit) =>
    edit?.action === "forgetAccount" ? { ...view, accounts: [] } : view);
  vi.mocked(getControllerAccounts).mockClear();
  vi.mocked(reconnectControllerAccount).mockClear();
  render(<AccountsPage />);
  const account = await screen.findByRole("region", { name: "remembered@example.invalid" });

  fireEvent.click(within(account).getByRole("button", { name: "Reconnect" }));
  const reconnect = within(account).getByRole("group", { name: "Reconnect account" });
  expect(within(reconnect).getByText(/isolated Codex profile/)).toBeTruthy();
  expect(reconnectControllerAccount).not.toHaveBeenCalled();
  fireEvent.click(within(reconnect).getByRole("button", { name: "Continue to Codex sign-in" }));
  await waitFor(() => expect(reconnectControllerAccount).toHaveBeenCalledWith("remembered-user"));
  await waitFor(() => expect(within(account).getByRole<HTMLButtonElement>("button", { name: "Forget account" }).disabled).toBe(false));

  fireEvent.click(within(account).getByRole("button", { name: "Forget account" }));
  const forget = within(account).getByRole("group", { name: "Forget remembered account" });
  expect(getControllerAccounts).not.toHaveBeenCalledWith({ action: "forgetAccount", user: "remembered-user" });
  fireEvent.click(within(forget).getByRole("button", { name: "Confirm forget" }));
  await waitFor(() => expect(screen.queryByRole("region", { name: "remembered@example.invalid" })).toBeNull());
  expect(getControllerAccounts).toHaveBeenCalledWith({ action: "forgetAccount", user: "remembered-user" });
});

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
  expect(within(remembered).getByText(/authentication unverified here/i)).toBeTruthy();
  expect(within(remembered).queryByRole("button", { name: /Switch/ })).toBeNull();
  const enableAccount = within(remembered).getByRole<HTMLInputElement>("checkbox", { name: /Enable account/ });
  expect(enableAccount.checked).toBe(true);
  fireEvent.click(enableAccount);
  expect(enableAccount.checked).toBe(false);
  await waitFor(() => expect(getControllerAccounts).toHaveBeenLastCalledWith({
    action: "accountEnabled", user: "remembered", enabled: false,
  }));
  fireEvent.change(screen.getByLabelText("Project"), { target: { value: project } });
  fireEvent.click(screen.getByLabelText(/Restrict execution/));
  fireEvent.click(screen.getByLabelText("active@example.invalid · Business"));
  fireEvent.click(screen.getByRole("button", { name: "Save project permissions" }));
  await waitFor(() => expect(getControllerAccounts).toHaveBeenLastCalledWith({
    action: "project", project, allowed: [{ user: "active", workspace: "business" }],
  }));
  await screen.findByText(/77% remaining/);
});

it("lists more than five profiles and adds accounts to shared storage by default", async () => {
  const view: AccountsView = {
    status: "Signed in", supportsSavedSwitch: true, membershipVerified: true, models: [],
    executionProfile: "profile-1", profileLoginPending: false,
    profiles: Array.from({ length: 6 }, (_, index) => ({ id: `profile-${index}`, label: `Profile ${index}` })),
    accounts: [], usage: null, projects: [],
  };
  vi.mocked(getControllerAccounts).mockResolvedValue(view);
  vi.mocked(manageControllerProfileLogin).mockClear();
  render(<AccountsPage />);

  const selector = await screen.findByRole("combobox", { name: /Codex profile for/ });
  await within(selector).findByRole("option", { name: "Profile 5" });
  expect(within(selector).getAllByRole("option")).toHaveLength(7);
  fireEvent.click(screen.getByRole("button", { name: "Add account" }));
  expect(screen.getByLabelText<HTMLInputElement>(/Use separate Codex storage/).checked).toBe(false);
  fireEvent.click(screen.getByRole("button", { name: "Continue to Codex sign-in" }));
  await waitFor(() => expect(manageControllerProfileLogin).toHaveBeenLastCalledWith("add", false));
  await waitFor(() => expect(screen.getByRole<HTMLButtonElement>("button", { name: "Add account" }).disabled).toBe(false));
  fireEvent.click(screen.getByRole("button", { name: "Add account" }));
  fireEvent.click(screen.getByLabelText(/Use separate Codex storage/));
  fireEvent.click(screen.getByRole("button", { name: "Continue to Codex sign-in" }));
  await waitFor(() => expect(manageControllerProfileLogin).toHaveBeenLastCalledWith("add", true));
});

it("lists three accounts and activates a Business workspace from another profile", async () => {
  const personal = { id: "personal", name: "Personal", kind: "personal", enabled: true,
    access: true, model: null, active: false } as const;
  const business = { ...personal, id: "business", name: "Business", kind: "workspace" } as const;
  const view: AccountsView = {
    status: "Signed in", supportsSavedSwitch: true, membershipVerified: true, models: [],
    executionProfile: null, profileLoginPending: false,
    sharedSignIn: { status: "signedIn", email: "one@example.invalid" },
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
  expect(within(third).getByText("Signed in · Isolated profile")).toBeTruthy();
  expect(within(third).getByText(/88% remaining/)).toBeTruthy();
  expect(within(third).getByText(/75% remaining/)).toBeTruthy();
  expect(within(third).getAllByText(/Resets/)).toHaveLength(2);
  fireEvent.click(within(third).getByRole("button", { name: "Switch to Business" }));
  await waitFor(() => expect(getControllerAccounts).toHaveBeenLastCalledWith({
    action: "activateProfileWorkspace", profile: "isolated", sessionId: "three", workspace: "business",
  }));
  await waitFor(() => expect(within(third).getByRole<HTMLButtonElement>("button", { name: "Switch to Business" }).disabled).toBe(false));
});

it("shows the most recent Controller account use and its full per-account history", async () => {
  const view: AccountsView = {
    status: "Signed in", supportsSavedSwitch: true, membershipVerified: true, models: [],
    executionProfile: null, profileLoginPending: false, usage: null, projects: [], profiles: [],
    accounts: [{ id: "used-account", email: "used@example.invalid", active: false, enabled: true,
      sessionId: "saved-session", preferredWorkspace: null, workspaces: [{ id: "business-id",
        name: "Meme testing's Workspace", kind: "workspace", enabled: true, access: true, model: null, active: false }] }],
    executionHistory: [{ usedAt: 1_800_000_000, accountId: "used-account", email: "used@example.invalid",
      profileId: null, workspaceId: "business-id", workspaceName: "business-id", projectName: "Eggventure",
      runId: "run-1", threadId: "thread-1", model: "gpt-6.3-astra", switched: true, legacy: false }],
  };
  vi.mocked(getControllerAccounts).mockResolvedValue(view);
  render(<AccountsPage />);

  const account = await screen.findByRole("region", { name: "used@example.invalid" });
  expect(within(account).getByText(/Last used .*Eggventure · Meme testing's Workspace/)).toBeTruthy();
  const history = within(account).getByText(/Controller execution history/);
  expect(history.textContent).toContain("1");
  fireEvent.click(history);
  expect(await within(account).findByText("Eggventure")).toBeTruthy();
  expect(within(account).getByText(/Meme testing's Workspace · gpt-6.3-astra · Switched execution context/)).toBeTruthy();
});

it("names the shared home when an isolated profile is selected and counts each account once", async () => {
  const account = { id: "shared", email: "shared@example.invalid", active: true, enabled: true,
    sessionId: "session", profile: "duplicate", inSharedHome: true, inIsolatedHome: true,
    preferredWorkspace: null, workspaces: [] };
  const view: AccountsView = {
    status: "Signed in", supportsSavedSwitch: true, membershipVerified: true, models: [],
    executionProfile: "duplicate", profileLoginPending: false,
    sharedSignIn: { status: "signedIn", email: account.email },
    profiles: [
      { id: "duplicate", label: account.email, signIn: { status: "signedIn", email: account.email } },
      { id: "archived", label: "Archived profile", archived: true },
    ],
    usage: null, projects: [],
    accounts: [account, { ...account, id: "old", email: "old@example.invalid", active: false, sessionId: null }],
  };
  vi.mocked(getControllerAccounts).mockResolvedValue(view);
  render(<AccountsPage />);

  const sharedOption = await screen.findByRole("option", { name: "Shared Codex home · shared@example.invalid" });
  expect(sharedOption).toBeTruthy();
  const connected = screen.getByRole("region", { name: "Connected accounts" });
  expect(within(connected).getByRole("heading", { name: "Connected accounts 1" })).toBeTruthy();
  const sharedAccount = within(connected).getByRole("region", { name: account.email });
  expect(within(sharedAccount).getByText("Selected account · Shared Codex home and isolated profile")).toBeTruthy();
  const remembered = screen.getByRole("region", { name: "Remembered accounts" });
  expect(within(remembered).getByRole("heading", { name: "Remembered accounts 1" })).toBeTruthy();
  expect(within(remembered).getByRole("region", { name: "old@example.invalid" })).toBeTruthy();
  fireEvent.click(screen.getByText("Manage isolated profiles"));
  expect(screen.getByText("1 available in the selector · 1 archived")).toBeTruthy();
});

it("keeps controls responsive while refreshing and removes profiles from the selector", async () => {
  const view: AccountsView = {
    status: "Signed in", supportsSavedSwitch: false, membershipVerified: true, models: [],
    executionProfile: "isolated", profileLoginPending: false,
    profiles: [{ id: "isolated", label: "Isolated profile" }],
    signInBrowser: "default", signInBrowsers: ["default", "firefox"],
    accounts: [], usage: null, projects: [],
  };
  const refreshPending = new Promise<AccountsView>(() => {});
  vi.mocked(getControllerAccounts).mockResolvedValueOnce(view).mockImplementation((change) =>
    change ? Promise.resolve(null) : refreshPending);
  render(<AccountsPage />);

  const selector = await screen.findByRole<HTMLSelectElement>("combobox", { name: /Codex profile for/ });
  const browser = screen.getByRole<HTMLSelectElement>("combobox", { name: "Codex sign-in browser" });
  expect(selector.value).toBe("isolated");
  fireEvent.click(screen.getByText("Manage isolated profiles"));
  fireEvent.click(screen.getByRole("button", { name: "Archive Isolated profile" }));
  expect(selector.value).toBe("");
  expect(within(selector).queryByRole("option", { name: "Isolated profile" })).toBeNull();
  await waitFor(() => expect(getControllerAccounts).toHaveBeenCalledWith({ action: "archiveProfile", profile: "isolated", archived: true }));
  expect(browser.disabled).toBe(false);
  fireEvent.change(browser, { target: { value: "firefox" } });
  expect(browser.value).toBe("firefox");
  await waitFor(() => expect(getControllerAccounts).toHaveBeenCalledWith({ action: "signInBrowser", browser: "firefox" }));
  fireEvent.click(screen.getByRole("button", { name: "Restore Isolated profile" }));
  expect(within(selector).getByRole("option", { name: "Isolated profile" })).toBeTruthy();
  await waitFor(() => expect(getControllerAccounts).toHaveBeenCalledWith({ action: "archiveProfile", profile: "isolated", archived: false }));
});

it("asks before permanently deleting an archived profile", async () => {
  const view: AccountsView = {
    status: "Signed in", supportsSavedSwitch: false, membershipVerified: true, models: [],
    executionProfile: null, profileLoginPending: false,
    profiles: [{ id: "isolated", label: "Isolated profile", archived: true }],
    accounts: [], usage: null, projects: [],
  };
  vi.mocked(getControllerAccounts).mockClear().mockImplementation((change) =>
    Promise.resolve(change ? null : view)).mockResolvedValueOnce(view);
  render(<AccountsPage />);

  fireEvent.click(await screen.findByText("Manage isolated profiles"));
  fireEvent.click(screen.getByRole("button", { name: "Permanently delete Isolated profile" }));
  expect(getControllerAccounts).not.toHaveBeenCalledWith({ action: "deleteProfile", profile: "isolated" });
  fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
  expect(screen.queryByRole("button", { name: "Delete profile and data" })).toBeNull();
  fireEvent.click(screen.getByRole("button", { name: "Permanently delete Isolated profile" }));
  vi.mocked(getControllerAccounts).mockResolvedValueOnce(null).mockResolvedValueOnce({ ...view, profiles: [] });
  fireEvent.click(screen.getByRole("button", { name: "Delete profile and data" }));
  await waitFor(() => expect(getControllerAccounts).toHaveBeenCalledWith({ action: "deleteProfile", profile: "isolated" }));
  await waitFor(() => expect(screen.queryByText("Manage isolated profiles")).toBeNull());
});
