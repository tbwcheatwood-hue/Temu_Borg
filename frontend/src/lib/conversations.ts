// Conversation persistence: SQLite (via daemon /api/conversations) is the
// primary store, with localStorage retained as an offline cache, first-run
// migration source, and reconnection sync queue.

import { useCallback, useEffect, useRef, useState } from "react";
import {
  ApiError,
  clearConversationsApi,
  compactConversationApi,
  deleteConversationApi,
  listConversationsApi,
  upsertConversationApi,
  type ChatMessage,
  type RunMode,
  type StoredConversationApi,
  type StoredMessageApi,
} from "./api";

export const CONVERSATION_KEY = "lm-swarm.conversations";
export const MIGRATED_KEY = "lm-swarm.conversations.migrated-v1";
export const SYNC_QUEUE_KEY = "lm-swarm.conversations.sync-queue";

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
  version?: number;
  compactionSummary?: string;
  compactedCount?: number;
}

interface Store {
  version: 1;
  activeId: string;
  conversations: Conversation[];
}

type SyncOp =
  | { op: "upsert"; id: string; queuedAt: number }
  | { op: "delete"; id: string; queuedAt: number }
  | { op: "clear"; queuedAt: number };

export type SyncStatus = "online" | "offline" | "syncing" | "conflict";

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
    version: 1,
    compactedCount: 0,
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
    const isCompactionSummary = row.isCompactionSummary === true ? true : undefined;
    const diagnosisRunId = typeof row.diagnosisRunId === "string" ? row.diagnosisRunId : undefined;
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
        ...(isCompactionSummary ? { isCompactionSummary } : {}),
        ...(diagnosisRunId ? { diagnosisRunId } : {}),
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
    version: typeof row.version === "number" ? row.version : undefined,
    compactionSummary: typeof row.compactionSummary === "string" ? row.compactionSummary : undefined,
    compactedCount: typeof row.compactedCount === "number" ? row.compactedCount : undefined,
  };
}

function fromApi(api: StoredConversationApi): Conversation {
  const messages: ChatMessage[] = (api.messages ?? []).map((m) => {
    const meta = (m.metadata ?? {}) as Record<string, unknown>;
    const thinkingDurationMs =
      typeof meta.thinkingDurationMs === "number" ? meta.thinkingDurationMs : undefined;
    const attachments = Array.isArray(meta.attachments)
      ? (meta.attachments as ChatMessage["attachments"])
      : undefined;
    const diffDecisions =
      meta.diffDecisions && typeof meta.diffDecisions === "object"
        ? (meta.diffDecisions as ChatMessage["diffDecisions"])
        : undefined;
    const telemetry =
      meta.telemetry && typeof meta.telemetry === "object"
        ? (meta.telemetry as ChatMessage["telemetry"])
        : undefined;
    const toolCards = Array.isArray(meta.toolCards)
      ? (meta.toolCards as ChatMessage["toolCards"])
      : undefined;
    const isCompactionSummary = meta.compaction_summary === true ? true : undefined;
    const diagnosisRunId =
      typeof meta.diagnosisRunId === "string" ? meta.diagnosisRunId : undefined;
    return {
      role: m.role,
      content: m.content,
      ...(m.images?.length ? { images: m.images } : {}),
      ...(thinkingDurationMs !== undefined ? { thinkingDurationMs } : {}),
      ...(attachments?.length ? { attachments } : {}),
      ...(diffDecisions ? { diffDecisions } : {}),
      ...(telemetry ? { telemetry } : {}),
      ...(toolCards?.length ? { toolCards } : {}),
      ...(isCompactionSummary ? { isCompactionSummary } : {}),
      ...(diagnosisRunId ? { diagnosisRunId } : {}),
    };
  });
  return {
    id: api.id,
    title: api.title || "New chat",
    titleEdited: api.title_edited,
    pinned: api.pinned,
    createdAt: api.created_at,
    updatedAt: api.updated_at,
    messages,
    meta: api.meta && typeof api.meta === "object" ? (api.meta as ConversationMeta) : undefined,
    version: api.version,
    compactionSummary: api.compaction_summary ?? undefined,
    compactedCount: api.compacted_count,
  };
}

