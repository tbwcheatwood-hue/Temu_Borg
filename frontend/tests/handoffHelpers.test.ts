import assert from "node:assert/strict";
import test from "node:test";
import {
  describeHandoff,
  failedStep,
  handoffPhase,
  peerOptions,
  recoveryActions,
  stepTone,
} from "../src/lib/handoffHelpers.ts";
import type { HandoffResult, NodeInfo } from "../src/lib/api.ts";

function node(id: string, overrides: Partial<NodeInfo> = {}): NodeInfo {
  return {
    node_id: id.repeat(64).slice(0, 64),
    name: `node-${id}`,
    address: "127.0.0.1",
    api_port: 8080,
    trust: "trusted",
    connection_state: "connected",
    online: true,
    healthy: true,
    execution_ready: true,
    vram_total_bytes: 0,
    vram_used_bytes: 0,
    link_class: null,
    ...overrides,
  };
}

const clean: HandoffResult = {
  ok: true,
  from: { node_id: "a", name: "alpha" },
  to: { node_id: "b", name: "beta" },
  steps: [
    { step: "drain source", status: "ok", detail: "drained" },
    { step: "wait for work", status: "ok", detail: "idle" },
    { step: "demote source", status: "ok", detail: "worker" },
    { step: "promote target", status: "ok", detail: "coordinator" },
    { step: "verify role", status: "ok", detail: "verified" },
  ],
  observed: null,
};

test("clean transfer reports done and names both nodes", () => {
  assert.equal(handoffPhase(clean), "done");
  assert.equal(failedStep(clean), null);
  assert.equal(recoveryActions(clean).length, 0);
  assert.match(describeHandoff(clean), /alpha is now a worker; beta is the coordinator/);
  assert.equal(stepTone("ok"), "success");
});

test("busy demotion keeps a recoverable step log", () => {
  const busy: HandoffResult = {
    ...clean,
    ok: false,
    steps: [
      { step: "drain source", status: "ok", detail: "drained" },
      {
        step: "wait for work",
        status: "failed",
        detail: "2 request(s) and 1 pipeline(s) still active after 20s",
      },
    ],
  };
  assert.equal(handoffPhase(busy), "failed");
  assert.match(describeHandoff(busy), /wait for work/);
  const actions = recoveryActions(busy);
  assert.ok(actions.some((action) => /finish/i.test(action)));
});

test("conflicting promotion offers an explicit force override", () => {
  const conflict: HandoffResult = {
    ...clean,
    ok: false,
    steps: [
      { step: "promote target", status: "failed", detail: "HTTP 409: already a coordinator" },
    ],
  };
  assert.equal(handoffPhase(conflict), "failed");
  const actions = recoveryActions(conflict);
  assert.ok(actions.some((action) => /source is still the coordinator/i.test(action)));
});

test("interrupted transfer reports the failure and observed role", () => {
  const partial: HandoffResult = {
    ...clean,
    ok: false,
    steps: [
      { step: "drain source", status: "ok", detail: "drained" },
      { step: "demote source", status: "failed", detail: "config write failed" },
    ],
    observed: {
      mode: "coordinator",
      active_coordinators: [],
      in_flight_requests: 0,
      active_pipelines: 0,
      persisted: true,
    },
  };
  assert.equal(handoffPhase(partial), "failed");
  assert.ok(recoveryActions(partial).some((action) => /keeps its role/i.test(action)));
});

test("target options exclude self, offline, draining, untrusted and unready peers", () => {
  const self = node("a", { self: true });
  const options = peerOptions(
    [
      self,
      node("b"),
      node("c", { online: false }),
      node("d", { draining: true }),
      node("e", { trust: "unknown" }),
      node("f", { execution_ready: false }),
      node("g", { circuit_open: true }),
      node("h", { healthy: false }),
    ],
    self.node_id,
  );
  assert.deepEqual(options.map((entry) => entry.name), ["node-b"]);
});
