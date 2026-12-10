import assert from "node:assert/strict";
import test from "node:test";
import {
  deriveFacts,
  nextStepText,
  onboardingComplete,
  onboardingSteps,
} from "../src/lib/onboardingHelpers.ts";
import type { Health, NodeInfo } from "../src/lib/api.ts";

const health: Health = {
  status: "ok",
  service: "lm-swarm",
  node_id: "a".repeat(64),
  inference_backend: { status: "online", url: "http://127.0.0.1:1234", loaded_models: ["qwen"] },
};

const selfNode: NodeInfo = {
  node_id: "a".repeat(64),
  name: "local",
  self: true,
  address: "127.0.0.1",
  api_port: 8080,
  trust: "trusted",
  connection_state: "connected",
  online: true,
  healthy: true,
  vram_total_bytes: 0,
  vram_used_bytes: 0,
  link_class: null,
  models: [{ id: "qwen", size_bytes: 1 }],
};

const peer = (trust: string): NodeInfo => ({
  ...selfNode,
  node_id: "b".repeat(64),
  name: "rig-b",
  self: false,
  trust,
});

test("healthy first node points at the second-node step", () => {
  const facts = deriveFacts(health, [selfNode], true, true);
  assert.equal(facts.daemonUp, true);
  assert.equal(facts.backendStatus, "online");
  assert.equal(facts.models.length, 1);
  assert.equal(facts.peers, 0);
  assert.match(nextStepText(facts) ?? "", /second rig/);
  assert.equal(onboardingComplete(facts), false);
});

test("distinct guidance for each broken state", () => {
  assert.match(
    nextStepText(deriveFacts(null, [], true, true, "connection refused")) ?? "",
    /Start the daemon/,
  );
  assert.match(
    nextStepText(deriveFacts({ ...health, inference_backend: { status: "offline" } }, [], true, true)) ?? "",
    /LM Studio or Ollama/,
  );
  assert.match(
    nextStepText(
      deriveFacts({ ...health, inference_backend: { status: "online", loaded_models: [] } }, [], true, true),
    ) ?? "",
    /Load one model/,
  );
  assert.match(
    nextStepText(deriveFacts(health, [selfNode, peer("pending")], true, true)) ?? "",
    /Approve rig-b/,
  );
});

test("a pending peer never counts as trusted", () => {
  const facts = deriveFacts(health, [selfNode, peer("pending")], true, true);
  assert.equal(facts.peers, 1);
  assert.equal(facts.pendingPeers.length, 1);
  const step = onboardingSteps(facts).find((entry) => entry.id === "peer");
  assert.equal(step?.status, "todo");
  assert.match(step?.detail ?? "", /wait for approval/);
});

test("complete facts stop the guide", () => {
  const facts = deriveFacts(health, [selfNode, peer("trusted")], true, true);
  assert.equal(nextStepText(facts), null);
  assert.equal(onboardingComplete(facts), true);
  const testStep = onboardingSteps(facts).find((entry) => entry.id === "prompt");
  assert.equal(testStep?.status, "todo");
});
