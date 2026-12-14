export type RunPhase =
  | "preparing" | "running" | "waitingForUsage" | "reconnecting" | "verifying"
  | "paused" | "stopped" | "completed" | "blocked";

export type RunSpec = {
  objective: string;
  criteria: string;
  verificationCommand: string[];
  tokenBudget: number;
};

export type ControllerRun = {
  id: string;
  workspaceId: string;
  worktree: string;
  spec: RunSpec;
  intent: "running" | "paused" | "stopped";
  phase: RunPhase;
  detail: string;
  threadId: string | null;
  nextRetryAt: number | null;
  tokensUsed: number;
  pending?: string;
  evidence: { exitCode: number; head: string; fingerprint: string; checkedAt: number } | null;
};

export type ControllerEnvironment = {
  accounts: {
    activeSessionId: string | null;
    sessions: Array<{
      sessionId: string;
      email: string | null;
      selectedWorkspaceAccountId: string | null;
      workspaces: Array<{ accountId: string; name: string | null }>;
    }>;
  } | null;
  usage: {
    ordinaryUsageAllowed: boolean | null;
    rateLimitsByLimitId: Record<string, {
      primary?: { usedPercent: number };
      secondary?: { usedPercent: number };
    }> | null;
  } | null;
  installedPlugins: string[] | null;
};
