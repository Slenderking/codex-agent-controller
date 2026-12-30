import type { RateLimitSnapshot } from "../../../types";
import { formatRelativeTime } from "../../../utils/time";

type UsageLabels = {
  sessionPercent: number | null;
  weeklyPercent: number | null;
  sessionResetLabel: string | null;
  weeklyResetLabel: string | null;
  creditsLabel: string | null;
  showWeekly: boolean;
};

const clampPercent = (value: number) =>
  Math.min(Math.max(Math.round(value), 0), 100);

export function usageResetTime(resetsAt?: number | null) {
  if (typeof resetsAt !== "number" || !Number.isFinite(resetsAt)) {
    return null;
  }
  return resetsAt > 1_000_000_000_000 ? resetsAt : resetsAt * 1000;
}

function formatResetLabel(resetsAt?: number | null) {
  const resetMs = usageResetTime(resetsAt);
  if (resetMs === null) return null;
  const relative = formatRelativeTime(resetMs).replace(/^in\s+/i, "");
  return `Resets ${relative}`;
}

export function usageRefreshStatus(snapshot: RateLimitSnapshot | null, now: number) {
  const refreshedAt = snapshot?.refreshedAt;
  const lastRefresh = refreshedAt ? new Date(refreshedAt) : null;
  const resetPassed = [snapshot?.primary, snapshot?.secondary].some((window) => {
    const reset = usageResetTime(window?.resetsAt);
    return reset !== null && reset <= now;
  });
  const stale = Boolean(snapshot && (snapshot.refreshFailed || !refreshedAt || now - refreshedAt >= 120_000 || resetPassed));
  const verified = snapshot?.workspaceVerified === true;
  const status = !lastRefresh ? "Usage unavailable" : stale ? "Stale" : !verified ? "Workspace unverified" : "Last refreshed";
  return {
    stale,
    verified,
    status: lastRefresh ? `${status} · ${lastRefresh.toLocaleTimeString()}` : status,
    lastRefresh,
  };
}

export function controllerUsageStatus(snapshot: RateLimitSnapshot | null) {
  if (!snapshot?.controllerWaiting) return null;
  const phase = snapshot.controllerWaitPhase;
  if (phase === "waitingForConversation") return "Run waiting for conversation access";
  if (phase === "waitingForAuthentication") return "Run waiting for sign-in";
  if (phase === "waitingForUsage") return "Run waiting for usage";
  return "Run checking execution workspace";
}

function formatCreditsLabel(accountRateLimits: RateLimitSnapshot | null) {
  const credits = accountRateLimits?.credits ?? null;
  if (!credits?.hasCredits) {
    return null;
  }
  if (credits.unlimited) {
    return "Available credits: Unlimited";
  }
  const balance = credits.balance?.trim() ?? "";
  if (!balance) {
    return null;
  }
  const intValue = Number.parseInt(balance, 10);
  if (Number.isFinite(intValue) && intValue > 0) {
    return `Available credits: ${intValue}`;
  }
  const floatValue = Number.parseFloat(balance);
  if (Number.isFinite(floatValue) && floatValue > 0) {
    const rounded = Math.round(floatValue);
    return rounded > 0 ? `Available credits: ${rounded}` : null;
  }
  return null;
}

export function getUsageLabels(
  accountRateLimits: RateLimitSnapshot | null,
  showRemaining: boolean,
): UsageLabels {
  const usagePercent = accountRateLimits?.primary?.usedPercent;
  const globalUsagePercent = accountRateLimits?.secondary?.usedPercent;
  const sessionPercent =
    typeof usagePercent === "number"
      ? showRemaining
        ? 100 - clampPercent(usagePercent)
        : clampPercent(usagePercent)
      : null;
  const weeklyPercent =
    typeof globalUsagePercent === "number"
      ? showRemaining
        ? 100 - clampPercent(globalUsagePercent)
        : clampPercent(globalUsagePercent)
      : null;

  return {
    sessionPercent,
    weeklyPercent,
    sessionResetLabel: formatResetLabel(accountRateLimits?.primary?.resetsAt),
    weeklyResetLabel: formatResetLabel(accountRateLimits?.secondary?.resetsAt),
    creditsLabel: formatCreditsLabel(accountRateLimits),
    showWeekly: Boolean(accountRateLimits?.secondary),
  };
}
