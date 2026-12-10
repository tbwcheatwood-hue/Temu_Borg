// Pure helpers for the guided coordinator handoff dialog.

import type { HandoffResult, HandoffStep, NodeInfo } from "./api.ts";

export function peerOptions(nodes: NodeInfo[], selfId: string): NodeInfo[] {
  return nodes.filter(
    (node) =>
      !node.self &&
      node.node_id !== selfId &&
      node.online &&
      !node.draining &&
      node.trust === "trusted" &&
      node.healthy &&
      node.execution_ready === true &&
      !node.circuit_open &&
      !node.suspended,
  );
}

export function stepTone(status: string): "success" | "warning" | "danger" | "muted" {
  switch (status) {
    case "ok":
      return "success";
    case "warn":
      return "warning";
    case "failed":
      return "danger";
    default:
      return "muted";
  }
}

export function failedStep(result: HandoffResult | null): HandoffStep | null {
  return result?.steps.find((step) => step.status === "failed") ?? null;
}

export function handoffPhase(result: HandoffResult | null): "idle" | "done" | "partial" | "failed" {
  if (!result) return "idle";
  if (result.ok) return "done";
  const failed = failedStep(result);
  if (!failed) return "partial";
  return "failed";
}

/**
 * Short, explicit recovery actions. Forced promotion is always labelled as an
 * override; nothing here claims automatic leader election.
 */
export function recoveryActions(result: HandoffResult | null): string[] {
  if (!result) return [];
  const failed = failedStep(result);
  if (!failed) return [];
  const actions = ["Refresh the node list to see the observed roles."];
  if (/wait for work/i.test(failed.step)) {
    actions.push("Cancel, let the listed work finish, then run the handoff again.");
  }
  if (/promote target/i.test(failed.step)) {
    actions.push("The source is still the coordinator. Fix the target or its trust, then retry.");
  }
  if (/verify role/i.test(failed.step)) {
    actions.push("The target did not confirm the role. The rollback step shows the observed result.");
  }
  if (/demote source/i.test(failed.step)) {
    actions.push("The source keeps its role as coordinator; check the rollback result before retrying.");
  }
  if (/rollback target/i.test(failed.step)) {
    actions.push("Both nodes may show coordinator. Repair the target from its own console.");
  }
  return actions;
}

export function describeHandoff(result: HandoffResult | null): string {
  if (!result) return "No handoff has run yet.";
  const from = result.from?.name ?? "this node";
  const to = result.to?.name ?? "the target";
  if (result.ok) return `${from} is now a worker; ${to} is the coordinator.`;
  const failed = failedStep(result);
  if (failed) return `Handoff stopped at "${failed.step}": ${failed.detail}`;
  return "Handoff finished with warnings; check the observed roles.";
}
