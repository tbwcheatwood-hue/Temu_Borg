// Repo-memory client: workspace memories, the file ledger and the AGENTS.md digest.
// Wire shapes mirror `daemon/src/store.rs` (`MemoryRecord`) and
// `daemon/src/repo_memory/mod.rs` (`SyncStatus`, `SyncReport`).

import { request } from "./api";

// Formatting helpers live in a bundler-free module so `npm test` can run them
// under plain Node. Re-exported here so components have one import site.
export {
  isLockdownError,
  relativeSyncTime,
  syncStateLabel,
  syncStateTone,
} from "./memorySyncHelpers";

export type MemoryKind = "pinned" | "procedural" | "semantic" | "episodic";
export type MemorySyncState = "synced" | "dirty" | "conflict" | "locked" | "uninitialized";
export type SyncDirection = "export" | "import" | "both";

export interface MemoryRecord {
  id: string;
  workspace: string;
  kind: MemoryKind;
  title: string;
  body: string;
  tags: string[];
  pinned: boolean;
  content_hash: string;
  last_synced_hash: string | null;
  last_synced_at: number | null;
  sync_source: string;
  created_at: number;
  updated_at: number;
}

export interface MemoryList {
  memories: MemoryRecord[];
  total: number;
  workspace: string;
}

export interface SyncStatus {
  state: MemorySyncState;
  last_synced_at: number | null;
  pending_exports: number;
  conflict_count: number;
  agents_md_enabled: boolean;
  auto_sync_enabled: boolean;
  ledger_path: string;
  agents_md_path: string;
}

export interface SyncReport {
  exported: number;
  imported: number;
  updated: number;
  deleted: number;
  conflicts: number;
  state: MemorySyncState | null;
  ledger_path: string | null;
  agents_md_path: string | null;
  skipped: boolean;
  reason: string | null;
}

export interface MemoryDraft {
  workspace: string;
  kind: MemoryKind;
  title: string;
  body: string;
  tags?: string[];
  pinned?: boolean;
}

function json(body: unknown): RequestInit {
  return {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
  };
}

export async function listMemories(
  workspace: string,
  options: { limit?: number; offset?: number; query?: string } = {},
): Promise<MemoryList> {
  const params = new URLSearchParams({ workspace });
  if (options.limit !== undefined) params.set("limit", String(options.limit));
  if (options.offset !== undefined) params.set("offset", String(options.offset));
  if (options.query) params.set("q", options.query);
  const body = await (await request(`/api/memories?${params.toString()}`, {}, "admin")).json();
  return body as MemoryList;
}

export async function createMemory(draft: MemoryDraft): Promise<MemoryRecord> {
  const body = await (await request("/api/memories", json(draft), "admin")).json();
  return (body as { memory: MemoryRecord }).memory;
}

export async function updateMemory(
  id: string,
  patch: Partial<Omit<MemoryDraft, "workspace">>,
): Promise<MemoryRecord> {
  const body = await (
    await request(
      `/api/memories/${encodeURIComponent(id)}`,
      { method: "PATCH", headers: { "Content-Type": "application/json" }, body: JSON.stringify(patch) },
      "admin",
    )
  ).json();
  return (body as { memory: MemoryRecord }).memory;
}

export async function deleteMemory(id: string): Promise<{ deleted: boolean }> {
  const body = await (
    await request(`/api/memories/${encodeURIComponent(id)}`, { method: "DELETE" }, "admin")
  ).json();
  return body as { deleted: boolean };
}

export async function memorySyncStatus(workspace: string): Promise<SyncStatus> {
  const params = new URLSearchParams({ workspace });
  const body = await (
    await request(`/api/memories/sync/status?${params.toString()}`, {}, "admin")
  ).json();
  return body as SyncStatus;
}

export async function syncMemories(input: {
  workspace: string;
  direction: SyncDirection;
  include_agents_md?: boolean;
}): Promise<SyncReport> {
  const body = await (await request("/api/memories/sync", json(input), "admin")).json();
  return body as SyncReport;
}

export async function setMemorySyncConfig(
  workspace: string,
  patch: { auto_sync_enabled?: boolean; agents_md_enabled?: boolean },
): Promise<SyncStatus> {
  const body = await (
    await request(
      "/api/memories/sync/config",
      {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ workspace, ...patch }),
      },
      "admin",
    )
  ).json();
  return body as SyncStatus;
}

