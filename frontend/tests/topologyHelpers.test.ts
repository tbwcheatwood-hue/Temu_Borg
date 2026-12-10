import assert from "node:assert/strict";
import test from "node:test";
import {
  buildTopologyEdges,
  computeBezierPath,
  computePipelineLayout,
  computeRadialLayout,
  edgeCurveBias,
  evaluateQuadPoint,
  findCoordinatorId,
  formatNicRate,
  isLocalNicBottleneck,
  loadNodePositions,
  mapTailEventToPulse,
  nicLoadLevel,
  nicTooltip,
  parsePersistedLayout,
  parsePersistedTheme,
  pruneExpiredPulses,
  saveNodePositions,
  TOPOLOGY_POSITIONS_KEY,
  type StorageLike,
  type TopologyNodeLike,
  type TopologyPulse,
} from "../src/lib/topologyHelpers.ts";

test("findCoordinatorId prefers the node advertising coordinator mode", () => {
  const nodes: TopologyNodeLike[] = [
    { node_id: "a", name: "self", self: true },
    { node_id: "b", name: "worker" },
    { node_id: "c", name: "coord", is_coordinator: true },
  ];
  assert.equal(findCoordinatorId(nodes), "c");

  const both: TopologyNodeLike[] = [
    { node_id: "a", name: "self", self: true, is_coordinator: true },
    { node_id: "c", name: "peer", is_coordinator: true },
  ];
  assert.equal(findCoordinatorId(both), "a", "self wins among coordinators");

  const legacy: TopologyNodeLike[] = [
    { node_id: "a", name: "self", self: true },
    { node_id: "b", name: "peer" },
  ];
  assert.equal(findCoordinatorId(legacy), "a", "falls back to the self node");
  assert.equal(findCoordinatorId([]), "");
});

const SAMPLE_NODES: TopologyNodeLike[] = [
  {
    node_id: "0000000000000001aaaa",
    name: "coord-rig",
    hostname: "linux-coord",
    self: true,
    roles: ["architect"],
  },
  {
    node_id: "1111111111111111bbbb",
    name: "coder-rig",
    hostname: "win-4090",
    self: false,
    roles: ["coder"],
    tailscale_path: "direct",
    rtt_ms: 8.4,
    in_flight_requests: 1,
  },
  {
    node_id: "2222222222222222cccc",
    name: "critic-rig",
    hostname: "linux-3090",
    self: false,
    roles: ["critic"],
    tailscale_path: "relay",
    rtt_ms: 42.1,
  },
];

function createMemoryStorage(): StorageLike & { store: Map<string, string> } {
  const store = new Map<string, string>();
  return {
    store,
    getItem: (k: string) => store.get(k) ?? null,
    setItem: (k: string, v: string) => {
      store.set(k, v);
    },
  };
}

test("mapTailEventToPulse maps all 6 traffic types and resolves peer-to-peer edges", () => {
  const coordId = SAMPLE_NODES[0].node_id;
  const now = 10_000;

  const inf = mapTailEventToPulse(
    {
      seq: 1,
      timestamp_ms: now,
      kind: "inference_dispatch",
      source_node: "coord-rig",
      target_node: "coder-rig",
      source_node_id: coordId,
      target_node_id: SAMPLE_NODES[1].node_id,
      traffic_type: "inference",
      model: "qwen2.5-coder:32b",
      status: "running",
      latency_ms: 14,
    },
    SAMPLE_NODES,
    coordId,
    now,
  );
  assert.ok(inf);
  assert.equal(inf.trafficType, "inference");
  assert.equal(inf.sourceId, coordId);
  assert.equal(inf.targetId, SAMPLE_NODES[1].node_id);
  assert.ok(inf.label.includes("qwen2.5-coder:32b"));

  const mcpCall = mapTailEventToPulse(
    {
      seq: 2,
      timestamp_ms: now,
      kind: "mcp_dispatch",
      source_node: "coder-rig",
      target_node: "critic-rig",
      source_node_id: SAMPLE_NODES[1].node_id,
      target_node_id: SAMPLE_NODES[2].node_id,
      traffic_type: "mcp_call",
      tool_name: "run_tests",
      status: "approval_required",
    },
    SAMPLE_NODES,
    coordId,
    now,
  );
  assert.ok(mcpCall);
  assert.equal(mcpCall.trafficType, "mcp_call");
  assert.equal(mcpCall.approvalRequired, true);
  assert.ok(mcpCall.label.includes("run_tests"));

  const mcpResult = mapTailEventToPulse(
    {
      seq: 3,
      timestamp_ms: now,
      kind: "mcp_result",
      source_node: "linux-3090",
      target_node: "win-4090",
      traffic_type: "mcp_result",
      tool: "run_tests",
      status: "ok",
      latency_ms: 210,
    },
    SAMPLE_NODES,
    coordId,
    now,
  );
  assert.ok(mcpResult);
  assert.equal(mcpResult.trafficType, "mcp_result");
  assert.equal(mcpResult.sourceId, SAMPLE_NODES[2].node_id);
  assert.equal(mcpResult.targetId, SAMPLE_NODES[1].node_id);

  const handoff = mapTailEventToPulse(
    {
      seq: 4,
      timestamp_ms: now,
      kind: "pipeline_stage",
      source_node: "coord-rig",
      target_node: "coder-rig",
      traffic_type: "pipeline_handoff",
      stage_id: "coder",
      model: "deepseek-r1",
      status: "running",
    },
    SAMPLE_NODES,
    coordId,
    now,
  );
  assert.ok(handoff);
  assert.equal(handoff.trafficType, "pipeline_handoff");

  const critique = mapTailEventToPulse(
    {
      seq: 5,
      timestamp_ms: now,
      kind: "pipeline_status",
      source_node: "critic-rig",
      target_node: "coder-rig",
      traffic_type: "critique_loop",
      stage_id: "coder",
      status: "info",
      message: "critic -> coder Iter 2/3: fix clippy",
    },
    SAMPLE_NODES,
    coordId,
    now,
  );
  assert.ok(critique);
  assert.equal(critique.trafficType, "critique_loop");
  assert.ok(critique.label.includes("Iter 2/3"));

  const failover = mapTailEventToPulse(
    {
      seq: 6,
      timestamp_ms: now,
      kind: "node_failover",
      source_node: "coder-rig",
      target_node: "critic-rig",
      traffic_type: "failover",
      stage_id: "coder",
      status: "error",
    },
    SAMPLE_NODES,
    coordId,
    now,
  );
  assert.ok(failover);
  assert.equal(failover.trafficType, "failover");

  // Dynamic peer-to-peer edge is created for coder <-> critic activity
  const edges = buildTopologyEdges(SAMPLE_NODES, coordId, [mcpCall, critique]);
  assert.equal(edges.length, 3);
  const peerEdge = edges.find((e) => e.kind === "peer");
  assert.ok(peerEdge);
  assert.equal(peerEdge.active, true);
  const meshEdge = edges.find((e) => e.targetId === SAMPLE_NODES[1].node_id);
  assert.equal(meshEdge?.tailscalePath, "direct");
  assert.equal(meshEdge?.rttMs, 8.4);
  assert.equal(meshEdge?.active, true);
});

