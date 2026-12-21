import type { LocalChatContext } from "@services/tauri";
import type { WorkspaceInfo } from "@/types";
import { getThreadListNextCursor, isWithinWorkspaceRoot } from "@threads/utils/threadActionHelpers";
import { normalizeRootPath } from "@threads/utils/threadNormalize";
import { shouldHideSubagentThreadFromSidebar } from "@threads/utils/threadRpc";

export type LocalChat = { id: string; title: string; cwd: string; controllerWorkspaceId?: string; projectId?: string };

export function isProjectWorkspace(workspace: WorkspaceInfo, context?: LocalChatContext | null) {
  if (workspace.id.startsWith("chat-context:")) return false;
  const path = normalizeRootPath(workspace.path);
  if (/(?:^|\/)\.codex-agent-worktrees(?:\/|$)/i.test(path)) return Boolean(workspace.parentId);
  if (/^controller-live-objective-[a-f0-9-]{36}$/i.test(workspace.name)) return false;
  if (!context) return true;
  if (path === normalizeRootPath(context.scratch)) return false;
  const temp = context.temporaryRoot && normalizeRootPath(context.temporaryRoot);
  if (!temp || !isWithinWorkspaceRoot(path, temp)) return true;
  const nativeFolder = path.slice(temp.length + 1).split("/")[0];
  return !/^(?:pr31-live-|live-worktree-switch-)[a-f0-9-]{36}$/i.test(nativeFolder);
}

export function readChatPage(response: Record<string, unknown>) {
  if (response.error) {
    const error = response.error as { message?: string };
    throw new Error(error.message || "Codex could not list conversations.");
  }
  const result = (response.result ?? response) as Record<string, unknown>;
  const chats: LocalChat[] = [];
  for (const thread of Array.isArray(result.data) ? result.data : []) {
    if (typeof thread?.id !== "string" || thread.ephemeral || shouldHideSubagentThreadFromSidebar(thread.source)) continue;
    chats.push({
      id: thread.id,
      title: (typeof thread.name === "string" && thread.name.trim())
        || (typeof thread.preview === "string" && thread.preview.trim()) || "Untitled chat",
      cwd: typeof thread.cwd === "string" ? thread.cwd : "",
      controllerWorkspaceId: typeof thread.controllerWorkspaceId === "string" ? thread.controllerWorkspaceId : undefined,
      projectId: typeof thread.projectId === "string" ? thread.projectId : undefined,
    });
  }
  const projects = Array.isArray(result.projects) ? result.projects as LocalChatContext["projects"] : undefined;
  return { chats, cursor: getThreadListNextCursor(result), ...(projects ? { projects } : {}) };
}

export function groupChats(context: LocalChatContext, workspaces: WorkspaceInfo[], chats: LocalChat[]) {
  const scratch = normalizeRootPath(context.scratch);
  const rootProjects = workspaces.filter((workspace) => !workspace.parentId && isProjectWorkspace(workspace, context));
  const sections = new Map(context.projects.map((project) => [
    project.id, { ...project, chats: [] as LocalChat[] },
  ]));
  for (const workspace of context.nativeProjects ? [] : rootProjects) {
    if (!context.projects.some((project) => project.roots.some((root) =>
      normalizeRootPath(root) === normalizeRootPath(workspace.path)))) {
      sections.set(workspace.id, { id: workspace.id, name: workspace.name, roots: [workspace.path], chats: [] });
    }
  }
  const roots = [...sections.values()].flatMap((project) =>
    project.roots.map((root) => ({ project, path: normalizeRootPath(root) })))
    .sort((left, right) => right.path.length - left.path.length);
  const projectless = new Set(context.projectless);
  const unassigned: LocalChat[] = [];
  for (const chat of chats) {
    const override = workspaces.find((workspace) => workspace.id === chat.controllerWorkspaceId);
    const workingCopy = workspaces.find((workspace) =>
      normalizeRootPath(workspace.path) === normalizeRootPath(chat.cwd));
    const parent = workspaces.find((workspace) => workspace.id === workingCopy?.parentId);
    const path = normalizeRootPath(override?.path || parent?.path || chat.cwd);
    const match = projectless.has(chat.id) || path === scratch ? undefined
      : sections.get(chat.projectId ?? context.assignments[chat.id]) ??
        roots.find((root) => path && isWithinWorkspaceRoot(path, root.path))?.project;
    if (match) match.chats.push(chat);
    else unassigned.push(chat);
  }
  return { projects: [...sections.values()].filter((project) => project.chats.length || context.nativeProjects ||
    rootProjects.some((workspace) => project.roots.some((root) =>
      normalizeRootPath(root) === normalizeRootPath(workspace.path)))), unassigned };
}

// Only an explicit imperative opens a draft. Conversation content and model
// responses can never authorize a background goal or a verification command.
export function objectiveRequest(message: string): string | null {
  const text = message.trim();
  const directive = /^(?:\/goal(?=\s|:|$)|(?:(?:please|can you|could you)\s+)?(?:start|create|add|launch|turn (?:this|the) chat into)\s+(?:an?\s+)?(?:autonomous (?:run|objective)|objective)\b)/i.exec(text);
  if (!directive) return null;
  return text.slice(directive[0].length).replace(/^\s*(?::|[-–—]|\bto\b|\bfor\b)\s*/i, "").trim();
}
