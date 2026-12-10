import { memo, useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  assimilateStatus,
  getAdminKey,
  listMcpUpstreams,
  listNodes,
  refreshMcpUpstream,
  releaseAssimilate,
  requestNodeTriage,
  streamSwarmTail,
  testNodeInference,
  toggleNodeDrain,
  updateNodeSettings,
  type AssimilateStatus,
  type McpUpstreamStatus,
  type NodeGpu,
  type NodeInfo,
  type NodeProbeResult,
  type SwarmTailEvent,
  type TriageReport,
} from "../lib/api";
import { useCommandPalette, useWorkspace } from "../lib/store";
import {
  buildTopologyEdges,
  computeBezierPath,
  computePipelineLayout,
  computeRadialLayout,
  edgeCurveBias,
  evaluateQuadPoint,
  findCoordinatorId,
  formatNicRate,
  formatWatts,
  latencyBadge,
  isFinitePos,
  isLocalNicBottleneck,
  loadNodePositions,
  matchesTrafficFilter,
  mapTailEventToPulse,
  nicLoadLevel,
  nicTooltip,
  pooledVramLabel,
  thermalBadgeLabel,
  thermalBadgeLevel,
  NODE_CARD_HEIGHT,
  NODE_CARD_WIDTH,
  pruneExpiredPulses,
  saveNodePositions,
  type NicLoadLevel,
  type NodePosition,
  type NodePositionMap,
  type TopologyEdge,
  type TopologyPulse,
  type TrafficFilter,
  type TrafficType,
} from "../lib/topologyHelpers";
import { TactileSwitch } from "./TactileSwitch";
import {
  mergeUpstreamStatus,
  summarizeUpstreams,
  transportLabel,
  truncateError,
  upstreamStateLabel,
  upstreamStateTone,
  upstreamToolBadge,
} from "../lib/upstreamHelpers";

const THRASH_GUARD_MB = 1536;

/// The card reports the hottest card: a throttle flag on any GPU costs the node points.
function hottestGpu(gpus: NodeGpu[] | undefined): NodeGpu | undefined {
  if (!gpus || gpus.length === 0) return undefined;
  return gpus.reduce((best, gpu) => {
    if (gpu.thermally_throttled && !best.thermally_throttled) return gpu;
    if (best.thermally_throttled && !gpu.thermally_throttled) return best;
    return (gpu.temperature_c ?? -1) > (best.temperature_c ?? -1) ? gpu : best;
  });
}

function thermalPillClass(level: ReturnType<typeof thermalBadgeLevel>): string {
  if (level === "throttled") return "border-destructive/60 text-destructive";
  if (level === "hot") return "border-warning/60 text-warning";
  return "border-success/50 text-success";
}
const VRAM_SEGMENTS = 20;
const HOP_TICKER_LIMIT = 10;

const NIC_FILL_CLASS: Record<NicLoadLevel, string> = {
  idle: "bg-muted",
  moderate: "bg-success",
  busy: "bg-warning",
  saturated: "bg-destructive",
};

function colorVarForTraffic(type: TrafficType, approvalRequired = false): string {
  if (approvalRequired) return "rgb(var(--warning-rgb))";
  switch (type) {
    case "inference":
      return "rgb(var(--accent-rgb))";
    case "mcp_call":
    case "mcp_result":
      return "rgb(var(--success-rgb))";
    case "pipeline_handoff":
      return "rgb(var(--accent-rgb))";
    case "critique_loop":
      return "rgb(var(--warning-rgb))";
    case "failover":
      return "rgb(var(--destructive-rgb))";
  }
}

function trafficShortBadge(type: TrafficType): string {
  switch (type) {
    case "inference":
      return "INF";
    case "mcp_call":
      return "MCP->";
    case "mcp_result":
      return "<-MCP";
    case "pipeline_handoff":
      return "PIPE";
    case "critique_loop":
      return "LOOP";
    case "failover":
      return "FAIL";
  }
}

function reconcileNodes(prev: NodeInfo[], next: NodeInfo[]): NodeInfo[] {
  if (prev.length === next.length) {
    let allSame = true;
    for (let i = 0; i < next.length; i += 1) {
      if (JSON.stringify(prev[i]) !== JSON.stringify(next[i])) {
        allSame = false;
        break;
      }
    }
    if (allSame) return prev;
  }
  const prevById = new Map(prev.map((n) => [n.node_id, JSON.stringify(n)] as const));
  const prevNodeById = new Map(prev.map((n) => [n.node_id, n] as const));
  return next.map((item) => {
    const oldJson = prevById.get(item.node_id);
    if (oldJson && oldJson === JSON.stringify(item)) {
      return prevNodeById.get(item.node_id)!;
    }
    return item;
  });
}

function selfLoopPoint(center: NodePosition, t: number): NodePosition {
  if (!isFinitePos(center)) return { x: 0, y: 0 };
  const angle = -Math.PI * 0.8 + t * Math.PI * 1.6;
  const rx = 56;
  const ry = 42;
  return {
    x: center.x + Math.cos(angle) * rx,
    y: center.y - NODE_CARD_HEIGHT / 2 - 22 + Math.sin(angle) * ry,
  };
}

const TopologyEdgeLayer = memo(function TopologyEdgeLayer({
  edges,
  positions,
  failoverEdgeIds,
}: {
  edges: TopologyEdge[];
  positions: NodePositionMap;
  failoverEdgeIds: Set<string>;
}) {
  return (
    <g>
      {edges.map((edge, idx) => {
        const from = positions[edge.sourceId];
        const to = positions[edge.targetId];
        if (!isFinitePos(from) || !isFinitePos(to)) return null;
        const curveBias = edgeCurveBias(edge, idx);
        const { d, midX, midY } = computeBezierPath(from, to, curveBias);
        const isFailover = failoverEdgeIds.has(edge.id);
        const isRelay = edge.tailscalePath === "relay";
        const stroke = isFailover
          ? "rgb(var(--destructive-rgb))"
          : edge.active
            ? "rgb(var(--accent-rgb))"
            : "rgba(255,255,255,0.22)";
        const pathLabel =
          edge.tailscalePath === "direct"
            ? "Direct"
            : edge.tailscalePath === "relay"
              ? "Relay"
              : "Path?";
        const rttLabel =
          edge.rttMs != null && Number.isFinite(edge.rttMs)
            ? `${Math.round(edge.rttMs)}ms`
            : "—";

        return (
          <g key={edge.id}>
            <path
              d={d}
              fill="none"
              stroke={stroke}
              strokeWidth={isFailover || edge.active ? 2.2 : 1.4}
              strokeOpacity={isFailover ? 0.95 : edge.active ? 0.85 : 0.55}
              strokeDasharray={isFailover ? "6 4" : isRelay ? "5 5" : undefined}
            />
            <g transform={`translate(${midX}, ${midY})`}>
              <rect
                x={-52}
                y={-10}
                width={104}
                height={20}
                rx={10}
                fill="rgb(var(--recessed-rgb) / 0.92)"
                stroke={
                  isFailover
                    ? "rgb(var(--destructive-rgb) / 0.7)"
                    : edge.active
                      ? "rgb(var(--accent-rgb) / 0.65)"
                      : "rgba(255,255,255,0.14)"
                }
                strokeWidth={1}
              />
              <text
                x={0}
                y={3.5}
                textAnchor="middle"
                className="metric-num"
                fontSize={10}
                fill="rgb(var(--foreground-rgb))"
              >
                {rttLabel} · {pathLabel}
              </text>
            </g>
          </g>
        );
      })}
    </g>
  );
});

