import { useMemo, useState } from "react";
import {
  conversationMarkdown,
  downloadText,
  relativeTime,
  type Conversation,
} from "../lib/conversations";

interface ConversationPaneProps {
  conversations: Conversation[];
  activeId: string;
  onNew: () => void;
  onSelect: (id: string) => void;
  onRename: (id: string, title: string) => void;
  onTogglePin: (id: string) => void;
  onDelete: (id: string) => void;
  onClearAll: () => void;
  onClose: () => void;
}

function fileSlug(title: string): string {
  const slug = title.replace(/[^\w.-]+/g, "-").replace(/-+/g, "-").replace(/^-|-$/g, "");
  return slug.slice(0, 40) || "chat";
}

function modelBadge(conversation: Conversation): string {
  const model = conversation.meta?.model;
  if (!model || model.startsWith("(auto")) return "";
  return model.length > 22 ? `${model.slice(0, 22)}…` : model;
}

export function ConversationPane({
  conversations,
  activeId,
  onNew,
  onSelect,
  onRename,
  onTogglePin,
  onDelete,
  onClearAll,
  onClose,
}: ConversationPaneProps) {
  const [query, setQuery] = useState("");
  const [editing, setEditing] = useState<{ id: string; title: string } | null>(null);
  const [pendingDelete, setPendingDelete] = useState<string | null>(null);
  const [confirmClear, setConfirmClear] = useState(false);
  const needle = query.trim().toLowerCase();
  const visible = useMemo(
    () =>
      conversations.filter((conversation) => {
        if (!needle) return true;
        if (conversation.title.toLowerCase().includes(needle)) return true;
        return conversation.messages.some((message) => message.content.toLowerCase().includes(needle));
      }),
    [conversations, needle],
  );

  const commitRename = () => {
    if (!editing) return;
    onRename(editing.id, editing.title);
    setEditing(null);
  };

  return (
    <section className="panel p-4 flex flex-col gap-3 max-h-[70vh] lg:max-h-[calc(100vh-6rem)] lg:sticky lg:top-6">
      <div className="flex items-center gap-2">
        <h2 className="text-xs uppercase tracking-wider text-muted">Chats</h2>
        <button type="button" onClick={onClose} className="btn ml-auto text-xs px-2 py-0.5 lg:hidden">
          close
        </button>
      </div>
      <button type="button" onClick={onNew} className="btn btn-primary px-2 py-1 text-xs">
        New chat
      </button>
      <input
        value={query}
        onChange={(event) => setQuery(event.target.value)}
        placeholder="Search chats"
        aria-label="Search chats"
        className="field px-2 py-1 text-xs"
      />
      <ul className="flex-1 overflow-y-auto space-y-2 min-h-0">
        {visible.map((conversation) => {
          const active = conversation.id === activeId;
          const badge = modelBadge(conversation);
          return (
            <li key={conversation.id} className={`card ${active ? "border-accent" : ""}`}>
              {editing?.id === conversation.id ? (
                <input
                  value={editing.title}
                  aria-label="Conversation title"
                  autoFocus
                  onChange={(event) => setEditing({ id: conversation.id, title: event.target.value })}
                  onBlur={commitRename}
                  onKeyDown={(event) => {
                    if (event.key === "Enter") {
                      event.preventDefault();
                      commitRename();
                    }
                    if (event.key === "Escape") setEditing(null);
                  }}
                  className="field w-full px-2 py-1 text-xs"
                />
              ) : (
                <button type="button" onClick={() => onSelect(conversation.id)} className="block w-full text-left">
                  <span className="block truncate text-xs" title={conversation.title}>
                    {conversation.title}
                  </span>
                </button>
              )}
              <div className="mt-1 flex items-center gap-1 text-[11px] text-muted">
                <span>{relativeTime(conversation.updatedAt)}{conversation.pinned ? " · pinned" : ""}</span>
                {badge ? (
                  <span className="pill px-1.5 py-0 truncate max-w-[9rem]" title={conversation.meta?.model}>
                    {badge}
                  </span>
                ) : null}
              </div>
              {pendingDelete === conversation.id ? (
                <div className="mt-2 flex gap-1">
                  <button type="button" onClick={() => onDelete(conversation.id)} className="btn px-2 py-0.5 text-[11px]">
                    delete
                  </button>
                  <button type="button" onClick={() => setPendingDelete(null)} className="btn px-2 py-0.5 text-[11px]">
                    cancel
                  </button>
                </div>
              ) : (
                <div className="mt-2 flex flex-wrap gap-1">
                  <button type="button" onClick={() => onTogglePin(conversation.id)} className="btn px-2 py-0.5 text-[11px]">
                    {conversation.pinned ? "unpin" : "pin"}
                  </button>
                  <button
                    type="button"
                    onClick={() => setEditing({ id: conversation.id, title: conversation.title })}
                    className="btn px-2 py-0.5 text-[11px]"
                  >
                    rename
                  </button>
                  <button
                    type="button"
                    onClick={() => downloadText(`${fileSlug(conversation.title)}.md`, conversationMarkdown(conversation), "text/markdown")}
                    className="btn px-2 py-0.5 text-[11px]"
                  >
                    md
                  </button>
                  <button
                    type="button"
                    onClick={() =>
                      downloadText(
                        `${fileSlug(conversation.title)}.json`,
                        JSON.stringify(conversation, null, 2),
                        "application/json",
                      )
                    }
                    className="btn px-2 py-0.5 text-[11px]"
                  >
                    json
                  </button>
                  <button type="button" onClick={() => setPendingDelete(conversation.id)} className="btn px-2 py-0.5 text-[11px]">
                    delete
                  </button>
                </div>
              )}
            </li>
          );
        })}
        {visible.length === 0 && <li className="text-[11px] text-muted">No matching chats.</li>}
      </ul>
      {confirmClear ? (
        <div className="flex gap-1">
          <button type="button" onClick={() => { onClearAll(); setConfirmClear(false); }} className="btn px-2 py-0.5 text-[11px]">
            clear all
          </button>
          <button type="button" onClick={() => setConfirmClear(false)} className="btn px-2 py-0.5 text-[11px]">
            cancel
          </button>
        </div>
      ) : (
        <button type="button" onClick={() => setConfirmClear(true)} className="text-[11px] text-muted text-left">
          clear all chats
        </button>
      )}
    </section>
  );
}
