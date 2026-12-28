export type RunPhase =
  | "preparing" | "running" | "waitingForUsage" | "waitingForAuthentication" | "waitingForConversation" | "reconnecting" | "verifying"
  | "paused" | "stopped" | "completed" | "blocked";

export type ObjectiveModelSettings = {
  model?: string;
  reasoningEffort?: string;
  fallback: "eligibleAlternative" | "requireSelection";
};

export type ObjectiveModelOption = {
  model: string;
  displayName: string;
  reasoningEfforts: string[];
  defaultReasoningEffort: string | null;
};

export type RunSpec = {
  objective: string;
  criteria: string;
  verificationCommand: string[];
  tokenBudget: number;
  attachmentFolder?: string;
  modelSettings?: ObjectiveModelSettings;
  existingThreadId?: string;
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
  model?: string;
  reasoningEffort?: string;
  nextRetryAt: number | null;
  tokensUsed: number;
  pending?: string;
  evidence: { exitCode: number; head: string; fingerprint: string; checkedAt: number; independentReview?: string } | null;
};

export type ControllerEnvironment = {
  executionProfile?: boolean;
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
  models?: ObjectiveModelOption[] | null;
};

export type ExecutionContext = { user: string; workspace: string };
export type AccountWorkspace = {
  id: string;
  name: string | null;
  kind: "personal" | "workspace" | null;
  enabled: boolean;
  access: boolean | null;
  model: string | null;
  active: boolean;
};
export type AccountProfile = {
  id: string;
  email: string | null;
  enabled: boolean;
  active: boolean;
  hidden?: boolean;
  sessionId: string | null;
  lastSeenConnected?: boolean;
  profile?: string | null;
  inSharedHome?: boolean;
  inIsolatedHome?: boolean;
  authenticated?: boolean;
  usage?: AccountsView["usage"];
  preferredWorkspace: string | null;
  workspaces: AccountWorkspace[];
};
export type AccountExecutionHistoryEntry = {
  usedAt: number | null;
  accountId: string | null;
  email: string | null;
  profileId: string | null;
  workspaceId: string | null;
  workspaceName: string | null;
  projectName: string;
  runId: string;
  threadId: string | null;
  model: string | null;
  switched: boolean;
  legacy: boolean;
};
export type UsageWindow = { usedPercent: number; resetsAt?: number; windowDurationMins?: number };
export type SignInBrowser = "default" | "edge" | "chrome" | "firefox" | "brave";
export type HomeSignIn = {
  status: "signedIn" | "signedOut" | "otherAuth" | "unverified";
  email: string | null;
};
export type AccountsView = {
  status: string;
  supportsSavedSwitch: boolean | null;
  membershipVerified: boolean;
  executionProfile: string | null;
  sharedSignIn?: HomeSignIn | null;
  profiles: Array<{ id: string; label: string; archived?: boolean; deleting?: boolean; signIn?: HomeSignIn | null }>;
  signInBrowser?: SignInBrowser;
  signInBrowsers?: SignInBrowser[];
  profileLoginPending: boolean;
  accounts: AccountProfile[];
  executionHistory?: AccountExecutionHistoryEntry[];
  projects: Array<{ name: string; path: string; allowed: ExecutionContext[] | null }>;
  models: string[];
  usage: {
    workspace: string;
    checkedAt: number;
    ordinaryUsageAllowed: boolean | null;
    primary: UsageWindow | null;
    secondary: UsageWindow | null;
  } | null;
};
export type AccountEdit =
  | { action: "selectProfile"; profile: string | null }
  | { action: "archiveProfile"; profile: string; archived: boolean }
  | { action: "deleteProfile"; profile: string }
  | { action: "hideAccount"; user: string; hidden: boolean }
  | { action: "forgetAccount"; user: string }
  | { action: "signInBrowser"; browser: SignInBrowser }
  | { action: "activateProfileWorkspace"; profile: string | null; sessionId: string; workspace: string }
  | { action: "accountEnabled"; user: string; enabled: boolean }
  | { action: "workspaceEnabled"; user: string; workspace: string; enabled: boolean }
  | { action: "preference"; user: string; workspace: string; preferred: boolean; model: string | null }
  | { action: "project"; project: string; allowed: ExecutionContext[] | null };

export type IntegrationKind = "app" | "plugin" | "skill" | "mcp";
export type RememberedIntegration = {
  key: string;
  kind: IntegrationKind | "github" | "drive" | "dropbox";
  name: string;
  scope: string;
  enabled: boolean | null;
  available: boolean | null;
  status: string | null;
  lastSeen: number;
};
export type IntegrationInventory = {
  items: Array<{
    id: string;
    name: string;
    kind: IntegrationKind;
    enabled: boolean | null;
    accessible: boolean | null;
    editable: boolean;
    oauth: boolean;
    status: string | null;
  }>;
  unavailable: string[];
};
export type IntegrationDiscovery = {
  inventory: IntegrationInventory;
  accounts: ControllerEnvironment["accounts"];
};
export type IntegrationEdit =
  | { action: "toggle"; kind: IntegrationKind; id: string; enabled: boolean }
  | { action: "addHttps"; name: string; url: string }
  | { action: "connect"; name: string };

export type GithubAccount = { login: string; active: boolean; state: string };
type ProviderResult<T> = { Ok: T } | { Err: string };
export type ProviderStatus = {
  github: ProviderResult<GithubAccount[]>;
  drive: ProviderResult<string[]>;
  dropbox: ProviderResult<string[]>;
  dependencies: Record<"codex" | "git" | "githubCli" | "rclone", boolean>;
  registryWarning?: string;
};
export type ProviderEdit =
  | { action: "githubLogin" }
  | { action: "githubSwitch"; login: string }
  | { action: "cloudLogin"; kind: "drive" | "dropbox"; name: string };
export type ProjectSource = {
  kind: "local" | "drive" | "dropbox" | "connectedDrive" | "connectedDropbox" | "github";
  location: string;
  account?: string;
};
export type ProjectAsset = {
  kind: "repository" | "archive" | "conversation";
  name: string;
  reference: string;
  revision: string | null;
  modified: number;
};
export type ProjectGroup = {
  id: string;
  name: string;
  snapshots: Array<{ source: ProjectSource; asset: ProjectAsset }>;
  histories: Array<{ source: ProjectSource; asset: ProjectAsset }>;
};
export type GroupCatalog = { groups: ProjectGroup[]; errors: string[] };
export type GroupOutcome = { name: string; queued: boolean; detail: string };
export type RecoveryPlan = {
  objective: string;
  criteria: string;
  originalObjective?: string;
  decisions: string[];
  priorErrors: string[];
  unfinished: string[];
  latestState: string;
  humanReview: boolean;
};
export type RecoveryResult = {
  id: string;
  draft: {
    repository: string;
    sourceRevision: string;
    objective: string;
    decisions: string[];
    unfinished: string[];
    evidence: string[];
  };
};
export type ProjectQueue = {
  enabled: boolean;
  items: Array<{
    id: string;
    repo: string;
    spec: RunSpec;
    sourceRevision?: string;
    recoveryPlan?: RecoveryPlan;
    recoveryReviewRequired?: boolean;
    worktree?: string | null;
    state: "pending" | "analyzing" | "running" | "needsAttention" | "completed" | "cancelled";
    detail: string;
  }>;
};