const TrafficPulseLayer = memo(function TrafficPulseLayer({
  pulses,
  edges,
  positions,
}: {
  pulses: TopologyPulse[];
  edges: TopologyEdge[];
  positions: NodePositionMap;
}) {
  const [nowMs, setNowMs] = useState(() => Date.now());
  const pulseCount = pulses.length;

  useEffect(() => {
    if (pulseCount === 0) return;
    let rafId = 0;
    let mounted = true;
    const tick = () => {
      if (!mounted) return;
      setNowMs(Date.now());
      rafId = window.requestAnimationFrame(tick);
    };
    rafId = window.requestAnimationFrame(tick);
    return () => {
      mounted = false;
      window.cancelAnimationFrame(rafId);
    };
  }, [pulseCount]);

  if (pulseCount === 0) return null;

  const edgeEntryMap = new Map(edges.map((e, i) => [e.id, { edge: e, index: i }] as const));

  return (
    <g className="pointer-events-none">
      {pulses.map((pulse) => {
        const from = positions[pulse.sourceId];
        const to = positions[pulse.targetId];
        if (!isFinitePos(from) || !isFinitePos(to)) return null;

        const duration = Math.max(900, pulse.expiresAt - pulse.createdAt);
        const progress = Math.max(0, Math.min(1, ((nowMs - pulse.createdAt) % 1400) / 1400));
        const fade = Math.max(0.25, Math.min(1, (pulse.expiresAt - nowMs) / (duration * 0.4)));
        const stroke = colorVarForTraffic(pulse.trafficType, pulse.approvalRequired);

        let pt: NodePosition;
        if (pulse.sourceId === pulse.targetId) {
          pt = selfLoopPoint(from, progress);
        } else {
          const entry = edgeEntryMap.get(pulse.edgeId);
          const edge = entry?.edge;
          const edgeFrom = edge ? positions[edge.sourceId] : from;
          const edgeTo = edge ? positions[edge.targetId] : to;
          if (!isFinitePos(edgeFrom) || !isFinitePos(edgeTo)) return null;
          const curveBias = edge ? edgeCurveBias(edge, entry.index) : 22;
          const bez = computeBezierPath(edgeFrom, edgeTo, curveBias);
          const t = edge && pulse.sourceId !== edge.sourceId ? 1 - progress : progress;
          pt = evaluateQuadPoint(edgeFrom, { x: bez.ctrlX, y: bez.ctrlY }, edgeTo, t);
        }
        if (!isFinitePos(pt)) return null;

        const pillWidth = Math.min(168, Math.max(70, pulse.label.length * 6.4 + 20));

        return (
          <g key={pulse.id} opacity={fade}>
            {pulse.sourceId === pulse.targetId && (
              <ellipse
                cx={from.x}
                cy={from.y - NODE_CARD_HEIGHT / 2 - 22}
                rx={56}
                ry={42}
                fill="none"
                stroke={stroke}
                strokeWidth={1.5}
                strokeDasharray="4 3"
                opacity={0.5}
              />
            )}
            <circle cx={pt.x} cy={pt.y} r={9} fill={stroke} opacity={0.22} />
            <circle cx={pt.x} cy={pt.y} r={4.5} fill={stroke} />
            <g transform={`translate(${pt.x}, ${pt.y - 16})`}>
              <rect
                x={-pillWidth / 2}
                y={-9}
                width={pillWidth}
                height={18}
                rx={4}
                fill="rgb(var(--recessed-rgb) / 0.94)"
                stroke={stroke}
                strokeWidth={1}
              />
              <text
                x={0}
                y={3}
                textAnchor="middle"
                fontSize={9.5}
                className="metric-num"
                fill="rgb(var(--foreground-rgb))"
              >
                {pulse.label.length > 24 ? `${pulse.label.slice(0, 23)}…` : pulse.label}
              </text>
            </g>
          </g>
        );
      })}
    </g>
  );
});

