// Repo-memory sync helpers: state labels, relative times, pill tones and the
// lockdown check. Pure functions only, no DOM and no network.
import test from "node:test";
import assert from "node:assert/strict";
import {
  describeSyncReport,
  isLockdownError,
  memoryErrorMessage,
  MEMORY_SYNC_STATES,
  pendingHint,
  relativeSyncTime,
  shouldApplyResult,
  syncStateLabel,
  syncStateTone,
  toggleFailureMessage,
} from "../src/lib/memorySyncHelpers.ts";
import type { SyncReport, SyncStatus } from "../src/lib/memoryApi.ts";

function report(patch: Partial<SyncReport> = {}): SyncReport {
  return {
    exported: 0,
    imported: 0,
    updated: 0,
    deleted: 0,
    conflicts: 0,
    state: "synced",
    ledger_path: "/w/.temu-borg/memory.md",
    agents_md_path: "/w/AGENTS.md",
    skipped: false,
    reason: null,
    ...patch,
  };
}

function status(patch: Partial<SyncStatus> = {}): SyncStatus {
  return {
    state: "dirty",
    last_synced_at: null,
    pending_exports: 0,
    conflict_count: 0,
    agents_md_enabled: true,
    auto_sync_enabled: true,
    ledger_path: "/w/.temu-borg/memory.md",
    agents_md_path: "/w/AGENTS.md",
    ...patch,
  };
}

test("syncStateLabel covers every state", () => {
  assert.equal(syncStateLabel("synced"), "Synced");
  assert.equal(syncStateLabel("dirty"), "Dirty");
  assert.equal(syncStateLabel("conflict"), "Conflict");
  assert.equal(syncStateLabel("locked"), "Locked");
  assert.equal(syncStateLabel("uninitialized"), "Not synced");
  assert.deepEqual(MEMORY_SYNC_STATES.slice().sort(), [
    "conflict",
    "dirty",
    "locked",
    "synced",
    "uninitialized",
  ]);
});

test("relativeSyncTime handles never, seconds, minutes, hours and days", () => {
  const now = 1_700_000_000_000;
  assert.equal(relativeSyncTime(null, now), "never");
  assert.equal(relativeSyncTime(0, now), "never");
  assert.equal(relativeSyncTime(-5, now), "never");
  assert.equal(relativeSyncTime(now - 30_000, now), "just now");
  assert.equal(relativeSyncTime(now - 3 * 60_000, now), "3m ago");
  assert.equal(relativeSyncTime(now - 2 * 3_600_000, now), "2h ago");
  assert.equal(relativeSyncTime(now - 4 * 86_400_000, now), "4d ago");
  // A clock that ran backwards must not print a negative age.
  assert.equal(relativeSyncTime(now + 60_000, now), "just now");
});

test("syncStateTone returns pill classes for every state", () => {
  for (const state of MEMORY_SYNC_STATES) {
    const tone = syncStateTone(state);
    assert.match(tone, /\bpill\b/);
    assert.ok(tone.length > "pill".length);
  }
  assert.notEqual(syncStateTone("conflict"), syncStateTone("synced"));
  assert.notEqual(syncStateTone("locked"), syncStateTone("dirty"));
});

test("isLockdownError reads the ApiError status, not the message", () => {
  const locked = Object.assign(new Error("read-only"), { status: 423 });
  const forbidden = Object.assign(new Error("forbidden"), { status: 403 });
  const server = Object.assign(new Error("boom"), { status: 500 });
  assert.equal(isLockdownError(locked), true);
  assert.equal(isLockdownError(forbidden), true);
  assert.equal(isLockdownError(server), false);
  assert.equal(isLockdownError(new Error("plain")), false);
  assert.equal(isLockdownError(null), false);
  assert.equal(isLockdownError("423"), false);
});

test("shouldApplyResult drops results from another workspace or an older request", () => {
  assert.equal(shouldApplyResult("/a", "/a", 3, 3), true);
  // The operator switched workspace while the call was in flight.
  assert.equal(shouldApplyResult("/a", "/b", 3, 3), false);
  // A newer request for the same workspace already started.
  assert.equal(shouldApplyResult("/a", "/a", 2, 3), false);
  assert.equal(shouldApplyResult(null, "/a", 3, 3), false);
  assert.equal(shouldApplyResult("/a", null, 3, 3), false);
});

test("describeSyncReport separates clean, conflict, lockdown and partial runs", () => {
  const clean = describeSyncReport(report({ exported: 2, imported: 1, updated: 1 }));
  assert.equal(clean.tone, "ok");
  assert.match(clean.message, /2 exported/);

  const conflict = describeSyncReport(report({ exported: 1, conflicts: 1 }));
  assert.equal(conflict.tone, "warn");
  assert.match(conflict.message, /conflict\(s\) kept/);
  assert.doesNotMatch(conflict.message, /synced/i);

  const locked = describeSyncReport(
    report({ skipped: true, reason: "read-only MCP lockdown is engaged (423)" }),
  );
  assert.equal(locked.tone, "warn");
  assert.match(locked.message, /nothing written/);
  assert.match(locked.message, /lockdown/);

  const partial = describeSyncReport(
    report({ exported: 3, reason: "ledger written; AGENTS.md skipped: permission denied" }),
  );
  assert.equal(partial.tone, "warn");
  assert.match(partial.message, /3 exported/);
  assert.match(partial.message, /AGENTS\.md skipped/);
  assert.doesNotMatch(partial.message, /synced/i);
});

test("pendingHint names the waiting edits and stays quiet under lockdown", () => {
  assert.equal(pendingHint(null), null);
  assert.equal(pendingHint(status({ pending_exports: 0 })), null);
  assert.equal(pendingHint(status({ pending_exports: 1 })), "1 memory not yet in the ledger");
  assert.equal(pendingHint(status({ pending_exports: 4 })), "4 memories not yet in the ledger");
  assert.equal(pendingHint(status({ state: "locked", pending_exports: 2 })), null);
  assert.equal(pendingHint(status({ conflict_count: 1 })), null);
});

test("toggleFailureMessage always says the setting did not change", () => {
  const locked = Object.assign(new Error("HTTP 423"), { status: 423 });
  assert.match(toggleFailureMessage(locked), /lockdown/i);
  assert.match(toggleFailureMessage(locked), /unchanged/);
  assert.match(toggleFailureMessage(new Error("network down")), /network down/);
  assert.match(toggleFailureMessage(new Error("network down")), /unchanged/);
});

test("memoryErrorMessage says lockdown instead of the raw status text", () => {
  const locked = Object.assign(new Error("HTTP 423"), { status: 423 });
  assert.match(memoryErrorMessage(locked), /Read-only lockdown is on/);
  assert.equal(memoryErrorMessage(new Error("disk full")), "disk full");
  assert.equal(memoryErrorMessage("odd"), "odd");
});