test("pruneExpiredPulses removes expired items and enforces max cap", () => {
  const pulses: TopologyPulse[] = Array.from({ length: 30 }, (_, i) => ({
    id: `p-${i}`,
    seq: i,
    edgeId: "a::b",
    sourceId: "a",
    targetId: "b",
    trafficType: "inference",
    label: `m-${i}`,
    status: "ok",
    approvalRequired: false,
    createdAt: i * 100,
    expiresAt: i < 4 ? 1000 : 5000 + i,
  }));

  const pruned = pruneExpiredPulses(pulses, 1000, 12);
  assert.equal(pruned.length, 12);
  assert.equal(pruned[0].seq, 18);
  assert.equal(pruned[11].seq, 29);
});

test("node position storage roundtrips cleanly and ignores invalid entries", () => {
  const storage = createMemoryStorage();
  saveNodePositions(storage, {
    nodeA: { x: 120.4, y: 240.9 },
    bad: { x: Number.NaN, y: 10 },
  });
  const loaded = loadNodePositions(storage);
  assert.deepEqual(loaded, { nodeA: { x: 120, y: 241 } });

  storage.setItem(TOPOLOGY_POSITIONS_KEY, "{broken json");
  assert.deepEqual(loadNodePositions(storage), {});
});

test("computeRadialLayout and computePipelineLayout place every node with distinct finite coordinates", () => {
  const radial = computeRadialLayout(SAMPLE_NODES, SAMPLE_NODES[0].node_id);
  const pipeline = computePipelineLayout(SAMPLE_NODES, SAMPLE_NODES[0].node_id);

  for (const layout of [radial, pipeline]) {
    assert.equal(Object.keys(layout).length, SAMPLE_NODES.length);
    const seen = new Set<string>();
    for (const pos of Object.values(layout)) {
      assert.ok(Number.isFinite(pos.x) && Number.isFinite(pos.y));
      seen.add(`${pos.x},${pos.y}`);
    }
    assert.equal(seen.size, SAMPLE_NODES.length);
  }
});

test("zero-node, single-node, and NaN/coincident SVG geometry guards never produce NaN", () => {
  assert.deepEqual(computeRadialLayout([], ""), {});
  assert.deepEqual(computePipelineLayout([], ""), {});
  assert.deepEqual(buildTopologyEdges([], "", []), []);

  const single = [SAMPLE_NODES[0]];
  const radialOne = computeRadialLayout(single, single[0].node_id, Number.NaN, 100, -5);
  assert.ok(Number.isFinite(radialOne[single[0].node_id].x));
  assert.ok(Number.isFinite(radialOne[single[0].node_id].y));
  assert.deepEqual(buildTopologyEdges(single, single[0].node_id, []), []);

  const nanBez = computeBezierPath({ x: Number.NaN, y: 10 }, { x: 20, y: 30 }, 1);
  assert.equal(nanBez.d, "M 0 0 Q 0 0 0 0");
  assert.ok(Number.isFinite(nanBez.midX) && Number.isFinite(nanBez.midY));

  const sameBez = computeBezierPath({ x: 100, y: 200 }, { x: 100, y: 200 }, 1);
  assert.ok(!sameBez.d.includes("NaN"));
  assert.equal(sameBez.midX, 100);
  assert.equal(sameBez.midY, 200);

  // Reversed-edge pulse interpolation starts at to when t=1 and reaches from when t=0
  const from = { x: 100, y: 100 };
  const to = { x: 400, y: 250 };
  const bez = computeBezierPath(from, to, edgeCurveBias({ kind: "mesh" }, 0));
  assert.deepEqual(evaluateQuadPoint(from, { x: bez.ctrlX, y: bez.ctrlY }, to, 0), from);
  assert.deepEqual(evaluateQuadPoint(from, { x: bez.ctrlX, y: bez.ctrlY }, to, 1), to);
});