const TopologyNodeCard = memo(function TopologyNodeCard({
  node,
  pos,
  isCoordinator,
  selected,
  approvalActive,
  onPointerDown,
}: {
  node: NodeInfo;
  pos: NodePosition;
  isCoordinator: boolean;
  selected: boolean;
  approvalActive: boolean;
  onPointerDown: (e: React.PointerEvent<HTMLDivElement>, nodeId: string) => void;
}) {
  const opState = (
    node.state ?? (node.draining ? "draining" : node.healthy ? "online" : "degraded")
  ).toLowerCase();
  const ledCls =
    opState === "online"
      ? "led-dot-success"
      : opState === "draining"
        ? "led-dot-warn"
        : "led-dot-danger";

  const vramTotalMb =
    node.vram_total_mb ??
    (node.vram_total_bytes != null ? Math.round(node.vram_total_bytes / (1024 * 1024)) : 0);
  const vramUsedMb =
    node.vram_used_mb ??
    (node.vram_used_bytes != null ? Math.round(node.vram_used_bytes / (1024 * 1024)) : 0);
  const vramFreeMb = node.vram_free_mb ?? Math.max(0, vramTotalMb - vramUsedMb);
  const vramPct = vramTotalMb > 0 ? Math.min(100, Math.round((vramUsedMb / vramTotalMb) * 100)) : 0;
  const filledSegments = vramTotalMb > 0 ? Math.round((vramPct / 100) * VRAM_SEGMENTS) : 0;
  const floorPct =
    vramTotalMb > 0
      ? Math.max(0, Math.min(85, ((vramTotalMb - THRASH_GUARD_MB) / vramTotalMb) * 100))
      : 85;
  const guarded = vramTotalMb > 0 && (vramPct > 85 || vramFreeMb <= THRASH_GUARD_MB);
  const segColor = guarded ? "bg-destructive" : vramPct > 68 ? "bg-warning" : "bg-success";

  const loadedModels = (node.models ?? []).filter((m) => m.loaded);
  const inFlight = node.in_flight_requests ?? 0;
  const nicSat =
    typeof node.nic?.saturation_percent === "number" &&
    Number.isFinite(node.nic.saturation_percent)
      ? Math.max(0, Math.min(100, node.nic.saturation_percent))
      : null;
  const nicLevel = nicLoadLevel(node.nic?.saturation_percent ?? null);
  const relayPath = (node.tailscale_path ?? "").toLowerCase() === "relay";
  const lanBusy = isLocalNicBottleneck(node.nic, node.tailscale_path);
  const mcpCount = node.mcp_tools?.length ?? 0;
  const roles = node.roles ?? [];
  const pinnedModels = node.pinned_models ?? [];
  const tsIp = node.tailscale_ip || node.tailscale_ips?.[0] || node.address;
  const osLabel = (node.os || "linux").toLowerCase();
  const thermalGpu = hottestGpu(node.gpus);
  const thermalLevel = thermalBadgeLevel(thermalGpu);
  const thermalText = thermalBadgeLabel(thermalGpu);
  const watts = formatWatts(thermalGpu);
  const latency = latencyBadge(node.ewma_ttft_ms, node.ewma_tpot_ms);

  return (
    <div
      role="button"
      tabIndex={0}
      onPointerDown={(e) => onPointerDown(e, node.node_id)}
      style={{
        left: pos.x - NODE_CARD_WIDTH / 2,
        top: pos.y - NODE_CARD_HEIGHT / 2,
        width: NODE_CARD_WIDTH,
        minHeight: NODE_CARD_HEIGHT,
      }}
      className={`pointer-events-auto absolute select-none rounded-lg border bg-panel/95 p-2.5 text-left shadow-lg cursor-grab active:cursor-grabbing transition-shadow ${
        approvalActive
          ? "border-warning ring-2 ring-warning/50 animate-pulse"
          : selected
            ? "border-accent ring-2 ring-accent/40"
            : inFlight > 0
              ? "border-accent/80 shadow-[0_0_20px_rgb(var(--accent-rgb)/0.22)]"
              : "border-border hover:border-border-strong"
      }`}
    >
      {/* Header row */}
      <div className="flex items-center gap-1.5 min-w-0">
        <span className={`led-dot shrink-0 ${ledCls}`} title={`state: ${opState}`} />
        <span className="font-semibold text-xs text-foreground truncate">
          {node.hostname || node.name}
        </span>
        {isCoordinator && (
          <span className="pill px-1.5 py-0 text-[9px] border-accent/60 text-accent shrink-0">
            Coordinator
          </span>
        )}
        <span className="ml-auto pill px-1.5 py-0 text-[9px] text-muted uppercase shrink-0">
          {osLabel}
        </span>
      </div>

      {/* Subheader: IP + state + in-flight */}
      <div className="mt-1 flex items-center justify-between gap-1 text-[10px] text-muted metric-num">
        <span className="truncate">{tsIp}</span>
        <span className="shrink-0">
          {inFlight > 0 ? (
            <span className="text-accent font-semibold">{inFlight} active</span>
          ) : (
            <span>{opState}</span>
          )}
        </span>
      </div>

      {/* Capability/lock pills */}
      <div className="mt-1.5 flex flex-wrap gap-1">
        {node.lock_loaded_model && (
          <span className="pill px-1.5 py-0 text-[9px] border-accent/50 text-accent">
            Model Locked
          </span>
        )}
        {pinnedModels.length > 0 && (
          <span className="pill px-1.5 py-0 text-[9px] border-success/50 text-success">
            KV-Pinned
          </span>
        )}
        {node.circuit_open && (
          <span className="pill px-1.5 py-0 text-[9px] border-destructive/60 text-destructive">
            Circuit Open
          </span>
        )}
        {roles.map((role) => (
          <span key={role} className="pill px-1.5 py-0 text-[9px] text-foreground/85">
            {role}
          </span>
        ))}
        <span className="pill px-1.5 py-0 text-[9px] text-muted metric-num ml-auto">
          {mcpCount} MCP
        </span>
      </div>

      {/* Segmented VRAM Thrash-Guard meter */}
      <div className="mt-2">
        <div className="flex justify-between text-[10px] text-muted metric-num mb-0.5">
          <span>
            VRAM{" "}
            {vramTotalMb > 0 ? (
              <strong className="text-foreground font-medium">
                {(vramUsedMb / 1024).toFixed(1)}/{(vramTotalMb / 1024).toFixed(1)} GB
              </strong>
            ) : (
              "—"
            )}
          </span>
          {vramTotalMb > 0 && (
            <span className={guarded ? "text-destructive font-medium" : ""}>
              {vramPct}% {guarded ? "· GUARD" : ""}
            </span>
          )}
        </div>
        {vramTotalMb > 0 && (
          <div
            className="relative w-full h-2 bg-recessed rounded border border-border/80 p-[1px] flex gap-[1.5px]"
            title={`VRAM Thrash-Guard floor: 15% / ${THRASH_GUARD_MB} MB`}
          >
            {Array.from({ length: VRAM_SEGMENTS }).map((_, idx) => (
              <span
                key={idx}
                className={`flex-1 h-full rounded-[1px] ${
                  idx < filledSegments ? segColor : "bg-elevated/70"
                }`}
              />
            ))}
            <span
              aria-hidden="true"
              className="absolute top-0 bottom-0 w-[2px] bg-foreground/85 pointer-events-none"
              style={{ left: `${floorPct}%` }}
            />
          </div>
        )}
      </div>

      {/* Thermal / power: a driver throttle flag is a measurement, never a guess */}
      {(thermalGpu || latency) && (
        <div className="mt-1.5 flex items-center justify-between gap-1 text-[10px] metric-num">
          <span className="inline-flex items-center gap-1 min-w-0">
            <span className="uppercase tracking-wider text-muted shrink-0">GPU</span>
            {thermalGpu && (
              <>
                <span
                  className={`pill px-1 py-0 text-[9px] shrink-0 ${thermalPillClass(thermalLevel)}`}
                  title={
                    (thermalGpu.throttle_reasons ?? []).join(", ") ||
                    (thermalGpu.thermal_source ? `source ${thermalGpu.thermal_source}` : "no throttle reported")
                  }
                >
                  {thermalText}
                </span>
                <span className="text-muted truncate">{watts}</span>
              </>
            )}
          </span>
          {latency && <span className="shrink-0 text-muted truncate">{latency}</span>}
        </div>
      )}

      {/* NIC saturation: local LAN load, separate from the WireGuard path */}
      {node.nic && (
        <div className={`mt-1.5 ${relayPath ? "opacity-60" : ""}`}>
          <div className="flex items-center justify-between gap-1 text-[10px] text-muted metric-num">
            <span className="inline-flex items-center gap-1 min-w-0 truncate">
              <span className="uppercase tracking-wider shrink-0">NIC</span>
              <span className="text-foreground truncate">
                RX {formatNicRate(node.nic.rx_bps)} · TX {formatNicRate(node.nic.tx_bps)}
              </span>
            </span>
            <span className="shrink-0 inline-flex items-center gap-1">
              {relayPath && (
                <span className="pill px-1 py-0 text-[8px] border-warning/60 text-warning">relay</span>
              )}
              {lanBusy && (
                <span className="pill px-1 py-0 text-[8px] border-destructive/60 text-destructive">
                  LAN busy
                </span>
              )}
              {nicSat !== null && <span>{Math.round(nicSat)}%</span>}
            </span>
          </div>
          <div
            className="mt-0.5 h-1 w-full rounded bg-recessed overflow-hidden border border-border/60"
            title={nicTooltip(node.nic)}
          >
            <div
              className={`h-full ${NIC_FILL_CLASS[nicLevel]}`}
              style={{ width: `${nicSat ?? 0}%` }}
            />
          </div>
        </div>
      )}

      {/* Loaded models */}
      <div className="mt-2 pt-1.5 border-t border-border/60 text-[10px] truncate text-muted">
        {loadedModels.length > 0 ? (
          <span className="text-foreground font-mono">
            {loadedModels.map((m) => m.id).join(", ")}
          </span>
        ) : pinnedModels.length > 0 ? (
          <span className="font-mono">pinned: {pinnedModels.join(", ")}</span>
        ) : (
          <span>{(node.models ?? []).length} catalog model(s) idle</span>
        )}
      </div>
    </div>
  );
});

