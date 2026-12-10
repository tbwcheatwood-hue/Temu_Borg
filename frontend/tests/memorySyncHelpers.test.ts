// Repo-memory sync helpers: state labels, relative times, pill tones and the
// lockdown check. Pure functions only, no DOM and no network.
import test from "node:test";
import assert from "node:assert/strict";
import {
  isLockdownError,
  memoryErrorMessage,
  MEMORY_SYNC_STATES,
  relativeSyncTime,
  syncStateLabel,
  syncStateTone,
} from "../src/lib/memorySyncHelpers.ts";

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

test("memoryErrorMessage says lockdown instead of the raw status text", () => {
  const locked = Object.assign(new Error("HTTP 423"), { status: 423 });
  assert.match(memoryErrorMessage(locked), /Read-only lockdown is on/);
  assert.equal(memoryErrorMessage(new Error("disk full")), "disk full");
  assert.equal(memoryErrorMessage("odd"), "odd");
});
