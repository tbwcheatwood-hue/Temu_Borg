import assert from "node:assert/strict";
import test from "node:test";
import {
  describeRoleConflict,
  isRoleConflict,
  nextMode,
  parseRoleConflict,
  roleActionLabel,
  roleLabel,
  roleTone,
  workerPausedHint,
} from "../src/lib/roleHelpers.ts";

test("roleLabel and roleTone map both modes", () => {
  assert.equal(roleLabel("coordinator"), "COORDINATOR");
  assert.equal(roleLabel("worker"), "WORKER");
  assert.equal(roleTone("coordinator"), "success");
  assert.equal(roleTone("worker"), "warning");
});

test("nextMode and roleActionLabel cross over", () => {
  assert.equal(nextMode("coordinator"), "worker");
  assert.equal(nextMode("worker"), "coordinator");
  assert.equal(roleActionLabel("worker"), "Switch to Coordinator");
  assert.equal(roleActionLabel("coordinator"), "Switch to Worker");
});

test("workerPausedHint only appears in worker mode", () => {
  assert.equal(workerPausedHint("coordinator"), null);
  assert.match(workerPausedHint("worker") ?? "", /coordinator actions paused/);
});

test("isRoleConflict accepts only a 409 error shape", () => {
  assert.equal(isRoleConflict({ status: 409 }), true);
  assert.equal(isRoleConflict({ status: 500 }), false);
  assert.equal(isRoleConflict(new Error("nope")), false);
  assert.equal(isRoleConflict(null), false);
});

test("parseRoleConflict reads split-brain and in-flight bodies", () => {
  const split = parseRoleConflict({
    conflict: "split_brain",
    peer: { node_id: "abc", name: "rig-b", hostname: "win-4090", tailscale_ip: "100.1.2.3" },
    role: { mode: "worker", active_coordinators: [], in_flight_requests: 0, active_pipelines: 0, persisted: true },
  });
  assert.equal(split?.conflict, "split_brain");
  assert.equal(split?.peer?.hostname, "win-4090");

  const busy = parseRoleConflict({
    error: { message: "busy", conflict: "in_flight", in_flight_requests: 3, active_pipelines: 2 },
  });
  assert.equal(busy?.conflict, "in_flight");
  assert.equal(busy?.in_flight_requests, 3);
  assert.equal(busy?.active_pipelines, 2);
});

test("parseRoleConflict reads the daemon's top-level fields beside error", () => {
  const body = {
    error: { message: "1 request(s) still active", type: "conflict", code: 409 },
    conflict: "in_flight",
    in_flight_requests: 1,
    active_pipelines: 2,
  };
  const parsed = parseRoleConflict(body);
  assert.equal(parsed?.conflict, "in_flight");
  assert.equal(parsed?.in_flight_requests, 1);
  assert.equal(parsed?.active_pipelines, 2);
  assert.match(describeRoleConflict(body), /1 in-flight/);
});

test("parseRoleConflict rejects malformed bodies", () => {
  assert.equal(parseRoleConflict(null), null);
  assert.equal(parseRoleConflict("text"), null);
  assert.equal(parseRoleConflict({ conflict: "other" }), null);
  assert.equal(parseRoleConflict({ peer: {} }), null);
});

test("describeRoleConflict names the peer or the busy counts", () => {
  const split = describeRoleConflict({
    conflict: "split_brain",
    peer: { node_id: "abc", name: "rig-b", hostname: "win-4090", tailscale_ip: "100.1.2.3" },
  });
  assert.match(split, /win-4090/);
  assert.match(split, /100\.1\.2\.3/);

  const busy = describeRoleConflict({ conflict: "in_flight", in_flight_requests: 2, active_pipelines: 1 });
  assert.match(busy, /2 in-flight/);
  assert.match(busy, /1 active pipeline/);

  assert.match(describeRoleConflict({}), /refused/);
});