const TrafficLegendAndTicker = memo(function TrafficLegendAndTicker({
  filter,
  setFilter,
  hops,
  onOpenTrace,
}: {
  filter: TrafficFilter;
  setFilter: (f: TrafficFilter) => void;
  hops: TopologyPulse[];
  onOpenTrace: (traceId: string) => void;
}) {
  return (
    <div className="absolute bottom-3 left-3 z-20 w-80 max-w-[calc(100%-1.5rem)] rounded-lg border border-border bg-panel/92 backdrop-blur p-2.5 shadow-xl text-[11px]">
      <div className="flex items-center justify-between gap-2 mb-1.5">
        <span className="text-[10px] font-semibold uppercase tracking-wider text-muted">
          Live Traffic
        </span>
        <div className="flex items-center gap-1">
          {(["all", "inference", "mcp", "pipeline"] as const).map((key) => (
            <button
              key={key}
              type="button"
              onClick={() => setFilter(key)}
              className={`px-1.5 py-0.5 rounded text-[10px] capitalize ${
                filter === key
                  ? "bg-accent text-accent-ink font-semibold"
                  : "text-muted hover:text-foreground bg-recessed/70"
              }`}
            >
              {key}
            </button>
          ))}
        </div>
      </div>

      <div className="flex flex-wrap gap-x-2.5 gap-y-1 text-[10px] text-muted pb-1.5 border-b border-border/70">
        <span className="inline-flex items-center gap-1">
          <span className="w-2 h-2 rounded-full bg-accent" /> Inference
        </span>
        <span className="inline-flex items-center gap-1">
          <span className="w-2 h-2 rounded-full bg-success" /> MCP
        </span>
        <span className="inline-flex items-center gap-1">
          <span className="w-2 h-2 rounded-full bg-warning" /> Critique / Approval
        </span>
        <span className="inline-flex items-center gap-1">
          <span className="w-2 h-2 rounded-full bg-destructive" /> Failover
        </span>
      </div>

      <ul className="mt-1.5 space-y-1 max-h-36 overflow-y-auto">
        {hops.length === 0 ? (
          <li className="text-[10px] text-muted py-1">
            Listening on /api/swarm/tail for real cross-node hops...
          </li>
        ) : (
                      hops.map((hop) => (
              <li key={hop.id}>
                <button
                  type="button"
                  disabled={!hop.traceId}
                  onClick={() => {
                    if (hop.traceId) onOpenTrace(hop.traceId);
                  }}
                  title={hop.traceId ? "Open the trace waterfall for this hop" : "This hop has no trace id"}
                  className={`w-full flex items-center justify-between gap-2 text-[10px] metric-num text-left rounded px-1 py-0.5 ${
                    hop.traceId ? "hover:bg-elevated/70 hover:text-accent" : "cursor-default"
                  }`}
                >
                  <span className="inline-flex items-center gap-1.5 min-w-0">
                    <span
                      className="px-1 rounded text-[9px] font-semibold shrink-0"
                      style={{
                        color: colorVarForTraffic(hop.trafficType, hop.approvalRequired),
                        background: "rgb(var(--recessed-rgb))",
                      }}
                    >
                      {trafficShortBadge(hop.trafficType)}
                    </span>
                    <span className="truncate text-foreground">{hop.label}</span>
                  </span>
                  <span className="text-muted shrink-0">
                    {hop.latencyMs != null ? `${Math.round(hop.latencyMs)}ms` : hop.status}
                  </span>
                </button>
              </li>
            ))
        )}
      </ul>
    </div>
  );
});

