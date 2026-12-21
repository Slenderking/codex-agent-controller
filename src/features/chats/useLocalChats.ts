import { useCallback, useEffect, useRef, useState } from "react";
import type { WorkspaceInfo } from "@/types";
import { subscribeAppServerEvents, subscribeControllerContext } from "@services/events";
import { getLocalChatContext, listThreads, pickWorkspacePath, type LocalChatContext } from "@services/tauri";
import { normalizeRootPath } from "@threads/utils/threadNormalize";
import { readChatPage, type LocalChat } from "./chatCatalog";

type Options = {
  open: boolean;
  workspaces: WorkspaceInfo[];
  addWorkspace: (path: string, options: { activate: boolean }) => Promise<WorkspaceInfo | null>;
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
  const generation = useRef(0);
  const opening = useRef(false);
  const pendingWorkspaces = useRef(new Map<string, Promise<WorkspaceInfo>>());
  const workspacesRef = useRef(workspaces);
  workspacesRef.current = workspaces;
  const invalidate = useCallback(() => { generation.current++; }, []);

  const ensureWorkspace = useCallback(async (path: string, workspaceId?: string) => {
    const key = normalizeRootPath(path);
    const pending = pendingWorkspaces.current.get(key);
    if (pending) return pending;
    const known = workspacesRef.current.find((entry) => workspaceId
      ? entry.id === workspaceId
      : normalizeRootPath(entry.path) === key);
    const request = (async () => {
      const workspace = known ?? await addWorkspace(path, { activate: false });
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
      const anchor = workspacesRef.current.find((entry) => entry.connected)
        ?? workspacesRef.current[0];
      // A fresh install can list existing Codex threads before any project is added.
      const workspace = await ensureWorkspace(anchor?.path || local.scratch, anchor?.id);
      let next = page;
      const seen = new Set<string | null>();
      do {
        seen.add(next);
        const response = await listThreads(workspace.id, next, 100, "updated_at", true);
        if (request !== generation.current) return;
        const data = readChatPage(response as Record<string, unknown>);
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
  }, [ensureWorkspace]);

  useEffect(() => {
    if (!open) return;
    const reload = () => {
      setChats([]);
      setCursor(null);
      void load();
    };
    reload();
    const stopAccount = subscribeAppServerEvents(({ message }) => {
      if (message.method === "account/updated" || message.method === "account/login/completed") reload();
      const params = message.params as Record<string, unknown> | undefined;
      const thread = params?.thread;
      if (message.method === "thread/started" && thread) {
        const [chat] = readChatPage({ data: [thread] }).chats;
        if (chat) setChats((prior) => prior.some((entry) => entry.id === chat.id) ? prior : [chat, ...prior]);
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
  }, [invalidate, load, open]);

  const navigate = async (action: () => Promise<void>) => {
    if (opening.current) return;
    opening.current = true;
    setError("");
    try {
      await action();
    } catch (failure) {
      setError(String(failure));
    } finally {
      opening.current = false;
    }
  };
  const startChat = (path?: string) => navigate(async () => {
    const scratch = context?.scratch ?? (await getLocalChatContext()).scratch;
    await newDraft(await ensureWorkspace(path || scratch));
  });
  const chooseFolder = () => navigate(async () => {
    const path = await pickWorkspacePath();
    if (path) await newDraft(await ensureWorkspace(path));
  });
  const selectChat = (chat: LocalChat) => navigate(async () => {
    const scratch = context?.scratch ?? (await getLocalChatContext()).scratch;
    const workspace = await ensureWorkspace(chat.cwd || scratch, chat.controllerWorkspaceId);
    openThread(chat.id, workspace.id);
  });

  return { context, chats, cursor, busy, error, load, startChat, chooseFolder, selectChat };
}
