// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import {
  connectWorkspace, editDiscoveryProvider, getControllerEnvironment, getDiscoveryProviders, getIntegrationRegistry,
  getIntegrations, listWorkspaces,
} from "@services/tauri";
import { subscribeAppServerEvents } from "@services/events";
import type { WorkspaceInfo } from "@/types";
import type { IntegrationInventory } from "./types";
import { IntegrationsPage } from "./IntegrationsPage";

vi.mock("@services/tauri", () => ({
  listWorkspaces: vi.fn(),
  getDiscoveryProviders: vi.fn(),
  editDiscoveryProvider: vi.fn(),
  connectWorkspace: vi.fn(),
  getIntegrations: vi.fn(),
  getIntegrationRegistry: vi.fn().mockResolvedValue([]),
  getControllerEnvironment: vi.fn(),
}));
vi.mock("@services/events", () => ({ subscribeAppServerEvents: vi.fn(() => () => {}) }));
afterEach(cleanup);

it("manages independent connections without requiring a Codex project", async () => {
  vi.mocked(listWorkspaces).mockResolvedValue([]);
  vi.mocked(getDiscoveryProviders).mockResolvedValue({
    github: {
      Ok: [
        { login: "current", active: true, state: "success" },
        { login: "project-owner", active: false, state: "success" },
      ],
    },
    drive: { Ok: ["my-drive"] },
    dropbox: { Ok: [] },
    dependencies: { codex: true, git: true, githubCli: true, rclone: true },
  });
  vi.mocked(editDiscoveryProvider).mockResolvedValue();
  render(<IntegrationsPage />);

  fireEvent.click(screen.getByRole("button", { name: "Check connections" }));
  expect(await screen.findByText("Google Drive · my-drive")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "Select account" }));
  await waitFor(() => expect(editDiscoveryProvider).toHaveBeenCalledWith({
    action: "githubSwitch", login: "project-owner",
  }));
  const authorize = screen.getByRole<HTMLButtonElement>("button", { name: "Authorize in browser" });
  await waitFor(() => expect(authorize.disabled).toBe(false));
  fireEvent.change(screen.getByLabelText("Cloud provider"), { target: { value: "dropbox" } });
  fireEvent.change(screen.getByLabelText("New connection name"), { target: { value: "project-backups" } });
  fireEvent.click(authorize);
  await waitFor(() => expect(editDiscoveryProvider).toHaveBeenCalledWith({
    action: "cloudLogin", kind: "dropbox", name: "project-backups",
  }));
});

it("keeps the remembered registry while discarding a live response from before an account change", async () => {
  const project = { id: "fixture", connected: true, name: "Fixture" } as WorkspaceInfo;
  vi.mocked(listWorkspaces).mockResolvedValue([project]);
  vi.mocked(connectWorkspace).mockResolvedValue();
  vi.mocked(getControllerEnvironment).mockResolvedValue({ accounts: null, usage: null, installedPlugins: null });
  vi.mocked(getIntegrationRegistry).mockResolvedValue([{
    key: "historical-dropbox", kind: "app", name: "Dropbox",
    scope: "Personal workspace · previous@example.invalid",
    enabled: true, available: true, status: null, lastSeen: 1800000000,
  }]);
  let finish: (value: IntegrationInventory) => void = () => {};
  vi.mocked(getIntegrations).mockReturnValue(new Promise((resolve) => { finish = resolve; }));
  render(<IntegrationsPage />);

  await screen.findByText("Fixture");
  expect(await screen.findByText(/Personal workspace · previous@example.invalid/)).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "Refresh integrations" }));
  await waitFor(() => expect(getIntegrations).toHaveBeenCalledWith(project.id));
  const calls = vi.mocked(subscribeAppServerEvents).mock.calls;
  const receive = calls[calls.length - 1]?.[0];
  await act(async () => {
    receive?.({ workspace_id: "another-project", message: { method: "account/updated" } });
    finish({ items: [], unavailable: ["old workspace"] });
  });
  expect(screen.queryByText(/old workspace/)).toBeNull();
  expect(screen.getByText(/Personal workspace · previous@example.invalid/)).toBeTruthy();
  expect(screen.queryByRole("button", { name: /Disable Dropbox|Connect Dropbox/ })).toBeNull();
});
