// Conversations live in localStorage under `lm-swarm.conversations`.
// The value is JSON: { version: 1, activeId, conversations[] }.
// Each conversation has id, title, titleEdited, pinned, createdAt, updatedAt,
// messages (role, content, and small data-URL images), and meta
// (model, backend, protocol, runMode, tools).
// Clearing every saved chat: remove the `lm-swarm.conversations` key,
// or use "clear all" at the bottom of the chats pane. See docs/CONVERSATIONS.md.

import { useCallback, useEffect, useRef, useState } from "react";
import type { ChatMessage, RunMode } from "./api";

export const CONVERSATION_KEY = "lm-swarm.conversations";

export interface ConversationMeta {
  model: string;
  backend: "swarm" | "ollama" | "openai";
  protocol: "auto" | "native" | "assisted";
  runMode: RunMode;
  tools: boolean;
}

export interface Conversation {
  id: string;
  title: string;
  titleEdited: boolean;
  pinned: boolean;
  createdAt: number;
  updatedAt: number;
  messages: ChatMessage[];
  meta?: ConversationMeta;
}

interface Store {
  version: 1;
  activeId: string;
  conversations: Conversation[];
}

function blank(id = crypto.randomUUID()): Conversation {
  const now = Date.now();
  return {
    id,
    title: "New chat",
    titleEdited: false,
    pinned: false,
    createdAt: now,
    updatedAt: now,
    messages: [],
  };
}

function emptyStore(): Store {
  const first = blank();
  return { version: 1, activeId: first.id, conversations: [first] };
}

function asMessages(value: unknown): ChatMessage[] {
  if (!Array.isArray(value)) return [];
  return value.flatMap((item) => {
    if (!item || typeof item !== "object") return [];
    const row = item as ChatMessage;
    if (typeof row.role !== "string" || typeof row.content !== "string") return [];
    const images = Array.isArray(row.images) ? row.images.filter((src) => typeof src === "string") : undefined;
    const thinkingDurationMs =
      typeof row.thinkingDurationMs === "number" && Number.isFinite(row.thinkingDurationMs)
        ? row.thinkingDurationMs
        : undefined;
    const attachments = Array.isArray(row.attachments) ? row.attachments : undefined;
    const diffDecisions =
      row.diffDecisions && typeof row.diffDecisions === "object" ? row.diffDecisions : undefined;
    const telemetry =
      row.telemetry && typeof row.telemetry === "object" ? row.telemetry : undefined;
    const toolCards = Array.isArray(row.toolCards) ? row.toolCards : undefined;
    return [
      {
        role: row.role,
        content: row.content,
        images: images?.length ? images : undefined,
        ...(thinkingDurationMs !== undefined ? { thinkingDurationMs } : {}),
        ...(attachments?.length ? { attachments } : {}),
        ...(diffDecisions ? { diffDecisions } : {}),
        ...(telemetry ? { telemetry } : {}),
        ...(toolCards?.length ? { toolCards } : {}),
      },
    ];
  });
}

function asConversation(value: unknown): Conversation | null {
  if (!value || typeof value !== "object") return null;
  const row = value as Partial<Conversation>;
  if (typeof row.id !== "string" || !row.id) return null;
  const now = Date.now();
  return {
    id: row.id,
    title: typeof row.title === "string" && row.title.trim() ? row.title : "New chat",
    titleEdited: row.titleEdited === true,
    pinned: row.pinned === true,
    createdAt: typeof row.createdAt === "number" ? row.createdAt : now,
    updatedAt: typeof row.updatedAt === "number" ? row.updatedAt : now,
    messages: asMessages(row.messages),
    meta: row.meta && typeof row.meta === "object" ? (row.meta as ConversationMeta) : undefined,
  };
}

export function readStore(): Store {
  try {
    const raw = localStorage.getItem(CONVERSATION_KEY);
    if (!raw) return emptyStore();
    const parsed = JSON.parse(raw) as Partial<Store>;
    const conversations = Array.isArray(parsed.conversations)
      ? parsed.conversations.flatMap((item) => {
          const row = asConversation(item);
          return row ? [row] : [];
        })
      : [];
    if (conversations.length === 0) return emptyStore();
    const activeId = conversations.some((item) => item.id === parsed.activeId) ? (parsed.activeId as string) : conversations[0].id;
    return { version: 1, activeId, conversations };
  } catch {
    return emptyStore();
  }
}

function forDisk(store: Store): Store {
  return {
    ...store,
    conversations: store.conversations.map((conversation) => ({
      ...conversation,
      messages: conversation.messages.map((message) => {
        const images = message.images?.filter((src) => src.startsWith("data:") && src.length <= 120_000).slice(0, 4);
        const base: ChatMessage = { role: message.role, content: message.content };
        if (images?.length) base.images = images;
        if (message.thinkingDurationMs !== undefined) base.thinkingDurationMs = message.thinkingDurationMs;
        if (message.attachments?.length) base.attachments = message.attachments;
        if (message.diffDecisions && Object.keys(message.diffDecisions).length > 0) {
          base.diffDecisions = message.diffDecisions;
        }
        if (message.telemetry) base.telemetry = message.telemetry;
        if (message.toolCards?.length) base.toolCards = message.toolCards;
        return base;
      }),
    })),
  };
}

