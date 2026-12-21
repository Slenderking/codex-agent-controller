import { useCallback, useEffect, useRef, useState } from "react";
import type { WorkspaceInfo } from "@/types";
import { subscribeAppServerEvents, subscribeControllerContext } from "@services/events";
import { getLocalChatContext, getLocalChatHistory, isWorkspacePathDir, listThreads, manageLocalChat, pickWorkspacePath, type LocalChatContext } from "@services/tauri";
import { normalizeRootPath } from "@threads/utils/threadNormalize";
import { buildItemsFromThread } from "@utils/threadItems";
import { ask } from "@tauri-apps/plugin-dialog";
import { pushErrorToast } from "@services/toasts";
import { isProjectWorkspace, readChatPage, type LocalChat } from "./chatCatalog";

type Options = {
  open: boolean;
  workspaces: WorkspaceInfo[];
  addWorkspace: (path: string, options: { activate: boolean; chatContext?: boolean }) => Promise<WorkspaceInfo | null>;
  connectWorkspace: (workspace: WorkspaceInfo) => Promise<void>;
  newDraft: (workspace: WorkspaceInfo) => Promise<void>;
  openThread: (threadId: string, workspaceId: string) => void;
};

export function useLocalChats({ open, workspaces, addWorkspace, connectWorkspace, newDraft, openThread }: Options) {
  const [context, setContext] = useState<LocalChatContext | null>(null);
  const [chats, setChats] = useState<LocalChat[]>([]);
  const [cursor, setCursor] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [archived, setArchived] = useState(false);
  const [history, setHistory] = useState<{
    id: string; workspaceId: string; title: string; viewOnly: boolean;
    items: ReturnType<typeof buildItemsFromThread>; cursor: string | null; error?: string;
  } | null>(null);
  const generation = useRef(0);
  const opening = useRef(false);
  const pendingWorkspaces = useRef(new Map<string, Promise<WorkspaceInfo>>());
  const workspacesRef = useRef(workspaces);
  workspacesRef.current = workspaces;
  const invalidate = useCallback(() => { generation.current++; }, []);
  useEffect(() => {
    let active = true;
    void getLocalChatContext().then((value) => { if (active) setContext(value); }).catch(() => {});
    return () => { active = false; };
  }, []);

  const ensureWorkspace = useCallback(async (path: string, workspaceId?: string) => {
    const key = normalizeRootPath(path);
    const pending = pendingWorkspaces.current.get(key);
    if (pending) return pending;
    const known = workspacesRef.current.find((entry) => workspaceId
      ? entry.id === workspaceId
      : normalizeRootPath(entry.path) === key);
    const request = (async () => {
      const workspace = known ?? await addWorkspace(path, { activate: false, chatContext: true });
      if (!workspace) throw new Error("The conversation's local folder could not be opened.");
      if (!workspace.connected) await connectWorkspace(workspace);
      return workspace;
    })();
    pendingWorkspaces.current.set(key, request);
    try {
      return await request;
    } finally {
      pendingWorkspaces.current.delete(key);
    }
  }, [addWorkspace, connectWorkspace]);

  const load = useCallback(async (page: string | null = null) => {
    const request = ++generation.current;
    setBusy(true);
    setError("");
    try {
      const local = await getLocalChatContext();
      if (request !== generation.current) return;
      setContext(local);
      const anchor = workspacesRef.current.find((entry) => entry.connected);
      // A fresh install can list existing Codex threads before any project is added.
      const workspace = await ensureWorkspace(anchor?.path || local.historyRoot || local.scratch, anchor?.id);
      let next = page;
      const seen = new Set<string | null>();
      do {
        seen.add(next);
        const response = await listThreads(workspace.id, next, 100, "updated_at", true, archived);
        if (request !== generation.current) return;
        const data = readChatPage(response as Record<string, unknown>);
        if (data.projects) setContext({ ...local, projects: data.projects, nativeProjects: true });
        const firstPage = next === null;
        setChats((previous) => {
          const byId = new Map((firstPage ? [] : previous).map((chat) => [chat.id, chat]));
          for (const chat of data.chats) byId.set(chat.id, chat);
          return [...byId.values()];
        });
        next = seen.has(data.cursor) ? null : data.cursor;
        setCursor(next);
      } while (next);
    } catch (failure) {
      if (request === generation.current) setError(String(failure));
    } finally {
      if (request === generation.current) setBusy(false);
    }
  }, [archived, ensureWorkspace]);

  useEffect(() => {
    if (!open) return;
    const reload = () => {
      setHistory(null);
      setChats([]);
      setCursor(null);
      void load();
    };
    reload();
    const stopAccount = subscribeAppServerEvents(({ message }) => {
      if (message.method === "account/updated" || message.method === "account/login/completed") reload();
      const params = message.params as Record<string, unknown> | undefined;
      const thread = params?.thread;
      if (!archived && message.method === "thread/started" && thread) {
        const [chat] = readChatPage({ data: [thread] }).chats;
        if (chat) setChats((prior) => prior.some((entry) => entry.id === chat.id) ? prior : [chat, ...prior]);
      }
      if ((message.method === "thread/archived" || message.method === "thread/deleted") &&
        typeof params?.threadId === "string" && !archived) {
        setChats((prior) => prior.filter((chat) => chat.id !== params.threadId));
      }
      if (message.method === "thread/name/updated") {
        const { threadId, threadName } = params ?? {};
        if (typeof threadName === "string" && threadName.trim()) {
          setChats((prior) => prior.map((chat) => chat.id === threadId ? { ...chat, title: threadName } : chat));
        }
      }
    });
    const stopContext = subscribeControllerContext(reload);
    return () => { invalidate(); stopAccount(); stopContext(); };
  }, [archived, invalidate, load, open]);

  const navigate = async (action: () => Promise<void>, errorTitle?: string) => {
    if (opening.current) return;
    opening.current = true;
    setError("");
    try {
      await action();
    } catch (failure) {
      setError(String(failure));
      if (errorTitle) pushErrorToast({ title: errorTitle, message: String(failure) });
    } finally {
      opening.current = false;
    }
  };
  const startChat = (path?: string) => navigate(async () => {
    const scratch = context?.scratch ?? (await getLocalChatContext()).scratch;
    setHistory(null);
    await newDraft(await ensureWorkspace(path || scratch));
  });
  const chooseFolder = () => navigate(async () => {
    const path = await pickWorkspacePath();
    if (path) {
      setHistory(null);
      await newDraft(await ensureWorkspace(path));
    }
  });
  const selectChat = (chat: LocalChat) => navigate(async () => {
    const local = context ?? await getLocalChatContext();
    const sourceWorkspace = workspacesRef.current.find((entry) => entry.id === chat.controllerWorkspaceId);
    const hasFolder = Boolean(sourceWorkspace || (chat.cwd && await isWorkspacePathDir(chat.cwd)));
    const viewOnly = archived || !hasFolder;
    const anchor = viewOnly ? workspacesRef.current.find((entry) => entry.connected) : sourceWorkspace;
    const workspace = await ensureWorkspace(anchor?.path ||
      (viewOnly ? local.historyRoot || local.scratch : chat.cwd), anchor?.id);
    const selected = { id: chat.id, workspaceId: workspace.id, title: chat.title, viewOnly, items: [], cursor: null };
    const request = generation.current;
    setHistory(selected);
    if (!viewOnly) openThread(chat.id, workspace.id);
    try {
      const page = await getLocalChatHistory(workspace.id, chat.id, null);
      if (request === generation.current) setHistory({
        ...selected, items: buildItemsFromThread({ turns: page.turns }), cursor: page.nextCursor,
      });
    } catch (failure) {
      if (request === generation.current) setHistory({ ...selected, error: String(failure) });
    }
  });
  const loadOlder = () => navigate(async () => {
    if (!history?.cursor) return;
    const request = generation.current;
    const page = await getLocalChatHistory(history.workspaceId, history.id, history.cursor);
    if (request !== generation.current) return;
    const old = buildItemsFromThread({ turns: page.turns });
    const ids = new Set(history.items.map((item) => item.id));
    setHistory({ ...history, items: [...old.filter((item) => !ids.has(item.id)), ...history.items],
      cursor: page.nextCursor === history.cursor ? null : page.nextCursor });
  });
  const manage = (chat: LocalChat, action: "archive" | "restore" | "delete") => navigate(async () => {
    if (action === "delete" && !await ask(
      `Permanently delete “${chat.title}” and its history from Codex?`,
      { title: "Delete conversation", kind: "warning", okLabel: "Delete" },
    )) return;
    const local = context ?? await getLocalChatContext();
    const connected = workspacesRef.current.find((entry) => entry.connected);
    const workspace = await ensureWorkspace(connected?.path || local.historyRoot || local.scratch, connected?.id);
    await manageLocalChat(workspace.id, chat.id, action);
    setChats((previous) => previous.filter((entry) => entry.id !== chat.id));
    setHistory((previous) => previous?.id === chat.id
      ? { ...previous, viewOnly: true, ...(action === "delete" ? { items: [], cursor: null } : {}) }
      : previous);
  }, "Conversation action failed");

  const projectWorkspaces = workspaces.filter((workspace) => isProjectWorkspace(workspace, context));
  return { context, chats, cursor, busy, error, archived, setArchived, history, clearHistory: () => setHistory(null), loadOlder, manage,
    projectWorkspaces, load, startChat, chooseFolder, selectChat };
}