const NodeInspectorPopover = memo(function NodeInspectorPopover({
  node,
  onClose,
  onRefreshNodes,
}: {
  node: NodeInfo;
  onClose: () => void;
  onRefreshNodes: () => void;
}) {
  const { dispatchTerminalAction, setTerminalCollapsed, setAssimilateOpen, pushToast, requestDiagnosis } = useWorkspace();
  const [drainBusy, setDrainBusy] = useState(false);
  const [lockBusy, setLockBusy] = useState(false);
  const [probing, setProbing] = useState(false);
  const [probeResult, setProbeResult] = useState<NodeProbeResult | null>(null);
  const [toolsExpanded, setToolsExpanded] = useState(false);
  const [triage, setTriage] = useState<TriageReport | null>(null);
  const [triageBusy, setTriageBusy] = useState(false);
  const [triageError, setTriageError] = useState("");
  const [upstreams, setUpstreams] = useState<McpUpstreamStatus[]>([]);
  const [upstreamError, setUpstreamError] = useState("");
  const [upstreamBusy, setUpstreamBusy] = useState<Record<string, boolean>>({});

  const label = node.hostname || node.name;
  const mcpTools = node.mcp_tools ?? [];
  const gpus = node.gpus ?? [];
  const inspectorLatency = latencyBadge(node.ewma_ttft_ms, node.ewma_tpot_ms);
  const isSelf = node.self === true;

  useEffect(() => {
    if (!isSelf || !getAdminKey()) return;
    let cancelled = false;
    void listMcpUpstreams()
      .then((res) => {
        if (cancelled) return;
        setUpstreams(res.upstreams ?? []);
        setUpstreamError("");
      })
      .catch((e: unknown) => {
        if (cancelled) return;
        setUpstreamError(e instanceof Error ? e.message : String(e));
      });
    return () => {
      cancelled = true;
    };
  }, [isSelf, node.node_id]);

  const handleUpstreamRefresh = async (name: string) => {
    setUpstreamBusy((prev) => ({ ...prev, [name]: true }));
    try {
      const res = await refreshMcpUpstream(name);
      setUpstreams((prev) => mergeUpstreamStatus(prev, res.upstream));
      pushToast({
        tone: res.upstream.state === "healthy" ? "success" : "warning",
        title: `Upstream ${name}: ${upstreamStateLabel(res.upstream.state)}`,
      });
    } catch (e) {
      pushToast({
        tone: "danger",
        title: `Refresh of upstream ${name} failed`,
        detail: e instanceof Error ? e.message : String(e),
      });
    } finally {
      setUpstreamBusy((prev) => ({ ...prev, [name]: false }));
    }
  };

  const handleDrain = async () => {
    setDrainBusy(true);
    try {
      const next = !node.draining;
      await toggleNodeDrain(node.node_id, next);
      onRefreshNodes();
      pushToast({
        tone: next ? "warning" : "success",
        title: `${label}: ${next ? "Draining enabled" : "Resumed"}`,
      });
    } catch (e) {
      pushToast({
        tone: "danger",
        title: `Failed to toggle drain on ${label}`,
        detail: e instanceof Error ? e.message : String(e),
      });
    } finally {
      setDrainBusy(false);
    }
  };

  const handleLock = async () => {
    setLockBusy(true);
    try {
      const next = !node.lock_loaded_model;
      await updateNodeSettings(node.node_id, { lock_loaded_model: next });
      onRefreshNodes();
      pushToast({
        tone: "info",
        title: `${label}: Model ${next ? "locked" : "unlocked"}`,
      });
    } catch (e) {
      pushToast({
        tone: "danger",
        title: `Failed to toggle model lock on ${label}`,
        detail: e instanceof Error ? e.message : String(e),
      });
    } finally {
      setLockBusy(false);
    }
  };

  const handleProbe = async () => {
    setProbing(true);
    try {
      const res = await testNodeInference(node.node_id, "Reply with OK and your hostname.");
      setProbeResult(res);
      pushToast({
        tone: res.ok ? "success" : "danger",
        title: res.ok
          ? `${label} inference OK (${res.latency_ms}ms)`
          : `${label} inference failed`,
        detail: res.model ? `model: ${res.model}` : res.error ?? undefined,
      });
    } catch (e) {
      pushToast({
        tone: "danger",
        title: `Inference test error on ${label}`,
        detail: e instanceof Error ? e.message : String(e),
      });
    } finally {
      setProbing(false);
    }
  };

  const handleOpenTerminal = () => {
    setTerminalCollapsed(false);
    dispatchTerminalAction({ kind: "new-tab", nodeId: node.node_id });
  };

  const handleTriage = async () => {
    if (!getAdminKey()) {
      setTriageError("Admin key required for fault triage.");
      return;
    }
    setTriageBusy(true);
    setTriageError("");
    try {
      const report = await requestNodeTriage(node.node_id);
      setTriage(report);
      pushToast({
        tone: "success",
        title: `${label}: triage from ${report.advisor_node}`,
        detail: `${report.sample_count} samples over ${Math.max(1, Math.round(report.window_ms / 1000))}s`,
      });
    } catch (e) {
      const message = e instanceof Error ? e.message : String(e);
      setTriageError(message);
      pushToast({ tone: "danger", title: `Triage failed on ${label}`, detail: message });
    } finally {
      setTriageBusy(false);
    }
  };

  const handleStageTriageCommand = () => {
    if (!triage) return;
    // Type the command into the node's terminal; the operator presses Enter.
    dispatchTerminalAction({
      kind: "stage-command",
      nodeId: node.node_id,
      command: triage.command,
    });
    pushToast({
      tone: "info",
      title: "Command staged in node terminal",
      detail: "Press Enter to run it.",
    });
  };

  return (
    <aside className="absolute top-14 right-3 z-20 w-80 max-w-[calc(100%-1.5rem)] rounded-lg border border-border-strong bg-panel/95 backdrop-blur p-3 shadow-2xl text-xs">
      <div className="flex items-start justify-between gap-2 pb-2 border-b border-border">
        <div className="min-w-0">
          <div className="font-semibold text-foreground truncate">{label}</div>
          <div className="text-[10px] text-muted metric-num truncate">
            {node.tailscale_ip || node.address} · {node.tailscale_path || "unknown"}
            {node.rtt_ms != null ? ` · ${Math.round(node.rtt_ms)}ms` : ""}
          </div>
        </div>
        <button
          type="button"
          onClick={onClose}
          className="btn px-1.5 py-0.5 text-[10px] text-muted hover:text-foreground"
          aria-label="Close node inspector"
        >
          ×
        </button>
      </div>

      <div className="mt-2.5 flex flex-wrap gap-1.5">
        <TactileSwitch
          pressed={Boolean(node.draining)}
          disabled={drainBusy}
          onClick={() => void handleDrain()}
          variant="warning"
          label={drainBusy ? "Saving..." : node.draining ? "Draining" : "Drain Node"}
          title="Drain / Pause Node"
        />
        <TactileSwitch
          pressed={Boolean(node.lock_loaded_model)}
          disabled={lockBusy}
          onClick={() => void handleLock()}
          variant="accent"
          label={lockBusy ? "Saving..." : node.lock_loaded_model ? "Model Locked" : "Lock Model"}
          title="Anti-Thrash model lock"
        />
      </div>

      <div className="mt-2.5 grid grid-cols-2 gap-1.5">
        <button
          type="button"
          onClick={handleOpenTerminal}
          className="btn px-2 py-1 text-[11px]"
        >
          Open Node Terminal
        </button>
        <button
          type="button"
          disabled={probing}
          onClick={() => void handleProbe()}
          className="btn btn-primary px-2 py-1 text-[11px]"
        >
          {probing ? "Testing..." : "Test Inference"}
        </button>
        <button
          type="button"
          onClick={() => setAssimilateOpen(true)}
          className="btn col-span-2 px-2 py-1 text-[11px]"
          title="Pool this node's VRAM with peers over llama.cpp RPC"
        >
          Assimilate
        </button>
      </div>

      <div className="mt-2.5 rounded border border-border/70 bg-recessed/70 p-2 text-[10px]">
        <div className="flex items-center justify-between gap-2">
          <span className="uppercase tracking-wider text-muted">Thermal / power</span>
          {inspectorLatency && (
            <span className="text-muted metric-num shrink-0">{inspectorLatency}</span>
          )}
        </div>
        {gpus.length === 0 ? (
          <p className="mt-1 text-muted">No GPU telemetry reported.</p>
        ) : (
          <ul className="mt-1 space-y-1">
            {gpus.map((gpu) => {
              const level = thermalBadgeLevel(gpu);
              return (
                <li key={gpu.index} className="flex items-center justify-between gap-2 metric-num">
                  <span className="truncate text-foreground">
                    GPU {gpu.index}
                    {gpu.name ? ` · ${gpu.name}` : ""}
                  </span>
                  <span className="shrink-0 inline-flex items-center gap-1">
                    <span className={`pill px-1 py-0 text-[9px] ${thermalPillClass(level)}`}>
                      {thermalBadgeLabel(gpu)}
                    </span>
                    <span className="text-muted">{formatWatts(gpu)}</span>
                  </span>
                </li>
              );
            })}
          </ul>
        )}
      </div>

      {probeResult && (
        <div
          className={`mt-2 rounded border p-2 text-[10px] metric-num ${
            probeResult.ok
              ? "border-success/50 bg-success/10 text-foreground"
              : "border-destructive/60 bg-destructive/10 text-destructive"
          }`}
        >
          <div className="font-semibold">
            {probeResult.ok ? `OK · ${probeResult.latency_ms}ms` : "Probe Failed"}
            {probeResult.model ? ` · ${probeResult.model}` : ""}
          </div>
          <div className="mt-0.5 text-muted break-words line-clamp-3">
            {probeResult.output || probeResult.error || "no output"}
          </div>
        </div>
      )}

      <div className="mt-2.5 pt-2 border-t border-border/70">
        <button
          type="button"
          onClick={() => setToolsExpanded((v) => !v)}
          className="w-full flex items-center justify-between text-[11px] font-medium text-foreground hover:text-accent"
        >
          <span>Inspect MCP Tools ({mcpTools.length})</span>
          <span>{toolsExpanded ? "▾" : "▸"}</span>
        </button>
        {toolsExpanded && (
          <ul className="mt-1.5 space-y-1 max-h-44 overflow-y-auto pr-0.5">
            {mcpTools.length === 0 ? (
              <li className="text-[10px] text-muted">No advertised MCP tools on this node.</li>
            ) : (
              mcpTools.map((t) => (
                <li
                  key={`${t.server}:${t.name}`}
                  className="rounded border border-border/70 bg-recessed/70 p-1.5 text-[10px]"
                >
                  <div className="flex items-center justify-between gap-1 flex-wrap">
                    <span className="font-mono text-foreground truncate">{t.name}</span>
                    <span className="inline-flex items-center gap-1 shrink-0">
                      {upstreamToolBadge(t) && (
                        <span
                          className="pill px-1 py-0 text-[9px] border-accent/45 text-accent"
                          title="Served by an external MCP upstream"
                        >
                          {upstreamToolBadge(t)}
                        </span>
                      )}
                      <span
                        className={`pill px-1 py-0 text-[9px] ${
                          t.permission_tier === "restricted"
                            ? "border-destructive/60 text-destructive"
                            : t.permission_tier === "mutating"
                              ? "border-warning/60 text-warning"
                              : "border-success/50 text-success"
                        }`}
                      >
                        {t.permission_tier}
                      </span>
                    </span>
                  </div>
                  {t.description && (
                    <p className="mt-0.5 text-muted line-clamp-2">{t.description}</p>
                  )}
                </li>
              ))
            )}
          </ul>
        )}
      </div>

      {isSelf && (
        <div className="mt-2.5 pt-2 border-t border-border/70">
          <div className="flex items-center justify-between gap-2 flex-wrap">
            <span className="text-[10px] uppercase tracking-wider text-muted">
              External MCP Upstreams
            </span>
            <span className="text-[10px] text-muted metric-num">
              {summarizeUpstreams(upstreams).healthy} healthy ·{" "}
              {summarizeUpstreams(upstreams).tools} tools
            </span>
          </div>
          {upstreamError && (
            <p className="mt-1 text-[10px] text-destructive break-words">{upstreamError}</p>
          )}
          {upstreams.length === 0 ? (
            <p className="mt-1 text-[10px] text-muted">No external MCP upstreams configured.</p>
          ) : (
            <ul className="mt-1.5 space-y-1 max-h-44 overflow-y-auto pr-0.5">
              {upstreams.map((u) => {
                const tone = upstreamStateTone(u.state);
                const led =
                  tone === "success" ? "success" : tone === "warning" ? "warn" : "danger";
                const err = truncateError(u.last_error);
                return (
                  <li
                    key={u.name}
                    className="flex items-center gap-1.5 flex-wrap rounded border border-border/70 bg-recessed/70 px-1.5 py-1 text-[10px]"
                  >
                    <span className={`led-dot led-dot-${led}`} title={upstreamStateLabel(u.state)} />
                    <span className="font-medium text-foreground truncate">{u.name}</span>
                    <span className="pill px-1 py-0 text-[9px] text-muted border-border">
                      {u.prefix}_*
                    </span>
                    <span className="pill px-1 py-0 text-[9px] text-muted border-border">
                      {transportLabel(u.transport, u.active_transport)}
                    </span>
                    <span className="text-muted metric-num">{u.tool_count} tools</span>
                    <span
                      className={`text-[9px] ${
                        tone === "success"
                          ? "text-success"
                          : tone === "warning"
                            ? "text-warning"
                            : "text-destructive"
                      }`}
                    >
                      {upstreamStateLabel(u.state)}
                    </span>
                    {err && (
                      <span
                        className="text-destructive truncate max-w-[14rem]"
                        title={u.last_error ?? ""}
                      >
                        {err}
                      </span>
                    )}
                    <button
                      type="button"
                      disabled={Boolean(upstreamBusy[u.name])}
                      onClick={() => void handleUpstreamRefresh(u.name)}
                      className="btn ml-auto px-2 py-0.5 text-[10px]"
                      title={`Re-probe ${u.name} and refresh its tool catalog`}
                    >
                      {upstreamBusy[u.name] ? "…" : "Refresh"}
                    </button>
                  </li>
                );
              })}
            </ul>
          )}
        </div>
      )}

      <div className="mt-2.5 pt-2 border-t border-border/70">
        <div className="flex items-center justify-between gap-2">
          <span className="text-[10px] uppercase tracking-wider text-muted">Fault triage</span>
          <div className="flex items-center gap-1">
            <button
              type="button"
              onClick={() => requestDiagnosis({ nodeId: node.node_id, nodeName: label })}
              className="btn px-2 py-0.5 text-[10px] border-accent/50 text-accent"
              title="Run read-only connection, model, capacity and eligibility checks"
            >
              Diagnose this node
            </button>
            <button
              type="button"
              disabled={triageBusy}
              onClick={() => void handleTriage()}
              className="btn px-2 py-0.5 text-[10px]"
              title="Ask a healthy warm node to root-cause this node's telemetry window"
            >
              {triageBusy ? "Running…" : "Run Triage"}
            </button>
          </div>
        </div>
        {triageError && (
          <p className="mt-1 text-[10px] text-destructive break-words">{triageError}</p>
        )}
        {triage ? (
          <div className="mt-1.5 rounded border border-border/70 bg-recessed/70 p-2 text-[10px]">
            <div className="text-muted metric-num">
              advisor <span className="text-foreground font-medium">{triage.advisor_node}</span>
              {" · "}
              {triage.sample_count} samples · {Math.max(1, Math.round(triage.window_ms / 1000))}s
            </div>
            <p className="mt-1 text-foreground leading-snug break-words">{triage.hypothesis}</p>
            <code className="mt-1.5 block rounded bg-panel px-1.5 py-1 font-mono text-[10px] text-accent break-all">
              {triage.command}
            </code>
            <button
              type="button"
              onClick={handleStageTriageCommand}
              className="btn btn-primary mt-1.5 w-full px-2 py-1 text-[10px]"
              title="Open this node's terminal and type the command without running it"
            >
              Stage in Node Terminal
            </button>
          </div>
        ) : (
          !triageBusy &&
          !triageError && (
            <p className="mt-1 text-[10px] text-muted">
              Packs recent RTT, thermals, VRAM and NIC samples and asks a healthy warm node for a
              root cause.
            </p>
          )
        )}
      </div>
    </aside>
  );
});

