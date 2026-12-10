import assert from "node:assert/strict";
import test from "node:test";
import {
  mergeUpstreamStatus,
  summarizeUpstreams,
  transportLabel,
  truncateError,
  upstreamStateLabel,
  upstreamStateTone,
  upstreamToolBadge,
} from "../src/lib/upstreamHelpers.ts";
import type { McpUpstreamStatus } from "../src/lib/api.ts";

function status(name: string, state: McpUpstreamStatus["state"], toolCount = 1): McpUpstreamStatus {
  return {
    name,
    prefix: name.slice(0, 3),
    transport: "auto",
    active_transport: "streamable_http",
    url: `http://127.0.0.1:8765/${name}`,
    enabled: true,
    state,
    tool_count: toolCount,
    default_tier: "mutating",
    last_error: null,
    last_success_at: null,
    last_probe_at: null,
    consecutive_failures: 0,
  };
}

test("upstreamStateTone maps health states", () => {
  assert.equal(upstreamStateTone("healthy"), "success");
  assert.equal(upstreamStateTone("degraded"), "warning");
  assert.equal(upstreamStateTone("half_open"), "warning");
  assert.equal(upstreamStateTone("unavailable"), "destructive");
  assert.equal(upstreamStateTone("unknown"), "destructive");
});

test("upstreamStateLabel labels every state and falls back", () => {
  assert.equal(upstreamStateLabel("healthy"), "Healthy");
  assert.equal(upstreamStateLabel("degraded"), "Degraded");
  assert.equal(upstreamStateLabel("half_open"), "Probing");
  assert.equal(upstreamStateLabel("unavailable"), "Unavailable");
  assert.equal(upstreamStateLabel("nonsense"), "Unavailable");
});

test("transportLabel shows the negotiated transport", () => {
  assert.equal(transportLabel("auto", "streamable_http"), "auto -> streamable_http");
  assert.equal(transportLabel("sse", "sse"), "sse");
  assert.equal(transportLabel("auto", null), "auto");
  assert.equal(transportLabel("", null), "auto");
});

test("summarizeUpstreams counts states and tools", () => {
  const summary = summarizeUpstreams([
    status("tim", "healthy", 3),
    status("ntop", "degraded", 2),
    status("lab", "unavailable", 0),
    status("probe", "half_open", 1),
  ]);
  assert.deepEqual(summary, { healthy: 1, degraded: 2, unavailable: 1, tools: 6 });
  assert.deepEqual(summarizeUpstreams([]), { healthy: 0, degraded: 0, unavailable: 0, tools: 0 });
});

test("truncateError collapses whitespace and cuts long text", () => {
  assert.equal(truncateError("  connection\n  refused  "), "connection refused");
  assert.equal(truncateError(null), "");
  assert.equal(truncateError(undefined), "");
  const long = "x".repeat(120);
  const cut = truncateError(long, 20);
  assert.equal(cut.length, 20);
  assert.ok(cut.endsWith("…"));
  assert.equal(truncateError("short", 20), "short");
});

test("mergeUpstreamStatus replaces in place and appends new entries", () => {
  const first = status("tim", "unavailable");
  const second = status("ntop", "healthy");
  const replaced = mergeUpstreamStatus([first, second], status("tim", "healthy", 4));
  assert.deepEqual(
    replaced.map((u) => [u.name, u.state, u.tool_count]),
    [
      ["tim", "healthy", 4],
      ["ntop", "healthy", 1],
    ],
  );
  const appended = mergeUpstreamStatus([first], status("lab", "degraded"));
  assert.deepEqual(
    appended.map((u) => u.name),
    ["tim", "lab"],
  );
});

test("upstreamToolBadge is null for built-in tools", () => {
  assert.equal(upstreamToolBadge({ permission_tier: "read_only" }), null);
  assert.equal(upstreamToolBadge({ permission_tier: "read_only", upstream: "  " }), null);
  assert.equal(
    upstreamToolBadge({ permission_tier: "mutating", upstream: "tim-mcp-bridge" }),
    "tim-mcp-bridge · mutating",
  );
});
