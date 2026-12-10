// Pure topology geometry, Tailscale link modeling, live traffic pulse mapping,
// and persisted layout helpers (zero DOM/React dependencies for Node testability).

export interface NodePosition {
  x: number;
  y: number;
}

export type NodePositionMap = Record<string, NodePosition>;

export type TrafficType =
  | "inference"
  | "mcp_call"
  | "mcp_result"
  | "pipeline_handoff"
  | "critique_loop"
  | "failover";

export type TrafficFilter = "all" | "inference" | "mcp" | "pipeline";

export interface TopologyNodeLike {
  node_id: string;
  name: string;
  hostname?: string;
  self?: boolean;
  roles?: string[];
  in_flight_requests?: number;
  tailscale_path?: string | null;
  rtt_ms?: number | null;
  link_quality?: {
    rtt_ms?: number | null;
  } | null;
}

export interface TopologyTailEventLike {
  seq: number;
  timestamp_ms: number;
  kind: string;
  source_node: string;
  target_node: string;
  source_node_id?: string | null;
  target_node_id?: string | null;
  traffic_type?: string | null;
  model?: string | null;
  tool_name?: string | null;
  tool?: string | null;
  stage_id?: string | null;
  run_id?: string | null;
  status: string;
  latency_ms?: number | null;
  message?: string | null;
}

export interface TopologyEdge {
  id: string;
  sourceId: string;
  targetId: string;
  kind: "mesh" | "peer";
  rttMs: number | null;
  tailscalePath: "direct" | "relay" | "unknown";
  active: boolean;
}

export interface TopologyPulse {
  id: string;
  seq: number;
  edgeId: string;
  sourceId: string;
  targetId: string;
  trafficType: TrafficType;
  label: string;
  model?: string;
  toolName?: string;
  latencyMs?: number | null;
  status: string;
  approvalRequired: boolean;
  createdAt: number;
  expiresAt: number;
}

export interface StorageLike {
  getItem: (key: string) => string | null;
  setItem: (key: string, value: string) => void;
}

export const TOPOLOGY_POSITIONS_KEY = "lm-swarm.topology.positions.v1";
export const NODE_CARD_WIDTH = 290;
export const NODE_CARD_HEIGHT = 200;
export const MAX_ACTIVE_PULSES = 24;
export const DEFAULT_PULSE_TTL_MS = 2800;
export const FAILOVER_PULSE_TTL_MS = 4000;
export const APPROVAL_PULSE_TTL_MS = 12000;

export function isFinitePos(pos: NodePosition | null | undefined): pos is NodePosition {
  return Boolean(pos && Number.isFinite(pos.x) && Number.isFinite(pos.y));
}

// --- NIC saturation overlay -------------------------------------------------
// Local LAN congestion must read differently from a WireGuard path problem.

export type NicLoadLevel = "idle" | "moderate" | "busy" | "saturated";

export interface NicLike {
  rx_bps?: number | null;
  tx_bps?: number | null;
  link_speed_mbps?: number | null;
  saturation_percent?: number | null;
}

function finiteNonNegative(value: number | null | undefined): number | null {
  if (typeof value !== "number" || !Number.isFinite(value) || value < 0) return null;
  return value;
}

/** Bands: <20 idle, <60 moderate, <85 busy, >=85 saturated. Unknown => idle. */
export function nicLoadLevel(saturationPercent: number | null | undefined): NicLoadLevel {
  const value = finiteNonNegative(saturationPercent);
  if (value === null) return "idle";
  if (value >= 85) return "saturated";
  if (value >= 60) return "busy";
  if (value >= 20) return "moderate";
  return "idle";
}

/** Byte rate for the node card. Unknown or negative => em dash. */
export function formatNicRate(bytesPerSecond: number | null | undefined): string {
  const value = finiteNonNegative(bytesPerSecond);
  if (value === null) return "—";
  const units: [number, string][] = [
    [1e9, "GB/s"],
    [1e6, "MB/s"],
    [1e3, "KB/s"],
  ];
  for (const [divisor, unit] of units) {
    if (value >= divisor) {
      const scaled = value / divisor;
      return `${scaled >= 100 ? Math.round(scaled) : scaled.toFixed(1)} ${unit}`;
    }
  }
  return `${Math.round(value)} B/s`;
}

