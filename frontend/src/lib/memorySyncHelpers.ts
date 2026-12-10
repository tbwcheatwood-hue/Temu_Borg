// Pure repo-memory helpers for the console.
//
// This module has no runtime imports on purpose: `npm test` runs the sources
// under plain Node, where `src/lib/api.ts` cannot load (it reads
// `import.meta.env`). Keeping the formatting helpers here lets them be unit
// tested without a bundler.
import type { MemorySyncState } from "./memoryApi";

export const MEMORY_SYNC_STATES: MemorySyncState[] = [
  "synced",
  "dirty",
  "conflict",
  "locked",
  "uninitialized",
];

export function syncStateLabel(state: MemorySyncState): string {
  switch (state) {
    case "synced":
      return "Synced";
    case "dirty":
      return "Dirty";
    case "conflict":
      return "Conflict";
    case "locked":
      return "Locked";
    default:
      return "Not synced";
  }
}

/// "just now", "3m ago", "2h ago", "4d ago", "never". `now` is injectable.
export function relativeSyncTime(ms: number | null, now: number = Date.now()): string {
  if (!ms || ms <= 0) return "never";
  const delta = Math.max(0, now - ms);
  const minutes = Math.floor(delta / 60_000);
  if (minutes < 1) return "just now";
  if (minutes < 60) return `${minutes}m ago`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours}h ago`;
  return `${Math.floor(hours / 24)}d ago`;
}

/// Tailwind classes for the sync pill, built from palette tokens.
export function syncStateTone(state: MemorySyncState): string {
  switch (state) {
    case "synced":
      return "pill text-success border-success/40 bg-success/10";
    case "dirty":
      return "pill text-warning border-warning/40 bg-warning/10";
    case "conflict":
      return "pill text-destructive border-destructive/40 bg-destructive/10";
    case "locked":
      return "pill text-muted border-border-strong bg-recessed";
    default:
      return "pill text-muted border-border bg-panel";
  }
}

/// True when a failed call was refused by the read-only MCP lockdown.
/// Checks the shape of `ApiError` (`status`) instead of importing it.
export function isLockdownError(err: unknown): boolean {
  if (!err || typeof err !== "object") return false;
  const status = (err as { status?: unknown }).status;
  return status === 423 || status === 403;
}

/// One-line message for a failed memory call.
export function memoryErrorMessage(err: unknown): string {
  if (isLockdownError(err)) return "Read-only lockdown is on. Memory files cannot be written.";
  if (err instanceof Error) return err.message;
  return String(err);
}
