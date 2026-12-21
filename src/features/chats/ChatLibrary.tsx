import { useMemo, useState } from "react";
import { Archive, Folder, FolderOpen, MessageSquarePlus, RefreshCw } from "lucide-react";
import { Menu } from "@tauri-apps/api/menu";
import { LogicalPosition } from "@tauri-apps/api/dpi";
import { getCurrentWindow } from "@tauri-apps/api/window";
import type { WorkspaceInfo } from "@/types";
import { groupChats, type LocalChat } from "./chatCatalog";
import type { useLocalChats } from "./useLocalChats";
import "./chats.css";

type Props = {
  library: ReturnType<typeof useLocalChats>;
  workspaces: WorkspaceInfo[];
  activeThreadId: string | null;
};

export function ChatLibrary({ library, workspaces, activeThreadId }: Props) {
  const [query, setQuery] = useState("");
  const grouped = useMemo(() => library.context
    ? groupChats(library.context, workspaces, library.chats)
    : null, [library.context, library.chats, workspaces]);
  const search = query.trim().toLowerCase();
  const matches = (chat: LocalChat) => !search || chat.title.toLowerCase().includes(search);
  const [collapsed, setCollapsed] = useState<Set<string>>(new Set());
  const row = (chat: LocalChat) => (
    <button type="button" className="chat-library-thread" key={chat.id}
      aria-current={activeThreadId === chat.id ? "page" : undefined}
      title={chat.title} onClick={() => void library.selectChat(chat)}
      onContextMenu={async (event) => {
        event.preventDefault();
        const position = new LogicalPosition(event.clientX, event.clientY);
        const menu = await Menu.new({ items: [
          library.archived
            ? { text: "Restore from archive", action: () => void library.manage(chat, "restore") }
            : { text: "Archive chat", action: () => void library.manage(chat, "archive") },
          { text: "Delete chat…", action: () => void library.manage(chat, "delete") },
        ] });
        await menu.popup(position, getCurrentWindow());
      }}>
      {chat.title}
    </button>
  );
  return <section className="chat-library" aria-label="Chat library">
    <div className="chat-library-actions">
      <button type="button" className="ghost" onClick={() => void library.startChat()}><MessageSquarePlus aria-hidden size={15} /> New chat</button>
      <button type="button" className="ghost" title="New chat in a folder" aria-label="New chat in a folder"
        onClick={() => void library.chooseFolder()}><FolderOpen aria-hidden size={15} /></button>
      <button type="button" className="ghost" title="Refresh local chats" aria-label="Refresh local chats"
        onClick={() => void library.load()} disabled={library.busy}><RefreshCw aria-hidden size={15} /></button>
      <button type="button" className="ghost" title="Archived chats" aria-label="Archived chats"
        aria-pressed={library.archived} onClick={() => library.setArchived(!library.archived)}><Archive aria-hidden size={15} /></button>
    </div>
    <input type="search" aria-label="Search loaded chats" placeholder="Search chats" value={query} onChange={(event) => setQuery(event.target.value)} />
    {library.error && <p role="alert" className="chat-library-error">{library.error}</p>}
    {library.busy && <p role="status">Loading local chats…</p>}
    {!library.archived && grouped && <div className="chat-library-section-label">Projects</div>}
    {!library.archived && grouped?.projects.map((project) => {
      const chats = project.name.toLowerCase().includes(search) ? project.chats : project.chats.filter(matches);
      if (search && !chats.length && !project.name.toLowerCase().includes(search)) return null;
      return <section key={project.id} className="chat-library-group">
        <div className="chat-library-group-heading">
          <button type="button" className="chat-library-folder" title={project.name}
            aria-expanded={!collapsed.has(project.id)} onClick={() => setCollapsed((previous) => {
              const next = new Set(previous);
              if (!next.delete(project.id)) next.add(project.id);
              return next;
            })}><Folder aria-hidden size={15} /><span>{project.name}</span></button>
          {project.roots.length === 1 ? <button type="button" className="ghost"
            aria-label={`New chat in ${project.name}`} onClick={() => void library.startChat(project.roots[0])}>+</button>
            : <select aria-label={`Choose a folder in ${project.name}`} value=""
              onChange={(event) => { if (event.target.value) void library.startChat(event.target.value); }}>
              <option value="">New chat…</option>
              {project.roots.map((root) => <option key={root} value={root}>{root}</option>)}
            </select>}
        </div>
        {(!collapsed.has(project.id) || search) && <div className="chat-library-project-chats">{chats.map(row)}</div>}
      </section>;
    })}
    {grouped && <section className="chat-library-group">
      <div className="chat-library-section-label">{library.archived ? "Archived chats" : "Recents"}</div>
      {library.chats.filter(matches).map(row)}
    </section>}
    {library.cursor && <button type="button" className="ghost" disabled={library.busy}
      onClick={() => void library.load(library.cursor)}>Load older chats</button>}
  </section>;
}