/** One tooltip line for a rig card: load percentage, link speed, RX/TX rates. */
export function nicTooltip(nic: NicLike | null | undefined): string {
  if (!nic) return "NIC load unknown · RX — · TX —";
  const saturation = finiteNonNegative(nic.saturation_percent);
  let load = "load unknown";
  if (saturation !== null) {
    const speed = finiteNonNegative(nic.link_speed_mbps);
    let speedLabel = "";
    if (speed !== null && speed > 0) {
      speedLabel =
        speed >= 1000
          ? ` of ${speed % 1000 === 0 ? Math.round(speed / 1000) : (speed / 1000).toFixed(1)} Gb/s`
          : ` of ${Math.round(speed)} Mb/s`;
    }
    load = `${Math.round(Math.min(100, saturation))}%${speedLabel}`;
  }
  return `NIC ${load} · RX ${formatNicRate(nic.rx_bps)} · TX ${formatNicRate(nic.tx_bps)}`;
}

/** True when the local NIC is the bottleneck, and not a relayed WireGuard path. */
export function isLocalNicBottleneck(
  nic: NicLike | null | undefined,
  tailscalePath?: string | null,
): boolean {
  const saturation = finiteNonNegative(nic?.saturation_percent);
  if (saturation === null || saturation < 60) return false;
  return (tailscalePath ?? "").toLowerCase() !== "relay";
}

export interface PersistedLayoutLike {
  sidebarWidth: number;
  terminalHeight: number;
  assistantWidth: number;
  sidebarCollapsed: boolean;
  terminalCollapsed: boolean;
  assistantVisible: boolean;
}

export function parsePersistedTheme(raw: string | null): "copper-slate" | "lavender-olive" {
  return raw === "lavender-olive" ? "lavender-olive" : "copper-slate";
}

export function parsePersistedLayout(raw: string | null): PersistedLayoutLike {
  const defaults: PersistedLayoutLike = {
    sidebarWidth: 24,
    terminalHeight: 32,
    assistantWidth: 26,
    sidebarCollapsed: false,
    terminalCollapsed: false,
    assistantVisible: true,
  };
  if (!raw) return defaults;
  try {
    const parsed = JSON.parse(raw) as unknown;
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return defaults;
    const obj = parsed as Record<string, unknown>;
    const clampFinite = (val: unknown, fallback: number, min: number, max: number) => {
      if (typeof val !== "number" && typeof val !== "string") return fallback;
      const n = Number(val);
      return Number.isFinite(n) ? Math.max(min, Math.min(max, n)) : fallback;
    };
    return {
      sidebarWidth: clampFinite(obj.sidebarWidth, defaults.sidebarWidth, 15, 50),
      terminalHeight: clampFinite(obj.terminalHeight, defaults.terminalHeight, 15, 60),
      assistantWidth: clampFinite(obj.assistantWidth, defaults.assistantWidth, 15, 50),
      sidebarCollapsed: typeof obj.sidebarCollapsed === "boolean" ? obj.sidebarCollapsed : false,
      terminalCollapsed: typeof obj.terminalCollapsed === "boolean" ? obj.terminalCollapsed : false,
      assistantVisible: typeof obj.assistantVisible === "boolean" ? obj.assistantVisible : true,
    };
  } catch {
    return defaults;
  }
}

export function findCoordinatorId(nodes: readonly TopologyNodeLike[]): string {
  if (nodes.length === 0) return "";
  return nodes.find((n) => n.self)?.node_id ?? nodes[0].node_id;
}

export function computeRadialLayout(
  nodes: readonly TopologyNodeLike[],
  coordinatorId: string,
  centerX = 560,
  centerY = 340,
  radius = 300,
): NodePositionMap {
  const out: NodePositionMap = {};
  if (nodes.length === 0) return out;

  const cx = Number.isFinite(centerX) ? centerX : 560;
  const cy = Number.isFinite(centerY) ? centerY : 340;
  const r = Number.isFinite(radius) && radius > 0 ? radius : 300;
  const effCoord = coordinatorId || findCoordinatorId(nodes);
  const workers = nodes
    .filter((n) => n.node_id !== effCoord)
    .sort((a, b) => (a.hostname || a.name).localeCompare(b.hostname || b.name));

  out[effCoord] = { x: Math.round(cx), y: Math.round(cy) };

  if (workers.length === 0) return out;

  const innerCount = Math.min(workers.length, 6);
  const outerCount = Math.max(0, workers.length - innerCount);

  workers.slice(0, innerCount).forEach((node, idx) => {
    const angle = (2 * Math.PI * idx) / innerCount - Math.PI / 2;
    out[node.node_id] = {
      x: Math.round(cx + Math.cos(angle) * r),
      y: Math.round(cy + Math.sin(angle) * (r * 0.84)),
    };
  });

  if (outerCount > 0) {
    workers.slice(innerCount).forEach((node, idx) => {
      const angle = (2 * Math.PI * idx) / outerCount - Math.PI / 2 + Math.PI / outerCount;
      const outerR = r * 1.68;
      out[node.node_id] = {
        x: Math.round(cx + Math.cos(angle) * outerR),
        y: Math.round(cy + Math.sin(angle) * (outerR * 0.84)),
      };
    });
  }

  return out;
}

