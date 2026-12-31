import { useCallback, useEffect, useRef } from "react";
import type { DebugEntry, RateLimitSnapshot } from "@/types";
import { getAccountRateLimits } from "@services/tauri";
import { subscribeAppServerEvents, subscribeControllerRun } from "@services/events";
import { normalizeRateLimits } from "@threads/utils/threadNormalize";
import type { ThreadAction } from "./useThreadsReducer";

type UseThreadRateLimitsOptions = {
  activeWorkspaceId: string | null;
  activeWorkspaceConnected?: boolean;
  getCurrentRateLimits?: (workspaceId: string) => RateLimitSnapshot | null;
  dispatch: React.Dispatch<ThreadAction>;
  onDebug?: (entry: DebugEntry) => void;
};

export function useThreadRateLimits({
  activeWorkspaceId,
  activeWorkspaceConnected,
  getCurrentRateLimits,
  dispatch,
  onDebug,
}: UseThreadRateLimitsOptions) {
  const getCurrentRateLimitsRef = useRef(getCurrentRateLimits);
  const knownWorkspaces = useRef(new Set<string>());
  const lastRequested = useRef<string | null>(null);
  const inFlight = useRef(new Map<string, symbol>());
  useEffect(() => {
    getCurrentRateLimitsRef.current = getCurrentRateLimits;
  }, [getCurrentRateLimits]);

  const refreshAccountRateLimits = useCallback(
    async (workspaceId?: string) => {
      const targetId = workspaceId ?? activeWorkspaceId;
      if (!targetId) {
        return;
      }
      lastRequested.current = targetId;
      if (inFlight.current.has(targetId)) return;
      const request = Symbol();
      knownWorkspaces.current.add(targetId);
      inFlight.current.set(targetId, request);
      onDebug?.({
        id: `${Date.now()}-client-account-rate-limits`,
        timestamp: Date.now(),
        source: "client",
        label: "account/rateLimits/read",
        payload: { workspaceId: targetId },
      });
      try {
        const response = await getAccountRateLimits(targetId);
        if (inFlight.current.get(targetId) !== request) return;
        onDebug?.({
          id: `${Date.now()}-server-account-rate-limits`,
          timestamp: Date.now(),
          source: "server",
          label: "account/rateLimits/read response",
          payload: response,
        });
        const rateLimits =
          (response?.result?.rateLimits as Record<string, unknown> | undefined) ??
          (response?.result?.rate_limits as Record<string, unknown> | undefined) ??
          (response?.rateLimits as Record<string, unknown> | undefined) ??
          (response?.rate_limits as Record<string, unknown> | undefined);
        if (rateLimits || response?.controllerWaiting === true) {
          dispatch({
            type: "setRateLimits",
            workspaceId: targetId,
            rateLimits: {
              ...normalizeRateLimits(rateLimits ?? {}),
              refreshedAt: response.controllerWaiting && !rateLimits
                ? undefined : response.refreshedAt ?? Date.now(),
              workspaceVerified: response.workspaceVerified,
              workspaceName: response.workspaceName,
              ...(response.accountEmail ? { accountEmail: response.accountEmail } : {}),
              controllerScope: response.controllerScope,
              ...(response.controllerWaiting === true ? {
                controllerWaiting: true,
                controllerWaitPhase: response.controllerWaitPhase,
                refreshFailed: response.controllerScope === true,
              } : {}),
            },
          });
        } else {
          throw new Error("Codex did not return a usage snapshot.");
        }
      } catch (error) {
        if (inFlight.current.get(targetId) !== request) return;
        const previous = getCurrentRateLimitsRef.current?.(targetId);
        if (previous) {
          dispatch({
            type: "setRateLimits", workspaceId: targetId,
            rateLimits: { ...previous, refreshFailed: true },
          });
        }
        onDebug?.({
          id: `${Date.now()}-client-account-rate-limits-error`,
          timestamp: Date.now(),
          source: "error",
          label: "account/rateLimits/read error",
          payload: error instanceof Error ? error.message : String(error),
        });
      } finally {
        if (inFlight.current.get(targetId) === request) inFlight.current.delete(targetId);
      }
    },
    [activeWorkspaceId, dispatch, onDebug],
  );

  useEffect(() => {
    if (activeWorkspaceConnected && activeWorkspaceId) {
      void refreshAccountRateLimits(activeWorkspaceId);
      const refreshVisible = () => {
        if (document.visibilityState === "visible") void refreshAccountRateLimits(activeWorkspaceId);
      };
      const timer = window.setInterval(refreshVisible, 60_000);
      window.addEventListener("focus", refreshVisible);
      return () => { window.clearInterval(timer); window.removeEventListener("focus", refreshVisible); };
    }
  }, [activeWorkspaceConnected, activeWorkspaceId, refreshAccountRateLimits]);

  const invalidateUsage = useCallback(() => {
    inFlight.current.clear();
    for (const workspaceId of knownWorkspaces.current) {
      dispatch({ type: "setRateLimits", workspaceId, rateLimits: null });
    }
    const target = activeWorkspaceConnected && activeWorkspaceId ? activeWorkspaceId : lastRequested.current;
    if (target) void refreshAccountRateLimits(target);
  }, [activeWorkspaceConnected, activeWorkspaceId, dispatch, refreshAccountRateLimits]);

  useEffect(() => subscribeAppServerEvents(({ message }) => {
    if (message.method === "account/updated" || message.method === "account/login/completed") {
      invalidateUsage();
    }
  }), [invalidateUsage]);

  const runScope = useRef<string | null>(null);
  useEffect(() => subscribeControllerRun((run) => {
    const scope = run?.intent === "running" ? `${run.id}/${run.phase}` : null;
    if (runScope.current !== scope) {
      runScope.current = scope;
      invalidateUsage();
    }
  }), [invalidateUsage]);

  const refreshAfterUsageNotice = useCallback(async (workspaceId: string) => {
    const refreshedAt = getCurrentRateLimitsRef.current?.(workspaceId)?.refreshedAt ?? 0;
    if (Date.now() - refreshedAt >= 30_000) await refreshAccountRateLimits(workspaceId);
  }, [refreshAccountRateLimits]);

  return { refreshAccountRateLimits, refreshAfterUsageNotice };
}
