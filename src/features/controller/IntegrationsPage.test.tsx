// @vitest-environment jsdom
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { editDiscoveryProvider, getDiscoveryProviders, listWorkspaces } from "@services/tauri";
import { IntegrationsPage } from "./IntegrationsPage";

vi.mock("@services/tauri", () => ({
  listWorkspaces: vi.fn(),
  getDiscoveryProviders: vi.fn(),
  editDiscoveryProvider: vi.fn(),
}));
vi.mock("@services/events", () => ({ subscribeAppServerEvents: () => () => {} }));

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