function pipelineColumnForNode(node: TopologyNodeLike, coordinatorId: string): number {
  const roles = (node.roles ?? []).map((r) => r.toLowerCase());
  if (roles.includes("architect") || node.node_id === coordinatorId) return 0;
  if (roles.includes("coder")) return 1;
  if (roles.includes("critic")) return 2;
  return 3;
}

export function computePipelineLayout(
  nodes: readonly TopologyNodeLike[],
  coordinatorId: string,
  originX = 180,
  originY = 170,
  colGap = 350,
  rowGap = 245,
): NodePositionMap {
  const out: NodePositionMap = {};
  if (nodes.length === 0) return out;

  const effCoord = coordinatorId || findCoordinatorId(nodes);
  const cols: TopologyNodeLike[][] = [[], [], [], []];
  for (const node of nodes) {
    cols[pipelineColumnForNode(node, effCoord)].push(node);
  }
  const nonEmptyCols = cols.filter((col) => col.length > 0);
  const maxRows = Math.max(1, ...nonEmptyCols.map((c) => c.length));

  nonEmptyCols.forEach((col, colIdx) => {
    const totalColHeight = (col.length - 1) * rowGap;
    const maxHeight = (maxRows - 1) * rowGap;
    const yStart = originY + (maxHeight - totalColHeight) / 2;
    col.forEach((node, rowIdx) => {
      out[node.node_id] = {
        x: Math.round(originX + colIdx * colGap),
        y: Math.round(yStart + rowIdx * rowGap),
      };
    });
  });

  return out;
}

export function loadNodePositions(
  storage: Pick<StorageLike, "getItem"> | null | undefined,
  key = TOPOLOGY_POSITIONS_KEY,
): NodePositionMap {
  if (!storage) return {};
  try {
    const raw = storage.getItem(key);
    if (!raw) return {};
    const parsed = JSON.parse(raw) as unknown;
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return {};
    const clean: NodePositionMap = {};
    for (const [id, val] of Object.entries(parsed as Record<string, unknown>)) {
      if (!val || typeof val !== "object") continue;
      const pos = val as Record<string, unknown>;
      const x = Number(pos.x);
      const y = Number(pos.y);
      if (Number.isFinite(x) && Number.isFinite(y)) {
        clean[id] = { x, y };
      }
    }
    return clean;
  } catch {
    return {};
  }
}

export function saveNodePositions(
  storage: Pick<StorageLike, "setItem"> | null | undefined,
  positions: NodePositionMap,
  key = TOPOLOGY_POSITIONS_KEY,
): void {
  if (!storage) return;
  try {
    const clean: NodePositionMap = {};
    for (const [id, pos] of Object.entries(positions)) {
      if (pos && Number.isFinite(pos.x) && Number.isFinite(pos.y)) {
        clean[id] = { x: Math.round(pos.x), y: Math.round(pos.y) };
      }
    }
    storage.setItem(key, JSON.stringify(clean));
  } catch {
    // ignore quota / storage errors
  }
}

export function resolveNodeId(
  nodes: readonly TopologyNodeLike[],
  idHint?: string | null,
  nameHint?: string | null,
): string | null {
  const idClean = idHint?.trim();
  if (idClean) {
    const exact = nodes.find((n) => n.node_id === idClean);
    if (exact) return exact.node_id;
    const prefix = nodes.find((n) => n.node_id.startsWith(idClean));
    if (prefix) return prefix.node_id;
  }
  const nameClean = nameHint?.trim().toLowerCase();
  if (nameClean) {
    const byName = nodes.find(
      (n) =>
        n.name.toLowerCase() === nameClean ||
        (n.hostname && n.hostname.toLowerCase() === nameClean) ||
        n.node_id.slice(0, 8).toLowerCase() === nameClean,
    );
    if (byName) return byName.node_id;
  }
  return null;
}