export function SwarmTopologyView() {
  const { nodesRefreshToken, triggerNodesRefresh, pushToast, openTrace } = useWorkspace();
  const { commandPaletteOpen } = useCommandPalette();

  const [nodes, setNodes] = useState<NodeInfo[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState("");
  const [positions, setPositions] = useState<NodePositionMap>(() =>
    typeof localStorage !== "undefined" ? loadNodePositions(localStorage) : {},
  );
  const [viewport, setViewport] = useState({ x: 0, y: 0, scale: 1 });
  const [selectedNodeId, setSelectedNodeId] = useState<string | null>(null);
  const [pulses, setPulses] = useState<TopologyPulse[]>([]);
  const [hopTicker, setHopTicker] = useState<TopologyPulse[]>([]);
  const [filter, setFilter] = useState<TrafficFilter>("all");
  const [legendOpen, setLegendOpen] = useState(true);
  const [assimilate, setAssimilate] = useState<AssimilateStatus | null>(null);

  const containerRef = useRef<HTMLDivElement>(null);
  const nodesRef = useRef<NodeInfo[]>([]);
  nodesRef.current = nodes;
  const coordinatorId = useMemo(() => findCoordinatorId(nodes), [nodes]);
  const coordinatorIdRef = useRef(coordinatorId);
  coordinatorIdRef.current = coordinatorId;
  const positionsRef = useRef(positions);
  positionsRef.current = positions;
  const viewportRef = useRef(viewport);
  viewportRef.current = viewport;
  const lastSeqRef = useRef(0);
  const seenSeqRef = useRef<Set<number>>(new Set());
  const dragStateRef = useRef<{
    kind: "pan" | "node";
    nodeId?: string;
    startX: number;
    startY: number;
    origX: number;
    origY: number;
    moved: boolean;
  } | null>(null);

  const fetchNodes = useCallback(async () => {
    if (!getAdminKey()) {
      setError("Admin key required to inspect live swarm nodes.");
      setLoading(false);
      return;
    }
    try {
      const list = await listNodes();
      setNodes((prev) => reconcileNodes(prev, list));
      setError("");
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void fetchNodes();
    const timer = window.setInterval(() => void fetchNodes(), 1500);
    return () => window.clearInterval(timer);
  }, [fetchNodes, nodesRefreshToken]);

  // Active RPC cluster: poll the real endpoint, never cache a stale "active".
  useEffect(() => {
    if (!getAdminKey()) {
      setAssimilate(null);
      return;
    }
    let active = true;
    const poll = async () => {
      try {
        const next = await assimilateStatus();
        if (active) setAssimilate(next);
      } catch {
        if (active) setAssimilate(null);
      }
    };
    void poll();
    const timer = window.setInterval(() => void poll(), 5000);
    return () => {
      active = false;
      window.clearInterval(timer);
    };
  }, [nodesRefreshToken]);

  const handleReleaseCluster = useCallback(async () => {
    try {
      const next = await releaseAssimilate();
      setAssimilate(next);
      pushToast({ tone: "info", title: "RPC cluster released" });
      triggerNodesRefresh();
    } catch (e) {
      pushToast({
        tone: "danger",
        title: "Release failed",
        detail: e instanceof Error ? e.message : String(e),
      });
    }
  }, [pushToast, triggerNodesRefresh]);

  // Fill in missing positions for newly discovered nodes using radial layout
  useEffect(() => {
    if (nodes.length === 0) return;
    setPositions((prev) => {
      const missing = nodes.some((n) => !isFinitePos(prev[n.node_id]));
      if (!missing) return prev;
      const radial = computeRadialLayout(nodes, coordinatorId);
      const merged: NodePositionMap = { ...prev };
      for (const n of nodes) {
        if (!isFinitePos(merged[n.node_id]) && radial[n.node_id]) {
          merged[n.node_id] = radial[n.node_id];
        }
      }
      return merged;
    });
  }, [nodes, coordinatorId]);

  // Live SSE subscription to /api/swarm/tail with history deduplication & cleanup
  useEffect(() => {
    let active = true;
    let controller: AbortController | null = null;
    let retryTimer: number | null = null;
    let backoffMs = 800;

    const handleTailEvent = (ev: SwarmTailEvent) => {
      if (ev.seq && ev.seq <= lastSeqRef.current) return;
      if (ev.seq) {
        lastSeqRef.current = ev.seq;
      }
      if (ev.kind === "node_role_changed") {
        // The badge and radial layout follow the heartbeat; refresh at once.
        void fetchNodes();
      }
      const now = Date.now();
      const pulse = mapTailEventToPulse(ev, nodesRef.current, coordinatorIdRef.current, now);
      if (!pulse) return;
      if (!seenSeqRef.current.has(pulse.seq)) {
        seenSeqRef.current.add(pulse.seq);
        if (seenSeqRef.current.size > 400) {
          const oldest = seenSeqRef.current.values().next().value;
          if (oldest !== undefined) seenSeqRef.current.delete(oldest);
        }
        setHopTicker((prev) => [pulse, ...prev].slice(0, HOP_TICKER_LIMIT));
      }
      const isFresh = !ev.timestamp_ms || Math.abs(now - ev.timestamp_ms) <= 15_000;
      if (isFresh) {
        setPulses((prev) => pruneExpiredPulses([...prev, pulse], now));
      }
    };

    const connect = async () => {
      if (!active) return;
      controller = new AbortController();
      try {
        await streamSwarmTail(handleTailEvent, controller.signal);
        backoffMs = 800;
      } catch {
        // reconnect with backoff
      }
      if (!active) return;
      retryTimer = window.setTimeout(() => void connect(), backoffMs);
      backoffMs = Math.min(8000, backoffMs * 1.6);
    };

    void connect();
    return () => {
      active = false;
      controller?.abort();
      if (retryTimer !== null) window.clearTimeout(retryTimer);
      setPulses([]);
    };
  }, []);

  // Periodic pulse expiry pruning (runs only while active pulses exist)
  const hasPulses = pulses.length > 0;
  useEffect(() => {
    if (!hasPulses) return;
    const timer = window.setInterval(() => {
      setPulses((prev) => pruneExpiredPulses(prev, Date.now()));
    }, 250);
    const onVisibility = () => {
      if (document.visibilityState === "visible") {
        setPulses((prev) => pruneExpiredPulses(prev, Date.now()));
      }
    };
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [hasPulses]);

  // Escape key closes inspector popover unless a higher overlay (Command Palette) is open
  useEffect(() => {
    if (!selectedNodeId || commandPaletteOpen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setSelectedNodeId(null);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [selectedNodeId, commandPaletteOpen]);

  // Stable window pointer drag / pan listeners (never re-bound during zoom)
  useEffect(() => {
    const finishDrag = (cancelled: boolean) => {
      const drag = dragStateRef.current;
      if (!drag) return;
      dragStateRef.current = null;
      if (drag.kind === "node" && drag.nodeId) {
        if (!drag.moved && !cancelled) {
          setSelectedNodeId(drag.nodeId);
        } else if (drag.moved && typeof localStorage !== "undefined") {
          saveNodePositions(localStorage, positionsRef.current);
        }
      }
    };
    const onMove = (e: PointerEvent) => {
      const drag = dragStateRef.current;
      if (!drag) return;
      const dx = e.clientX - drag.startX;
      const dy = e.clientY - drag.startY;
      if (Math.hypot(dx, dy) > 4) drag.moved = true;
      if (drag.kind === "pan") {
        setViewport((v) => ({ ...v, x: drag.origX + dx, y: drag.origY + dy }));
      } else if (drag.nodeId) {
        const nodeId = drag.nodeId;
        const scale = Math.max(0.2, viewportRef.current.scale || 1);
        setPositions((prev) => ({
          ...prev,
          [nodeId]: {
            x: Math.round(drag.origX + dx / scale),
            y: Math.round(drag.origY + dy / scale),
          },
        }));
      }
    };
    const onUp = () => finishDrag(false);
    const onCancel = () => finishDrag(true);
    window.addEventListener("pointermove", onMove);
    window.addEventListener("pointerup", onUp);
    window.addEventListener("pointercancel", onCancel);
    window.addEventListener("blur", onCancel);
    return () => {
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("pointerup", onUp);
      window.removeEventListener("pointercancel", onCancel);
      window.removeEventListener("blur", onCancel);
    };
  }, []);

  const handleCanvasPointerDown = (e: React.PointerEvent<HTMLDivElement>) => {
    if (e.button !== 0 || e.target !== e.currentTarget) return;
    setSelectedNodeId(null);
    dragStateRef.current = {
      kind: "pan",
      startX: e.clientX,
      startY: e.clientY,
      origX: viewportRef.current.x,
      origY: viewportRef.current.y,
      moved: false,
    };
  };

  const handleNodePointerDown = useCallback(
    (e: React.PointerEvent<HTMLDivElement>, nodeId: string) => {
      e.stopPropagation();
      if (e.button !== 0) return;
      const cur = positionsRef.current[nodeId];
      const safeCur = isFinitePos(cur) ? cur : { x: 400, y: 300 };
      dragStateRef.current = {
        kind: "node",
        nodeId,
        startX: e.clientX,
        startY: e.clientY,
        origX: safeCur.x,
        origY: safeCur.y,
        moved: false,
      };
    },
    [],
  );

  useEffect(() => {
    const el = containerRef.current;
    if (!el) return;
    const onWheel = (e: WheelEvent) => {
      e.preventDefault();
      const rect = el.getBoundingClientRect();
      if (rect.width <= 0 || rect.height <= 0) return;
      const cx = e.clientX - rect.left;
      const cy = e.clientY - rect.top;
      setViewport((prev) => {
        const curScale = Number.isFinite(prev.scale) && prev.scale > 0 ? prev.scale : 1;
        const factor = e.deltaY < 0 ? 1.1 : 0.91;
        const nextScale = Math.max(0.45, Math.min(1.85, Number((curScale * factor).toFixed(3))));
        const ratio = nextScale / curScale;
        return {
          scale: nextScale,
          x: Math.round(cx - (cx - prev.x) * ratio),
          y: Math.round(cy - (cy - prev.y) * ratio),
        };
      });
    };
    el.addEventListener("wheel", onWheel, { passive: false });
    return () => el.removeEventListener("wheel", onWheel);
  }, []);

  const fitToView = useCallback(
    (overridePositions?: NodePositionMap) => {
      const rect = containerRef.current?.getBoundingClientRect();
      const map = overridePositions ?? positionsRef.current;
      const pts = nodes.map((n) => map[n.node_id]).filter(isFinitePos);
      if (!rect || rect.width < 40 || rect.height < 40 || pts.length === 0) {
        setViewport({ x: 0, y: 0, scale: 1 });
        return;
      }
      if (pts.length === 1) {
        setViewport({
          scale: 1,
          x: Math.round(rect.width / 2 - pts[0].x),
          y: Math.round(rect.height / 2 - pts[0].y),
        });
        return;
      }
      const minX = Math.min(...pts.map((p) => p.x - NODE_CARD_WIDTH / 2));
      const maxX = Math.max(...pts.map((p) => p.x + NODE_CARD_WIDTH / 2));
      const minY = Math.min(...pts.map((p) => p.y - NODE_CARD_HEIGHT / 2));
      const maxY = Math.max(...pts.map((p) => p.y + NODE_CARD_HEIGHT / 2));
      const contentW = Math.max(1, maxX - minX);
      const contentH = Math.max(1, maxY - minY);
      const scale = Math.max(
        0.5,
        Math.min(1.15, Math.min((rect.width - 100) / contentW, (rect.height - 120) / contentH)),
      );
      const centerX = (minX + maxX) / 2;
      const centerY = (minY + maxY) / 2;
      if (!Number.isFinite(scale) || !Number.isFinite(centerX) || !Number.isFinite(centerY)) {
        return;
      }
      setViewport({
        scale: Number(scale.toFixed(2)),
        x: Math.round(rect.width / 2 - centerX * scale),
        y: Math.round(rect.height / 2 - centerY * scale),
      });
    },
    [nodes],
  );

  const applyLayout = (mode: "radial" | "pipeline") => {
    const next =
      mode === "radial"
        ? computeRadialLayout(nodes, coordinatorId)
        : computePipelineLayout(nodes, coordinatorId);
    setPositions(next);
    if (typeof localStorage !== "undefined") saveNodePositions(localStorage, next);
    fitToView(next);
  };

  const visiblePulses = useMemo(
    () => pulses.filter((p) => matchesTrafficFilter(p.trafficType, filter)),
    [pulses, filter],
  );
  const visibleHops = useMemo(
    () => hopTicker.filter((p) => matchesTrafficFilter(p.trafficType, filter)),
    [hopTicker, filter],
  );
  const edges = useMemo(
    () => buildTopologyEdges(nodes, coordinatorId, visiblePulses),
    [nodes, coordinatorId, visiblePulses],
  );
  const failoverEdgeIds = useMemo(
    () => new Set(visiblePulses.filter((p) => p.trafficType === "failover").map((p) => p.edgeId)),
    [visiblePulses],
  );
  const approvalTargetNodeIds = useMemo(
    () => new Set(visiblePulses.filter((p) => p.approvalRequired).map((p) => p.targetId)),
    [visiblePulses],
  );
  const selectedNode = useMemo(
    () => nodes.find((n) => n.node_id === selectedNodeId) ?? null,
    [nodes, selectedNodeId],
  );

  return (
    <div
      ref={containerRef}
      onPointerDown={handleCanvasPointerDown}
      className="relative w-full h-full overflow-hidden bg-canvas select-none"
      style={{
        backgroundImage:
          "radial-gradient(rgba(255,255,255,0.06) 1px, transparent 1px)",
        backgroundSize: "24px 24px",
      }}
    >
      {/* Floating top toolbar */}
      <div className="absolute top-3 left-3 z-20 flex flex-wrap items-center gap-1.5 rounded-lg border border-border bg-panel/92 backdrop-blur px-2.5 py-1.5 shadow-lg">
        <span className="text-xs font-semibold text-foreground mr-1">Swarm Topology</span>
        <span className="pill px-1.5 py-0 text-[10px] metric-num text-muted">
          {nodes.length} node{nodes.length === 1 ? "" : "s"}
        </span>
        <button type="button" onClick={() => fitToView()} className="btn px-2 py-0.5 text-[11px]">
          Fit to View
        </button>
        <button
          type="button"
          onClick={() => applyLayout("radial")}
          className="btn px-2 py-0.5 text-[11px]"
        >
          Radial Layout
        </button>
        <button
          type="button"
          onClick={() => applyLayout("pipeline")}
          className="btn px-2 py-0.5 text-[11px]"
        >
          Pipeline Layout
        </button>
        <span className="pill px-1.5 py-0 text-[10px] metric-num text-muted min-w-[3.2rem] text-center">
          {Math.round(viewport.scale * 100)}%
        </span>
        <button
          type="button"
          onClick={() => {
            triggerNodesRefresh();
            pushToast({ tone: "info", title: "Refreshing swarm topology" });
          }}
          className="btn px-2 py-0.5 text-[11px]"
        >
          Refresh
        </button>
        <TactileSwitch
          pressed={legendOpen}
          onClick={() => setLegendOpen((o) => !o)}
          label="Traffic"
          size="xs"
        />
      </div>

      {/* Active RPC cluster indicator: pooled VRAM, participants, one-click release */}
      {assimilate && assimilate.state !== "idle" && (
        <div className="absolute top-3 right-3 z-20 flex flex-wrap items-center gap-2 rounded-lg border border-success/50 bg-panel/95 backdrop-blur px-2.5 py-1.5 shadow-lg text-[11px]">
          <span className="led-dot led-dot-success shrink-0" />
          <span className="font-semibold text-foreground">RPC {assimilate.state}</span>
          <span className="pill px-1.5 py-0 text-[10px] metric-num text-muted truncate max-w-[10rem]">
            {assimilate.model ?? "—"}
          </span>
          <span className="text-muted metric-num">
            pooled {pooledVramLabel(assimilate.pooled_vram_bytes)}
          </span>
          <span className="text-muted metric-num">{assimilate.workers.length} worker(s)</span>
          <button
            type="button"
            onClick={() => void handleReleaseCluster()}
            className="btn px-1.5 py-0.5 text-[10px] border-destructive/60 text-destructive"
            title="Stop rpc-server and llama-server, then un-drain the workers"
          >
            Release Cluster
          </button>
        </div>
      )}

      {loading && nodes.length === 0 ? (
        <div className="w-full h-full flex items-center justify-center text-xs text-muted">
          Loading swarm nodes...
        </div>
      ) : error && nodes.length === 0 ? (
        <div className="w-full h-full flex items-center justify-center p-6">
          <div className="panel p-4 max-w-md text-center space-y-2">
            <div className="text-sm font-semibold text-foreground">Topology Unavailable</div>
            <p className="text-xs text-muted">{error}</p>
            <button
              type="button"
              onClick={() => void fetchNodes()}
              className="btn btn-primary px-3 py-1 text-xs"
            >
              Retry
            </button>
          </div>
        </div>
      ) : (
        <div
          className="absolute top-0 left-0 origin-top-left pointer-events-none"
          style={{
            transform: `translate(${viewport.x}px, ${viewport.y}px) scale(${viewport.scale})`,
            width: 2400,
            height: 1600,
          }}
        >
          <svg
            width={2400}
            height={1600}
            viewBox="0 0 2400 1600"
            className="absolute inset-0 pointer-events-none overflow-visible"
          >
            <TopologyEdgeLayer
              edges={edges}
              positions={positions}
              failoverEdgeIds={failoverEdgeIds}
            />
            <TrafficPulseLayer
              pulses={visiblePulses}
              edges={edges}
              positions={positions}
            />
          </svg>

          <div className="relative w-full h-full pointer-events-none">
            {nodes.map((node) => {
              const pos = positions[node.node_id];
              if (!pos) return null;
              return (
                <TopologyNodeCard
                  key={node.node_id}
                  node={node}
                  pos={pos}
                  isCoordinator={node.node_id === coordinatorId}
                  selected={node.node_id === selectedNodeId}
                  approvalActive={approvalTargetNodeIds.has(node.node_id)}
                  onPointerDown={handleNodePointerDown}
                />
              );
            })}
          </div>
        </div>
      )}

      {legendOpen && (
        <TrafficLegendAndTicker
          filter={filter}
          setFilter={setFilter}
          hops={visibleHops}
          onOpenTrace={openTrace}
        />
      )}

      {selectedNode && (
        <NodeInspectorPopover
          key={selectedNode.node_id}
          node={selectedNode}
          onClose={() => setSelectedNodeId(null)}
          onRefreshNodes={triggerNodesRefresh}
        />
      )}
    </div>
  );
}
