// @vitest-environment jsdom
import { act, fireEvent, render, renderHook, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { useState } from "react";
import type { RateLimitSnapshot } from "@/types";
import { getAccountRateLimits } from "@services/tauri";
import { SidebarBottomRail } from "@app/components/SidebarBottomRail";
import { normalizeRateLimits } from "@threads/utils/threadNormalize";
import { useThreadRateLimits } from "./useThreadRateLimits";

vi.mock("@services/tauri", () => ({
  getAccountRateLimits: vi.fn(),
}));

vi.mock("@services/events", () => ({
  subscribeAppServerEvents: () => () => {},
  subscribeControllerRun: () => () => {},
}));

describe("useThreadRateLimits", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it("refreshes rate limits on connect and dispatches normalized data", async () => {
    const dispatch = vi.fn();
    const onDebug = vi.fn();
    const rawRateLimits = {
      primary: {
        used_percent: "25",
        window_duration_mins: 60,
        resets_at: 12345,
      },
    };

    vi.mocked(getAccountRateLimits).mockResolvedValue({
      result: { rate_limits: rawRateLimits },
    });

    renderHook(() =>
      useThreadRateLimits({
        activeWorkspaceId: "ws-1",
        activeWorkspaceConnected: true,
        dispatch,
        onDebug,
      }),
    );

    await waitFor(() => {
      expect(getAccountRateLimits).toHaveBeenCalledWith("ws-1");
    });

    await waitFor(() => {
      expect(dispatch).toHaveBeenCalledWith({
        type: "setRateLimits",
        workspaceId: "ws-1",
        rateLimits: { ...normalizeRateLimits(rawRateLimits), refreshedAt: expect.any(Number) },
      });
    });

    expect(onDebug).toHaveBeenCalledWith(
      expect.objectContaining({
        source: "client",
        label: "account/rateLimits/read",
        payload: { workspaceId: "ws-1" },
      }),
    );
    expect(onDebug).toHaveBeenCalledWith(
      expect.objectContaining({
        source: "server",
        label: "account/rateLimits/read response",
        payload: { result: { rate_limits: rawRateLimits } },
      }),
    );
  });

  it("allows manual refresh with an explicit workspace id", async () => {
    const dispatch = vi.fn();
    const rawRateLimits = {
      primary: { usedPercent: 10, windowDurationMins: 30, resetsAt: 777 },
    };

    vi.mocked(getAccountRateLimits).mockResolvedValue({
      rateLimits: rawRateLimits,
    });

    const { result } = renderHook(() =>
      useThreadRateLimits({
        activeWorkspaceId: "ws-1",
        activeWorkspaceConnected: false,
        dispatch,
      }),
    );

    await act(async () => {
      await result.current.refreshAccountRateLimits("ws-2");
    });

    expect(getAccountRateLimits).toHaveBeenCalledWith("ws-2");
    expect(dispatch).toHaveBeenCalledWith({
      type: "setRateLimits",
      workspaceId: "ws-2",
      rateLimits: { ...normalizeRateLimits(rawRateLimits), refreshedAt: expect.any(Number) },
    });
  });

  it("does not auto-refresh again when accessor callback identity changes", async () => {
    const dispatch = vi.fn();

    vi.mocked(getAccountRateLimits).mockResolvedValue({
      result: { rate_limits: {} },
    });

    const { rerender } = renderHook(
      ({
        getCurrentRateLimits,
      }: {
        getCurrentRateLimits: (workspaceId: string) => null;
      }) =>
        useThreadRateLimits({
          activeWorkspaceId: "ws-1",
          activeWorkspaceConnected: true,
          dispatch,
          getCurrentRateLimits,
        }),
      {
        initialProps: {
          getCurrentRateLimits: () => null,
        },
      },
    );

    await waitFor(() => {
      expect(getAccountRateLimits).toHaveBeenCalledTimes(1);
    });

    rerender({
      getCurrentRateLimits: () => null,
    });

    await act(async () => {
      await Promise.resolve();
    });

    expect(getAccountRateLimits).toHaveBeenCalledTimes(1);
  });

  it("reports errors via debug callback without dispatching", async () => {
    const dispatch = vi.fn();
    const onDebug = vi.fn();

    vi.mocked(getAccountRateLimits).mockRejectedValue(new Error("Nope"));

    const { result } = renderHook(() =>
      useThreadRateLimits({
        activeWorkspaceId: "ws-1",
        dispatch,
        onDebug,
      }),
    );

    await act(async () => {
      await result.current.refreshAccountRateLimits();
    });

    expect(dispatch).not.toHaveBeenCalled();
    expect(onDebug).toHaveBeenCalledWith(
      expect.objectContaining({
        source: "error",
        label: "account/rateLimits/read error",
        payload: "Nope",
      }),
    );
  });

  it("keeps missing values out of a fresh snapshot", async () => {
    const dispatch = vi.fn();
    const previousRateLimits = {
      primary: {
        usedPercent: 42,
        windowDurationMins: 60,
        resetsAt: 12345,
      },
      secondary: {
        usedPercent: 70,
        windowDurationMins: 10080,
        resetsAt: 99999,
      },
      credits: {
        hasCredits: true,
        unlimited: false,
        balance: "5",
      },
      planType: "pro",
    } as const;

    vi.mocked(getAccountRateLimits).mockResolvedValue({
      result: {
        rate_limits: {
          primary: { resets_at: 88888 },
          secondary: {},
        },
      },
    });

    const { result } = renderHook(() =>
      useThreadRateLimits({
        activeWorkspaceId: "ws-1",
        dispatch,
        getCurrentRateLimits: () => previousRateLimits,
      }),
    );

    await act(async () => {
      await result.current.refreshAccountRateLimits();
    });

    expect(dispatch).toHaveBeenCalledWith({
      type: "setRateLimits",
      workspaceId: "ws-1",
      rateLimits: {
        ...normalizeRateLimits({ primary: { resets_at: 88888 }, secondary: {} }),
        refreshedAt: expect.any(Number),
      },
    });
  });

  it("updates rendered sidebar bars, countdowns and freshness from a manual refresh", async () => {
    const now = Math.floor(Date.now() / 1000);
    const usage = (short: number, week: number) => ({
      workspaceVerified: true,
      workspaceName: "Business",
      controllerScope: true,
      result: { rateLimits: {
        primary: { usedPercent: short, resetsAt: now + 31 },
        secondary: { usedPercent: week, resetsAt: now + 86_430 },
      } },
    });
    vi.mocked(getAccountRateLimits)
      .mockResolvedValueOnce({
        ...usage(7, 32),
        accountEmail: "browsing@example.test",
        workspaceName: "Browsing Business",
        controllerScope: false,
        controllerWaiting: true,
        controllerWaitPhase: "waitingForConversation",
      })
      .mockResolvedValueOnce(usage(23, 31))
      .mockResolvedValueOnce(usage(73, 39))
      .mockRejectedValueOnce(new Error("Offline"));

    function UsageSidebar({ remaining = false }: { remaining?: boolean }) {
      const [snapshot, setSnapshot] = useState<RateLimitSnapshot | null>(null);
      const { refreshAccountRateLimits } = useThreadRateLimits({
        activeWorkspaceId: "ws-1",
        getCurrentRateLimits: () => snapshot,
        dispatch: (action) => {
          if (action.type === "setRateLimits") setSnapshot(action.rateLimits);
        },
      });
      return <SidebarBottomRail
        rateLimits={snapshot}
        usageShowRemaining={remaining}
        onRefreshUsage={() => void refreshAccountRateLimits()}
        onOpenSettings={() => {}}
        onOpenDebug={() => {}}
        showDebugButton={false}
        showAccountSwitcher={false}
        accountLabel=""
        accountActionLabel=""
        accountDisabled={true}
        accountSwitching={false}
        accountCancelDisabled={true}
        onSwitchAccount={() => {}}
        onCancelSwitchAccount={() => {}}
      />;
    }

    const { rerender } = render(<UsageSidebar />);
    const refresh = screen.getByRole("button", { name: "Refresh Codex usage" });
    fireEvent.click(refresh);
    await screen.findByText("7%");
    expect(screen.getByText("Browsing Business · Browsing workspace")).toBeTruthy();
    expect(screen.getByText("Run waiting for conversation access")).toBeTruthy();
    expect(screen.getByText("browsing@example.test")).toBeTruthy();
    expect(screen.getByText(/^Last refreshed · /)).toBeTruthy();

    fireEvent.click(refresh);
    await screen.findByText("23%");
    const short = screen.getByRole("progressbar", { name: "Session usage used" });
    expect(short.firstElementChild?.getAttribute("style")).toContain("width: 23%");
    expect(screen.getByText("Business · Autonomous run")).toBeTruthy();
    expect(screen.queryByText("Run waiting for conversation access")).toBeNull();
    expect(screen.queryByText("browsing@example.test")).toBeNull();
    expect(screen.getByText("Resets in 1m")).toBeTruthy();

    fireEvent.click(refresh);
    await screen.findByText("73%");
    expect(short.firstElementChild?.getAttribute("style")).toContain("width: 73%");
    const weekly = screen.getByRole("progressbar", { name: "Weekly usage used" });
    expect(weekly.firstElementChild?.getAttribute("style")).toContain("width: 39%");
    expect(screen.getByText(/^Last refreshed · /)).toBeTruthy();

    rerender(<UsageSidebar remaining />);
    const remaining = screen.getByRole("progressbar", { name: "Session usage remaining" });
    expect(remaining.firstElementChild?.getAttribute("style")).toContain("width: 27%");
    expect(screen.getByRole("progressbar", { name: "Weekly usage remaining" }).getAttribute("aria-valuenow")).toBe("61");

    fireEvent.click(refresh);
    expect(await screen.findByText(/^Stale · /)).toBeTruthy();
    expect(remaining.getAttribute("aria-valuenow")).toBe("27");
  });
});