export function inferTrafficType(event: TopologyTailEventLike): TrafficType | null {
  const explicit = event.traffic_type?.trim().toLowerCase();
  if (
    explicit === "inference" ||
    explicit === "mcp_call" ||
    explicit === "mcp_result" ||
    explicit === "pipeline_handoff" ||
    explicit === "critique_loop" ||
    explicit === "failover"
  ) {
    return explicit;
  }

  const kind = event.kind.toLowerCase();
  const msg = (event.message ?? "").toLowerCase();
  if (kind.includes("failover") || msg.includes("failover")) return "failover";
  if (kind === "mcp_dispatch" || (kind === "pipeline_tool" && event.status !== "ok" && event.status !== "error")) {
    return "mcp_call";
  }
  if (kind === "mcp_result" || kind === "pipeline_tool") return "mcp_result";
  if (kind === "pipeline_stage") return "pipeline_handoff";
  if (kind === "pipeline_status" && msg.includes("loop ")) return "critique_loop";
  if (kind.startsWith("inference")) return "inference";
  return null;
}

export function makeEdgeId(a: string, b: string): string {
  return a <= b ? `${a}::${b}` : `${b}::${a}`;
}

export function matchesTrafficFilter(trafficType: TrafficType, filter: TrafficFilter): boolean {
  if (filter === "all") return true;
  if (filter === "inference") return trafficType === "inference";
  if (filter === "mcp") return trafficType === "mcp_call" || trafficType === "mcp_result";
  return trafficType === "pipeline_handoff" || trafficType === "critique_loop" || trafficType === "failover";
}

function buildPulseLabel(event: TopologyTailEventLike, trafficType: TrafficType): string {
  const tool = event.tool_name || event.tool;
  const lat = event.latency_ms != null ? `${Math.round(event.latency_ms)}ms` : "";
  if (trafficType === "mcp_call" || trafficType === "mcp_result") {
    const base = tool || "mcp";
    if (event.status === "approval_required") return `${base} · approval`;
    return lat ? `${base} ${lat}` : base;
  }
  if (trafficType === "inference") {
    const model = event.model || "inference";
    return lat ? `${model} ${lat}` : model;
  }
  if (trafficType === "critique_loop") {
    const iterMatch = event.message?.match(/Iter\s+\d+\/\d+|\(\d+\/\d+\)/i);
    if (event.stage_id && iterMatch) return `${event.stage_id} ${iterMatch[0]}`;
    return event.stage_id ? `critique -> ${event.stage_id}` : "critique loop";
  }
  if (trafficType === "pipeline_handoff") {
    if (event.stage_id && event.model) return `${event.stage_id} · ${event.model}`;
    return event.stage_id || "stage handoff";
  }
  return event.stage_id ? `failover (${event.stage_id})` : "failover";
}

export function mapTailEventToPulse(
  event: TopologyTailEventLike,
  nodes: readonly TopologyNodeLike[],
  coordinatorId: string,
  nowMs: number,
): TopologyPulse | null {
  if (nodes.length === 0) return null;
  const trafficType = inferTrafficType(event);
  if (!trafficType) return null;

  const fallbackCoord = coordinatorId || findCoordinatorId(nodes);
  const sourceId =
    resolveNodeId(nodes, event.source_node_id, event.source_node) ?? fallbackCoord;
  const targetId =
    resolveNodeId(nodes, event.target_node_id, event.target_node) ?? fallbackCoord;

  if (!sourceId || !targetId) return null;

  const approvalRequired = event.status === "approval_required";
  const ttl = approvalRequired
    ? APPROVAL_PULSE_TTL_MS
    : trafficType === "failover"
      ? FAILOVER_PULSE_TTL_MS
      : DEFAULT_PULSE_TTL_MS;

  return {
    id: `${event.seq}-${event.kind}-${nowMs}`,
    seq: event.seq,
    edgeId: makeEdgeId(sourceId, targetId),
    sourceId,
    targetId,
    trafficType,
    label: buildPulseLabel(event, trafficType),
    model: event.model ?? undefined,
    toolName: event.tool_name ?? event.tool ?? undefined,
    latencyMs: event.latency_ms ?? null,
    status: event.status,
    approvalRequired,
    createdAt: nowMs,
    expiresAt: nowMs + ttl,
  };
}

export function pruneExpiredPulses(
  pulses: readonly TopologyPulse[],
  nowMs: number,
  maxPulses = MAX_ACTIVE_PULSES,
): TopologyPulse[] {
  const live = pulses.filter((p) => p.expiresAt > nowMs);
  if (live.length <= maxPulses) return live;
  return live.slice(live.length - maxPulses);
}

function normalizeTailscalePath(raw?: string | null): "direct" | "relay" | "unknown" {
  const lower = (raw ?? "").toLowerCase();
  if (lower === "direct") return "direct";
  if (lower === "relay") return "relay";
  return "unknown";
}

