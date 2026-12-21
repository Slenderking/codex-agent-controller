import { useMemo, useState } from "react";
import { FolderOpen, MessageSquarePlus, RefreshCw } from "lucide-react";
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
  const row = (chat: LocalChat) => (
    <button type="button" className="chat-library-thread" key={chat.id}
      aria-current={activeThreadId === chat.id ? "page" : undefined}
      title={chat.title} onClick={() => void library.selectChat(chat)}>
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
    </div>
    <input type="search" aria-label="Search loaded chats" placeholder="Search chats" value={query} onChange={(event) => setQuery(event.target.value)} />
    {library.error && <p role="alert" className="chat-library-error">{library.error}</p>}
    {library.busy && <p role="status">Loading local chats…</p>}
    {grouped?.projects.map((project) => {
      const chats = project.name.toLowerCase().includes(search) ? project.chats : project.chats.filter(matches);
      if (search && !chats.length && !project.name.toLowerCase().includes(search)) return null;
      return <section key={project.id} className="chat-library-group">
        <div className="chat-library-group-heading">
          <strong title={project.name}>{project.name}</strong>
          {project.roots.length === 1 ? <button type="button" className="ghost"
            aria-label={`New chat in ${project.name}`} onClick={() => void library.startChat(project.roots[0])}>+</button>
            : <select aria-label={`Choose a folder in ${project.name}`} value=""
              onChange={(event) => { if (event.target.value) void library.startChat(event.target.value); }}>
              <option value="">New chat…</option>
              {project.roots.map((root) => <option key={root} value={root}>{root}</option>)}
            </select>}
        </div>
        {chats.map(row)}
      </section>;
    })}
    {grouped && (grouped.unassigned.some(matches) || !search) && <section className="chat-library-group">
      <div className="chat-library-group-heading"><strong>Unassigned chats</strong></div>
      {grouped.unassigned.filter(matches).map(row)}
    </section>}
    {library.cursor && <button type="button" className="ghost" disabled={library.busy}
      onClick={() => void library.load(library.cursor)}>Load older chats</button>}
  </section>;
}
