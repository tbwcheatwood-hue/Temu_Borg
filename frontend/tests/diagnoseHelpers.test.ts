import assert from "node:assert/strict";
import test from "node:test";
import {
  copyText,
  diagnosticTargetName,
  isDiagnosticPrompt,
  diagnosisMarkdown,
  redactFacts,
  redactText,
  resolveDiagnoseNode,
  statusLabel,
  statusTone,
} from "../src/lib/diagnoseHelpers.ts";
import type { DiagnoseReport } from "../src/lib/diagnostics.ts";

const report: DiagnoseReport = {
  run_id: "run-1",
  checked_at_ms: 1_700_000_000_000,
  target: { node_id: "a".repeat(64), name: "Rig 2" },
  conclusion: "Worker gateway is unreachable: connection refused.",
  route: [
    { id: "coordinator", label: "Coordinator", status: "passed", detail: "This node." },
    { id: "worker_gateway", label: "Worker gateway", status: "failed", detail: "refused" },
    { id: "model_backend", label: "Model backend", status: "unknown", detail: "not probed" },
    { id: "model_loaded", label: "Model loaded", status: "not_checked", detail: "no model" },
    { id: "eligible", label: "Eligible for job", status: "failed", detail: "1 blocker" },
  ],
  findings: [
    {
      id: "unreachable",
      title: "Worker gateway is unreachable",
      severity: "blocker",
      step: "worker_gateway",
      what_checked: "TCP connection",
      found: "connection refused after 12 ms",
      next: "Start the daemon on the worker.",
      evidence: "measured",
      stale: false,
    },
  ],
  facts: { node: { name: "Rig 2", admin_api_key: "secret", nested: { token: "nope" } } },
  partial: true,
  cancelled: false,
  failed_checks: ["model_backend"],
};

test("every route status has words, not only colour", () => {
  assert.deepEqual(
    report.route.map((step) => statusLabel(step.status)),
    ["Passed", "Failed", "Unknown", "Not checked", "Failed"],
  );
  assert.equal(statusTone("passed"), "ok");
  assert.equal(statusTone("unknown"), "warn");
});

test("redaction removes credential-shaped keys at every depth", () => {
  const safe = redactFacts(report.facts) as { node: Record<string, unknown> };
  const text = JSON.stringify(safe);
  assert.equal(text.includes("secret"), false);
  assert.equal(text.includes("nope"), false);
  assert.equal((safe.node as { name: string }).name, "Rig 2");
});

test("copy summary names the target, route and first blocker without secrets", () => {
  const text = copyText(report);
  assert.match(text, /Rig 2/);
  assert.match(text, /Worker gateway: Failed/);
  assert.match(text, /connection refused/);
  assert.equal(text.includes("secret"), false);
  assert.equal(text.includes("admin_api_key"), false);
});

test("chat explanation is conversational and sends evidence to Triage", () => {
  const text = diagnosisMarkdown(report);
  assert.match(text, /\*\*Rig 2\*\*/);
  assert.match(text, /What to do next/);
  assert.match(text, /Triage/);
  assert.match(text, /unknown is not the same as healthy/i);
});

test("a waiting approval is described as waiting, not failed", () => {
  const waiting = {
    ...report,
    conclusion: "No node blocker found. The job is waiting for tool approval, not failed.",
    findings: [],
    route: report.route.map((step) => ({ ...step, status: "passed" as const })),
  };
  const text = diagnosisMarkdown(waiting);
  assert.match(text, /waiting for tool approval/);
  assert.doesNotMatch(text, /What to do next/);
});

test("node resolution prefers an explicit selection, then focus, then self", () => {
  assert.deepEqual(resolveDiagnoseNode({ explicitId: "a", focusedId: "b", selfId: "c" }), {
    nodeId: "a",
    ambiguous: false,
  });
  assert.deepEqual(resolveDiagnoseNode({ focusedId: "b", selfId: "c" }), {
    nodeId: "b",
    ambiguous: false,
  });
  assert.deepEqual(resolveDiagnoseNode({ selfId: "c" }), { nodeId: "c", ambiguous: false });
});

test("natural diagnostic prompts are detected but general questions stay in chat", () => {
  assert.equal(isDiagnosticPrompt("Why is Rig 2 not taking jobs?"), true);
  assert.equal(isDiagnosticPrompt("Why can't the coordinator reach the worker?"), true);
  assert.equal(isDiagnosticPrompt("Why did this pipeline stop?"), true);
  assert.equal(isDiagnosticPrompt("Diagnose this node"), true);
  assert.equal(isDiagnosticPrompt("Why is Rust's borrow checker strict?"), false);
  assert.equal(isDiagnosticPrompt("Write a hello world function"), false);
  assert.equal(diagnosticTargetName("Why is Rig 2 not taking jobs?"), "Rig 2");
});

test("free-form diagnostic text is redacted", () => {
  const text = redactText("401 from http://user:pass@host?api_key=secret Bearer abc.def");
  assert.ok(!text.includes("secret"));
  assert.ok(!text.includes("abc.def"));
  assert.ok(!text.includes("user:pass"));
});