export function buildTopologyEdges(
  nodes: readonly TopologyNodeLike[],
  coordinatorId: string,
  activePulses: readonly TopologyPulse[],
): TopologyEdge[] {
  if (nodes.length === 0) return [];
  const effCoord = coordinatorId || findCoordinatorId(nodes);
  const nodeMap = new Map(nodes.map((n) => [n.node_id, n]));
  const activeEdgeIds = new Set(activePulses.map((p) => p.edgeId));
  const edgeMap = new Map<string, TopologyEdge>();

  for (const node of nodes) {
    if (node.node_id === effCoord) continue;
    const id = makeEdgeId(effCoord, node.node_id);
    const inFlight = (node.in_flight_requests ?? 0) > 0;
    edgeMap.set(id, {
      id,
      sourceId: effCoord,
      targetId: node.node_id,
      kind: "mesh",
      rttMs: node.rtt_ms ?? node.link_quality?.rtt_ms ?? null,
      tailscalePath: normalizeTailscalePath(node.tailscale_path),
      active: inFlight || activeEdgeIds.has(id),
    });
  }

  for (const pulse of activePulses) {
    if (pulse.sourceId === pulse.targetId) continue;
    if (!nodeMap.has(pulse.sourceId) || !nodeMap.has(pulse.targetId)) continue;
    const id = pulse.edgeId;
    if (!edgeMap.has(id)) {
      const targetNode = nodeMap.get(pulse.targetId);
      edgeMap.set(id, {
        id,
        sourceId: pulse.sourceId,
        targetId: pulse.targetId,
        kind: "peer",
        rttMs: targetNode?.rtt_ms ?? targetNode?.link_quality?.rtt_ms ?? null,
        tailscalePath: normalizeTailscalePath(targetNode?.tailscale_path),
        active: true,
      });
    } else {
      const existing = edgeMap.get(id)!;
      if (!existing.active) existing.active = true;
    }
  }

  return Array.from(edgeMap.values());
}

export function edgeCurveBias(edge: Pick<TopologyEdge, "kind">, index: number): number {
  const safeIdx = Number.isFinite(index) ? index : 0;
  return (edge.kind === "peer" ? 42 : 22) * (safeIdx % 2 === 0 ? 1 : -1);
}

export function computeBezierPath(
  from: NodePosition,
  to: NodePosition,
  curveBias = 28,
): { d: string; midX: number; midY: number; ctrlX: number; ctrlY: number } {
  if (!isFinitePos(from) || !isFinitePos(to)) {
    return { d: "M 0 0 Q 0 0 0 0", midX: 0, midY: 0, ctrlX: 0, ctrlY: 0 };
  }
  const dx = to.x - from.x;
  const dy = to.y - from.y;
  const dist = Math.hypot(dx, dy);
  if (!Number.isFinite(dist) || dist < 0.001) {
    const mx = from.x;
    const my = from.y;
    return { d: `M ${mx} ${my} Q ${mx} ${my} ${mx} ${my}`, midX: mx, midY: my, ctrlX: mx, ctrlY: my };
  }
  const safeBias = Number.isFinite(curveBias) && curveBias !== 0 ? Math.sign(curveBias) : 1;
  const nx = -dy / dist;
  const ny = dx / dist;
  const curve = Math.min(54, Math.max(18, dist * 0.12)) * safeBias;
  const ctrlX = (from.x + to.x) / 2 + nx * curve;
  const ctrlY = (from.y + to.y) / 2 + ny * curve;
  const midX = 0.25 * from.x + 0.5 * ctrlX + 0.25 * to.x;
  const midY = 0.25 * from.y + 0.5 * ctrlY + 0.25 * to.y;
  return {
    d: `M ${from.x} ${from.y} Q ${ctrlX} ${ctrlY} ${to.x} ${to.y}`,
    midX,
    midY,
    ctrlX,
    ctrlY,
  };
}

export function evaluateQuadPoint(
  from: NodePosition,
  ctrl: NodePosition,
  to: NodePosition,
  t: number,
): NodePosition {
  if (!isFinitePos(from) || !isFinitePos(ctrl) || !isFinitePos(to)) {
    return { x: 0, y: 0 };
  }
  const clamped = Number.isFinite(t) ? Math.max(0, Math.min(1, t)) : 0;
  const u = 1 - clamped;
  return {
    x: u * u * from.x + 2 * u * clamped * ctrl.x + clamped * clamped * to.x,
    y: u * u * from.y + 2 * u * clamped * ctrl.y + clamped * clamped * to.y,
  };
}