function toApi(conv: Conversation, expectedVersion?: number): Omit<StoredConversationApi, "version"> & {
  version?: number;
  expected_version?: number;
} {
  const messages: StoredMessageApi[] = conv.messages.map((msg) => {
    const metadata: Record<string, unknown> = {};
    if (msg.thinkingDurationMs !== undefined) metadata.thinkingDurationMs = msg.thinkingDurationMs;
    if (msg.attachments?.length) metadata.attachments = msg.attachments;
    if (msg.diffDecisions && Object.keys(msg.diffDecisions).length > 0) {
      metadata.diffDecisions = msg.diffDecisions;
    }
    if (msg.telemetry) metadata.telemetry = msg.telemetry;
    if (msg.toolCards?.length) metadata.toolCards = msg.toolCards;
    if (msg.isCompactionSummary) metadata.compaction_summary = true;
    if (msg.diagnosisRunId) metadata.diagnosisRunId = msg.diagnosisRunId;
    return {
      role: msg.role,
      content: msg.content,
      images: msg.images?.filter((src) => src.startsWith("data:") && src.length <= 120_000).slice(0, 4) ?? [],
      metadata: Object.keys(metadata).length > 0 ? metadata : null,
      created_at: conv.updatedAt,
    };
  });
  return {
    id: conv.id,
    title: conv.title,
    title_edited: conv.titleEdited,
    pinned: conv.pinned,
    meta: conv.meta ?? null,
    compaction_summary: conv.compactionSummary ?? null,
    compacted_count: conv.compactedCount ?? 0,
    version: conv.version ?? 1,
    ...(expectedVersion !== undefined ? { expected_version: expectedVersion } : {}),
    created_at: conv.createdAt,
    updated_at: conv.updatedAt,
    messages,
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
        if (message.isCompactionSummary) base.isCompactionSummary = true;
        if (message.diagnosisRunId) base.diagnosisRunId = message.diagnosisRunId;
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

function readSyncQueue(): SyncOp[] {
  try {
    const raw = localStorage.getItem(SYNC_QUEUE_KEY);
    if (!raw) return [];
    const parsed = JSON.parse(raw);
    return Array.isArray(parsed) ? parsed : [];
  } catch {
    return [];
  }
}

function writeSyncQueue(ops: SyncOp[]) {
  try {
    if (ops.length === 0) localStorage.removeItem(SYNC_QUEUE_KEY);
    else localStorage.setItem(SYNC_QUEUE_KEY, JSON.stringify(ops));
  } catch {
    // ignore storage quota failure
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

  const [syncStatus, setSyncStatus] = useState<SyncStatus>("offline");
  const [syncError, setSyncError] = useState<string>("");
  const [compactingId, setCompactingId] = useState<string | null>(null);
  const compactingRef = useRef<string | null>(null);
  const syncQueueRef = useRef<SyncOp[]>(readSyncQueue());
  const syncingRef = useRef(false);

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

  const enqueueSync = useCallback((op: SyncOp) => {
    const queue = syncQueueRef.current;
    let next: SyncOp[];
    if (op.op === "clear") {
      next = [op];
    } else {
      next = queue.filter((item) => !(item.op !== "clear" && item.id === op.id));
      next.push(op);
    }
    syncQueueRef.current = next;
    writeSyncQueue(next);
  }, []);

  const syncUpsert = useCallback(
    async (conv: Conversation): Promise<Conversation | null> => {
      try {
        const saved = await upsertConversationApi(toApi(conv, conv.version));
        const mapped = fromApi(saved);
        replace((prev) => ({
          ...prev,
          conversations: prev.conversations.map((item) => (item.id === mapped.id ? mapped : item)),
        }));
        setSyncStatus("online");
        setSyncError("");
        return mapped;
      } catch (e) {
        if (e instanceof ApiError && e.status === 409) {
          const currentApi = (e as ApiError & { current?: StoredConversationApi }).current;
          if (currentApi) {
            const serverConv = fromApi(currentApi);
            if (conv.updatedAt > serverConv.updatedAt) {
              // Local offline edit is newer: retry with server's current version
              const retried = await upsertConversationApi(toApi(conv, serverConv.version));
              const mapped = fromApi(retried);
              replace((prev) => ({
                ...prev,
                conversations: prev.conversations.map((item) => (item.id === mapped.id ? mapped : item)),
              }));
              setSyncStatus("online");
              setSyncError("");
              return mapped;
            }
            // Server is newer: adopt server version cleanly without duplicating
            replace((prev) => ({
              ...prev,
              conversations: prev.conversations.map((item) => (item.id === serverConv.id ? serverConv : item)),
            }));
            setSyncStatus("conflict");
            setSyncError("Resolved conversation conflict using newer server copy.");
            return serverConv;
          }
          setSyncStatus("conflict");
          setSyncError(e.message);
          return null;
        }
        setSyncStatus("offline");
        enqueueSync({ op: "upsert", id: conv.id, queuedAt: Date.now() });
        return null;
      }
    },
    [replace, enqueueSync],
  );

  const flushSyncQueue = useCallback(async () => {
    if (syncingRef.current) return;
    syncingRef.current = true;
    try {
      const pending = [...syncQueueRef.current];
      if (pending.length > 0) setSyncStatus("syncing");
      const remaining: SyncOp[] = [];
      for (const item of pending) {
        try {
          if (item.op === "clear") {
            await clearConversationsApi();
          } else if (item.op === "delete") {
            await deleteConversationApi(item.id);
          } else if (item.op === "upsert") {
            const target = storeRef.current.conversations.find((c) => c.id === item.id);
            if (target) {
              const ok = await syncUpsert(target);
              if (!ok && syncQueueRef.current.some((q) => q.op === "upsert" && q.id === item.id)) {
                remaining.push(item);
              }
            }
          }
        } catch {
          remaining.push(item);
        }
      }
      syncQueueRef.current = remaining;
      writeSyncQueue(remaining);

      // Initial load: migrate unmigrated localStorage chats & reconcile SQLite
      const serverList = await listConversationsApi();
      const serverMapped = serverList.map(fromApi);
      const serverIds = new Set(serverMapped.map((c) => c.id));

      const migratedAlready = localStorage.getItem(MIGRATED_KEY) === "done";
      if (!migratedAlready) {
        const localCandidates = storeRef.current.conversations.filter(
          (c) => (c.messages.length > 0 || c.titleEdited || c.pinned) && !serverIds.has(c.id),
        );
        let allOk = true;
        for (const conv of localCandidates) {
          try {
            const persisted = await upsertConversationApi(toApi(conv));
            if (!persisted || persisted.id !== conv.id || persisted.messages.length !== conv.messages.length) {
              allOk = false;
            } else {
              serverMapped.push(fromApi(persisted));
              serverIds.add(conv.id);
            }
          } catch {
            allOk = false;
          }
        }
        if (allOk) {
          localStorage.setItem(MIGRATED_KEY, "done");
        }
      }

      // Merge server list with any unsynced local conversations without duplicating
      const queuedDeleteIds = new Set(
        syncQueueRef.current.filter((q): q is Extract<SyncOp, { op: "delete" }> => q.op === "delete").map((q) => q.id),
      );
      const mergedMap = new Map<string, Conversation>();
      for (const s of serverMapped) {
        if (!queuedDeleteIds.has(s.id)) mergedMap.set(s.id, s);
      }
      for (const local of storeRef.current.conversations) {
        const queuedUpsert = syncQueueRef.current.some((q) => q.op === "upsert" && q.id === local.id);
        const existing = mergedMap.get(local.id);
        if (!existing) {
          if (queuedUpsert || local.messages.length === 0) {
            mergedMap.set(local.id, local);
          }
        } else if (queuedUpsert && local.updatedAt > existing.updatedAt) {
          mergedMap.set(local.id, local);
        }
      }

      const merged = Array.from(mergedMap.values());
      if (merged.length > 0) {
        replace((prev) => {
          const activeId = merged.some((c) => c.id === prev.activeId)
            ? prev.activeId
            : orderedConversations(merged)[0].id;
          return { version: 1, activeId, conversations: merged };
        });
      }
      if (syncQueueRef.current.length === 0) {
        setSyncStatus("online");
        setSyncError("");
      }
    } catch {
      setSyncStatus("offline");
    } finally {
      syncingRef.current = false;
    }
  }, [replace, syncUpsert]);

  useEffect(() => {
    void flushSyncQueue();
    const onOnline = () => void flushSyncQueue();
    window.addEventListener("online", onOnline);
    const timer = window.setInterval(() => {
      if (syncQueueRef.current.length > 0 || localStorage.getItem(MIGRATED_KEY) !== "done") {
        void flushSyncQueue();
      }
    }, 10_000);
    return () => {
      window.removeEventListener("online", onOnline);
      window.clearInterval(timer);
    };
  }, [flushSyncQueue]);

  const startNew = useCallback((): string => {
    const current = storeRef.current;
    const active = current.conversations.find((item) => item.id === current.activeId);
    if (active && active.messages.length === 0) return active.id;
    const id = crypto.randomUUID();
    const created = blank(id);
    replace((prev) => {
      const again = prev.conversations.find((item) => item.id === prev.activeId);
      if (again && again.messages.length === 0) return prev;
      return { ...prev, activeId: id, conversations: [created, ...prev.conversations] };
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
      let updatedConv: Conversation | null = null;
      replace((prev) => ({
        ...prev,
        conversations: prev.conversations.map((item) => {
          if (item.id !== id) return item;
          updatedConv = {
            ...item,
            messages,
            meta,
            title: item.titleEdited ? item.title : titleFromMessages(messages),
            updatedAt: Date.now(),
          };
          return updatedConv;
        }),
      }));
      if (updatedConv) {
        void syncUpsert(updatedConv);
      }
    },
    [replace, syncUpsert],
  );

  const setMeta = useCallback(
    (id: string, meta: ConversationMeta) => {
      let updatedConv: Conversation | null = null;
      replace((prev) => {
        let changed = false;
        const conversations = prev.conversations.map((item) => {
          if (item.id !== id || sameMeta(item.meta, meta)) return item;
          changed = true;
          updatedConv = { ...item, meta };
          return updatedConv;
        });
        return changed ? { ...prev, conversations } : prev;
      });
      if (updatedConv && (updatedConv as Conversation).messages.length > 0) {
        void syncUpsert(updatedConv);
      }
    },
    [replace, syncUpsert],
  );

  const rename = useCallback(
    (id: string, title: string) => {
      const next = title.replace(/\s+/g, " ").trim();
      if (!next) return;
      let updatedConv: Conversation | null = null;
      replace((prev) => ({
        ...prev,
        conversations: prev.conversations.map((item) => {
          if (item.id !== id) return item;
          updatedConv = { ...item, title: next, titleEdited: true, updatedAt: Date.now() };
          return updatedConv;
        }),
      }));
      if (updatedConv) void syncUpsert(updatedConv);
    },
    [replace, syncUpsert],
  );

  const togglePin = useCallback(
    (id: string) => {
      let updatedConv: Conversation | null = null;
      replace((prev) => ({
        ...prev,
        conversations: prev.conversations.map((item) => {
          if (item.id !== id) return item;
          updatedConv = { ...item, pinned: !item.pinned, updatedAt: Date.now() };
          return updatedConv;
        }),
      }));
      if (updatedConv) void syncUpsert(updatedConv);
    },
    [replace, syncUpsert],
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
      void deleteConversationApi(id).catch(() => {
        setSyncStatus("offline");
        enqueueSync({ op: "delete", id, queuedAt: Date.now() });
      });
    },
    [replace, enqueueSync],
  );

  const clearAll = useCallback(() => {
    const next = emptyStore();
    storeRef.current = next;
    setStore(next);
    void clearConversationsApi().catch(() => {
      setSyncStatus("offline");
      enqueueSync({ op: "clear", queuedAt: Date.now() });
    });
  }, [enqueueSync]);

  const compact = useCallback(
    async (id: string, model?: string, preserveRecent = 6): Promise<Conversation> => {
      if (compactingRef.current) {
        throw new Error("A compaction operation is already in progress.");
      }
      const target = storeRef.current.conversations.find((c) => c.id === id);
      if (!target) throw new Error("Conversation not found.");
      compactingRef.current = id;
      setCompactingId(id);
      try {
        // Ensure latest messages are persisted in SQLite before compacting
        const synced = await syncUpsert(target);
        const expectedVersion = synced?.version ?? target.version;
        const compactedApi = await compactConversationApi(id, {
          model,
          preserve_recent: preserveRecent,
          expected_version: expectedVersion,
        });
        const mapped = fromApi(compactedApi);
        replace((prev) => ({
          ...prev,
          conversations: prev.conversations.map((item) => (item.id === mapped.id ? mapped : item)),
        }));
        setSyncStatus("online");
        setSyncError("");
        return mapped;
      } finally {
        compactingRef.current = null;
        setCompactingId(null);
      }
    },
    [replace, syncUpsert],
  );

  const active = store.conversations.find((item) => item.id === store.activeId) ?? store.conversations[0];

  return {
    conversations: orderedConversations(store.conversations),
    active,
    syncStatus,
    syncError,
    compactingId,
    startNew,
    select,
    writeMessages,
    setMeta,
    rename,
    togglePin,
    remove,
    clearAll,
    compact,
  };
}