export function writeStore(store: Store) {
  const save = (value: Store) => localStorage.setItem(CONVERSATION_KEY, JSON.stringify(value));
  try {
    save(forDisk(store));
  } catch {
    try {
      save({
        ...store,
        conversations: store.conversations.map((conversation) => ({
          ...conversation,
          messages: conversation.messages.map((message) => ({ role: message.role, content: message.content })),
        })),
      });
    } catch {
      // A full localStorage quota must not interrupt the chat that just finished.
    }
  }
}

export function titleFromMessages(messages: ChatMessage[]): string {
  const first = messages.find((message) => message.role === "user")?.content.replace(/\s+/g, " ").trim() ?? "";
  if (!first) return "New chat";
  return first.length > 40 ? first.slice(0, 40).trimEnd() : first;
}

export function orderedConversations(conversations: Conversation[]): Conversation[] {
  return [...conversations].sort((a, b) => {
    if (a.pinned !== b.pinned) return a.pinned ? -1 : 1;
    return b.updatedAt - a.updatedAt;
  });
}

export function relativeTime(timestamp: number, now = Date.now()): string {
  const seconds = Math.max(0, Math.round((now - timestamp) / 1000));
  if (seconds < 45) return "just now";
  const minutes = Math.round(seconds / 60);
  if (minutes < 60) return `${minutes}m`;
  const hours = Math.round(minutes / 60);
  if (hours < 24) return `${hours}h`;
  const days = Math.round(hours / 24);
  if (days < 14) return `${days}d`;
  return new Date(timestamp).toLocaleDateString();
}

export function conversationMarkdown(conversation: Conversation): string {
  const lines = [`# ${conversation.title}`, ""];
  for (const message of conversation.messages) {
    lines.push(`## ${message.role}`, "", message.content, "");
  }
  return lines.join("\n");
}

export function downloadText(filename: string, text: string, type: string) {
  const url = URL.createObjectURL(new Blob([text], { type }));
  const link = document.createElement("a");
  link.href = url;
  link.download = filename;
  link.click();
  URL.revokeObjectURL(url);
}

function sameMeta(a: ConversationMeta | undefined, b: ConversationMeta): boolean {
  return !!a && a.model === b.model && a.backend === b.backend && a.protocol === b.protocol && a.runMode === b.runMode && a.tools === b.tools;
}

export function useConversations() {
  const [store, setStore] = useState<Store>(readStore);
  const storeRef = useRef(store);
  storeRef.current = store;

  useEffect(() => {
    writeStore(store);
  }, [store]);

  const replace = useCallback((recipe: (prev: Store) => Store) => {
    setStore((prev) => {
      const next = recipe(prev);
      storeRef.current = next;
      return next;
    });
  }, []);

  const startNew = useCallback((): string => {
    const current = storeRef.current;
    const active = current.conversations.find((item) => item.id === current.activeId);
    if (active && active.messages.length === 0) return active.id;
    const id = crypto.randomUUID();
    replace((prev) => {
      const again = prev.conversations.find((item) => item.id === prev.activeId);
      if (again && again.messages.length === 0) return prev;
      return { ...prev, activeId: id, conversations: [blank(id), ...prev.conversations] };
    });
    return id;
  }, [replace]);

  const select = useCallback(
    (id: string) => {
      replace((prev) => (prev.conversations.some((item) => item.id === id) ? { ...prev, activeId: id } : prev));
    },
    [replace],
  );

  const writeMessages = useCallback(
    (id: string, messages: ChatMessage[], meta: ConversationMeta) => {
      replace((prev) => ({
        ...prev,
        conversations: prev.conversations.map((item) => {
          if (item.id !== id) return item;
          return {
            ...item,
            messages,
            meta,
            title: item.titleEdited ? item.title : titleFromMessages(messages),
            updatedAt: Date.now(),
          };
        }),
      }));
    },
    [replace],
  );

  const setMeta = useCallback(
    (id: string, meta: ConversationMeta) => {
      replace((prev) => {
        let changed = false;
        const conversations = prev.conversations.map((item) => {
          if (item.id !== id || sameMeta(item.meta, meta)) return item;
          changed = true;
          return { ...item, meta };
        });
        return changed ? { ...prev, conversations } : prev;
      });
    },
    [replace],
  );

  const rename = useCallback(
    (id: string, title: string) => {
      const next = title.replace(/\s+/g, " ").trim();
      if (!next) return;
      replace((prev) => ({
        ...prev,
        conversations: prev.conversations.map((item) =>
          item.id === id ? { ...item, title: next, titleEdited: true, updatedAt: Date.now() } : item,
        ),
      }));
    },
    [replace],
  );

  const togglePin = useCallback(
    (id: string) => {
      replace((prev) => ({
        ...prev,
        conversations: prev.conversations.map((item) => (item.id === id ? { ...item, pinned: !item.pinned } : item)),
      }));
    },
    [replace],
  );

  const remove = useCallback(
    (id: string) => {
      replace((prev) => {
        const conversations = prev.conversations.filter((item) => item.id !== id);
        if (conversations.length === 0) {
          const next = blank();
          return { version: 1, activeId: next.id, conversations: [next] };
        }
        const activeId = prev.activeId === id ? orderedConversations(conversations)[0].id : prev.activeId;
        return { ...prev, activeId, conversations };
      });
    },
    [replace],
  );

  const clearAll = useCallback(() => {
    const next = emptyStore();
    storeRef.current = next;
    setStore(next);
  }, []);

  const active = store.conversations.find((item) => item.id === store.activeId) ?? store.conversations[0];

  return {
    conversations: orderedConversations(store.conversations),
    active,
    startNew,
    select,
    writeMessages,
    setMeta,
    rename,
    togglePin,
    remove,
    clearAll,
  };
}