test("parsePersistedLayout and parsePersistedTheme safely recover from corrupt storage", () => {
  assert.equal(parsePersistedTheme("lavender-olive"), "lavender-olive");
  assert.equal(parsePersistedTheme("bogus"), "copper-slate");
  assert.equal(parsePersistedTheme(null), "copper-slate");

  const fallback = parsePersistedLayout("{invalid json");
  assert.equal(fallback.sidebarWidth, 24);
  assert.equal(fallback.terminalHeight, 32);
  assert.equal(fallback.assistantWidth, 26);

  const clamped = parsePersistedLayout(
    JSON.stringify({
      sidebarWidth: 999,
      terminalHeight: -10,
      assistantWidth: "NaN",
      sidebarCollapsed: "not-bool",
      assistantVisible: false,
    }),
  );
  assert.equal(clamped.sidebarWidth, 50);
  assert.equal(clamped.terminalHeight, 15);
  assert.equal(clamped.assistantWidth, 26);
  assert.equal(clamped.sidebarCollapsed, false);
  assert.equal(clamped.assistantVisible, false);
});

test("nicLoadLevel maps each saturation band and treats unknown as idle", () => {
  assert.equal(nicLoadLevel(0), "idle");
  assert.equal(nicLoadLevel(19.9), "idle");
  assert.equal(nicLoadLevel(20), "moderate");
  assert.equal(nicLoadLevel(59.9), "moderate");
  assert.equal(nicLoadLevel(60), "busy");
  assert.equal(nicLoadLevel(84.9), "busy");
  assert.equal(nicLoadLevel(85), "saturated");
  assert.equal(nicLoadLevel(100), "saturated");
  assert.equal(nicLoadLevel(null), "idle");
  assert.equal(nicLoadLevel(undefined), "idle");
  assert.equal(nicLoadLevel(Number.NaN), "idle");
  assert.equal(nicLoadLevel(-4), "idle");
});

test("formatNicRate scales units and reports unknown as an em dash", () => {
  assert.equal(formatNicRate(0), "0 B/s");
  assert.equal(formatNicRate(999), "999 B/s");
  assert.equal(formatNicRate(1536), "1.5 KB/s");
  assert.equal(formatNicRate(12_400_000), "12.4 MB/s");
  assert.equal(formatNicRate(2_500_000_000), "2.5 GB/s");
  assert.equal(formatNicRate(150_000_000), "150 MB/s");
  assert.equal(formatNicRate(null), "—");
  assert.equal(formatNicRate(undefined), "—");
  assert.equal(formatNicRate(-1), "—");
  assert.equal(formatNicRate(Number.POSITIVE_INFINITY), "—");
});

test("nicTooltip renders load, link speed, and both directions", () => {
  assert.equal(
    nicTooltip({
      rx_bps: 74_200_000,
      tx_bps: 12_100_000,
      link_speed_mbps: 1000,
      saturation_percent: 62.4,
    }),
    "NIC 62% of 1 Gb/s · RX 74.2 MB/s · TX 12.1 MB/s",
  );
  assert.equal(
    nicTooltip({ rx_bps: 1_048_576, tx_bps: 2048, link_speed_mbps: 2500, saturation_percent: 10 }),
    "NIC 10% of 2.5 Gb/s · RX 1.0 MB/s · TX 2.0 KB/s",
  );
  assert.equal(nicTooltip(null), "NIC load unknown · RX — · TX —");
  assert.equal(
    nicTooltip({ rx_bps: null, tx_bps: null }),
    "NIC load unknown · RX — · TX —",
  );
});

test("isLocalNicBottleneck flags LAN saturation but never a relayed path", () => {
  assert.equal(isLocalNicBottleneck({ saturation_percent: 72 }, "direct"), true);
  assert.equal(isLocalNicBottleneck({ saturation_percent: 72 }, null), true);
  assert.equal(isLocalNicBottleneck({ saturation_percent: 72 }, "relay"), false);
  assert.equal(isLocalNicBottleneck({ saturation_percent: 12 }, "direct"), false);
  assert.equal(isLocalNicBottleneck(null, "direct"), false);
  assert.equal(isLocalNicBottleneck({ saturation_percent: Number.NaN }, "direct"), false);
});
