// Pure helpers for the coordinator/worker role switch (no DOM/React).

import type { ApiError, NodeMode, NodeRoleConflict } from "./api.ts";

export function roleLabel(mode: NodeMode): "COORDINATOR" | "WORKER" {
  return mode === "coordinator" ? "COORDINATOR" : "WORKER";
}

export function roleTone(mode: NodeMode): "success" | "warning" {
  return mode === "coordinator" ? "success" : "warning";
}

export function nextMode(mode: NodeMode): NodeMode {
  return mode === "coordinator" ? "worker" : "coordinator";
}

export function roleActionLabel(mode: NodeMode): string {
  return mode === "coordinator" ? "Switch to Worker" : "Switch to Coordinator";
}

export function workerPausedHint(mode: NodeMode): string | null {
  return mode === "worker" ? "Worker mode · coordinator actions paused" : null;
}

/** True for the typed `409` body a role change returns when it needs force. */
export function isRoleConflict(err: unknown): err is ApiError {
  return isRecord(err) && err.status === 409;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

/** Read a `NodeRoleConflict` from an error body, tolerating wrappers. */
export function parseRoleConflict(body: unknown): NodeRoleConflict | null {
  if (!isRecord(body)) return null;
  const wrapped = isRecord(body.error) ? body.error : body;
  const conflict = wrapped.conflict ?? body.conflict;
  if (conflict !== "split_brain" && conflict !== "in_flight") return null;
  const message =
    typeof wrapped.message === "string"
      ? wrapped.message
      : typeof body.message === "string"
        ? body.message
        : "";
  // The daemon puts `error` first, then the typed fields at the top level.
  const peerSource = isRecord(body.peer) ? body.peer : wrapped.peer;
  const peer = isRecord(peerSource)
    ? (peerSource as unknown as NodeRoleConflict["peer"])
    : null;
  const inFlight =
    typeof body.in_flight_requests === "number"
      ? body.in_flight_requests
      : typeof wrapped.in_flight_requests === "number"
        ? wrapped.in_flight_requests
        : undefined;
  const pipelines =
    typeof body.active_pipelines === "number"
      ? body.active_pipelines
      : typeof wrapped.active_pipelines === "number"
        ? wrapped.active_pipelines
        : undefined;
  const roleSource = isRecord(body.role) ? body.role : wrapped.role;
  return {
    conflict,
    message,
    peer,
    in_flight_requests: inFlight,
    active_pipelines: pipelines,
    role: isRecord(roleSource)
      ? (roleSource as unknown as NodeRoleConflict["role"])
      : undefined,
  };
}

function peerLabel(peer: NodeRoleConflict["peer"]): string {
  if (!peer) return "an unknown peer";
  return peer.hostname || peer.name || peer.node_id || "an unknown peer";
}

/** One sentence for the confirmation dialog, with the conflict facts. */
export function describeRoleConflict(body: unknown): string {
  const conflict = parseRoleConflict(body);
  if (!conflict) return "The daemon refused the role change.";
  if (conflict.conflict === "split_brain") {
    const ip = conflict.peer?.tailscale_ip ? ` (${conflict.peer.tailscale_ip})` : "";
    return `Another node already advertises coordinator mode: ${peerLabel(conflict.peer)}${ip}. Force the switch to run two coordinators.`;
  }
  const requests = conflict.in_flight_requests ?? 0;
  const pipelines = conflict.active_pipelines ?? 0;
  return `This node is still busy: ${requests} in-flight request(s) and ${pipelines} active pipeline(s). Force the switch to stop accepting new coordinator jobs and let the running work finish.`;
}
