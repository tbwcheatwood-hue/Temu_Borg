// Node Management panel: real nodes from /api/nodes (admin key), trust toggles,
// segmented VRAM Thrash-Guard meters, tactile mechanical switches, and live fan-out.
import { memo, useCallback, useEffect, useRef, useState } from "react";
import { useWorkspace } from "../lib/store";
import { useTelemetrySocket } from "../lib/telemetrySocket";
import { TactileSwitch } from "./TactileSwitch";
import {
  addNode,
  ApiError,
  connectNode,
  disconnectNode,
  discoverTailscalePeers,
  formatGb,
  getAdminKey,
  getApiKey,
  listMcpUpstreams,
  listNodes,
  normalizePeerAddress,
  reconnectNode,
  refreshMcpUpstream,
  removeNode,
  setTrust,
  testMultiNodeFanout,
  testNodeInference,
  toggleNodeDrain,
  updateNodeSettings,
  type FanoutTestResponse,
  type McpUpstreamStatus,
  type NodeInfo,
  type NodeProbeResult,
  type TailscaleDiscoveryResult,
} from "../lib/api";
import {
  mergeUpstreamStatus,
  summarizeUpstreams,
  transportLabel,
  truncateError,
  upstreamStateLabel,
  upstreamStateTone,
  upstreamToolBadge,
} from "../lib/upstreamHelpers";

const STATE_BADGE_CLASSES: Record<string, string> = {
  online: "text-success border-success/40 bg-success/10",
  draining: "text-warning border-warning/45 bg-warning/10",
  degraded: "text-destructive border-destructive/45 bg-destructive/10",
  reconnecting: "text-warning border-warning/45 bg-warning/10",
};

function transportKind(address: string, host?: string | null): "LAN" | "Tailscale" | "MagicDNS" {
  const name = (host ?? "").trim().toLowerCase();
  if (name.includes(".") && !/^\d{1,3}(\.\d{1,3}){3}$/.test(name) && !name.startsWith("[")) {
    return "MagicDNS";
  }
  const addr = address.toLowerCase();
  if (addr.startsWith("100.") || addr.startsWith("fd7a:")) return "Tailscale";
  return "LAN";
}

function activeTransport(node: NodeInfo): string | null {
  const endpoints = node.endpoints ?? [];
  if (endpoints.length < 2 && !node.tailscale_ip) return null;
  const active = endpoints.find((ep) => ep.active) ?? endpoints[0];
  if (!active && !node.address) return null;
  const address = active?.address ?? node.address;
  const kind = transportKind(address, active?.host);
  const rtt = node.link_quality?.rtt_ms ?? node.rtt_ms;
  return rtt != null ? `${kind} · ${Math.round(rtt)} ms` : kind;
}

const TIER_CLASSES: Record<string, string> = {
  read_only: "text-success border-success/35",
  mutating: "text-warning border-warning/35",
  restricted: "text-destructive border-destructive/35",
};

const VRAM_SEGMENTS = 20;
const THRASH_GUARD_MB = 1536;

function formatWhen(unix: number | null | undefined): string {
  if (!unix) return "—";
  return new Date(unix * 1000).toLocaleString();
}

const SegmentedVramMeter = memo(function SegmentedVramMeter({
  totalMb,
  usedMb,
  freeMb,
}: {
  totalMb: number;
  usedMb: number;
  freeMb: number;
}) {
  const pct = totalMb > 0 ? Math.min(100, Math.round((usedMb / totalMb) * 100)) : 0;
  const filledSegments = totalMb > 0 ? Math.round((pct / 100) * VRAM_SEGMENTS) : 0;
  // VRAM Thrash-Guard floor: max(15%, 1536 MB) reserved at the top end of capacity
  const floorPct =
    totalMb > 0
      ? Math.max(0, Math.min(85, ((totalMb - THRASH_GUARD_MB) / totalMb) * 100))
      : 85;
  const guarded = totalMb > 0 && (pct > 85 || freeMb <= THRASH_GUARD_MB);
  const tight = totalMb > 0 && !guarded && pct > 68;
  const activeColor = guarded
    ? "bg-destructive"
    : tight
      ? "bg-warning"
      : "bg-success";

  return (
    <div className="mt-1.5">
      <div className="flex justify-between items-center text-[10px] text-muted mb-1 metric-num">
        <span>
          VRAM{" "}
          {totalMb > 0 ? (
            <strong className="text-foreground font-medium">
              {usedMb}/{totalMb} MB ({pct}%)
            </strong>
          ) : (
            "—"
          )}
        </span>
        {totalMb > 0 && (
          <span className={guarded ? "text-destructive font-medium" : ""}>
            {freeMb} MB free {guarded ? "· GUARDED" : ""}
          </span>
        )}
      </div>
      {totalMb > 0 && (
        <div
          className="relative w-full h-2.5 bg-recessed rounded border border-border/80 p-0.5 flex gap-[2px]"
          title={`VRAM Thrash-Guard floor: 15% / ${THRASH_GUARD_MB} MB reserved`}
        >
          {Array.from({ length: VRAM_SEGMENTS }).map((_, idx) => (
            <span
              key={idx}
              className={`flex-1 h-full rounded-[1px] transition-colors ${
                idx < filledSegments ? activeColor : "bg-elevated/70"
              }`}
            />
          ))}
          <span
            aria-hidden="true"
            className="absolute top-0 bottom-0 w-[2px] bg-foreground/85 shadow-[0_0_4px_rgba(255,255,255,0.65)] pointer-events-none"
            style={{ left: `${floorPct}%` }}
          />
        </div>
      )}
    </div>
  );
});

const NodeRow = memo(function NodeRow({
  node,
  open,
  highlighted,
  onToggle,
  onTrust,
  onRevoke,
  onAcceptMove,
  onConnect,
  onDisconnect,
  onReconnect,
  onRemove,
  onDrainToggle,
  onLockToggle,
  onSaveRoles,
  onTestInference,
  probeResult,
  probing,
  drainBusy,
  lockBusy,
}: {
  node: NodeInfo;
  open: boolean;
  highlighted?: boolean;
  onToggle: () => void;
  onTrust: (id: string) => void;
  onRevoke: (id: string) => void;
  onAcceptMove: (id: string) => void;
  onConnect: (id: string) => void;
  onDisconnect: (id: string) => void;
  onReconnect: (id: string) => void;
  onRemove: (id: string) => void;
  onDrainToggle: (id: string, draining: boolean) => void;
  onLockToggle: (id: string, locked: boolean) => void;
  onSaveRoles: (id: string, roles: string[]) => void;
  onTestInference: (id: string) => void;
  probeResult?: NodeProbeResult;
  probing?: boolean;
  drainBusy?: boolean;
  lockBusy?: boolean;
}) {
  const [roleDraft, setRoleDraft] = useState("");
  const rowRef = useRef<HTMLLIElement>(null);
  const connState = (node.connection_state ?? "unknown").toLowerCase();
  const opState = (
    node.state ?? (node.draining ? "draining" : node.healthy ? "online" : "degraded")
  ).toLowerCase();
  const stateCls = STATE_BADGE_CLASSES[opState] ?? "text-muted border-border";
  const models = node.models ?? [];
  const loadedModels = models.filter((m) => m.loaded);
  const mcpTools = node.mcp_tools ?? [];
  const roles = node.roles ?? [];
  const vramTotalMb =
    node.vram_total_mb ??
    (node.vram_total_bytes ? Math.round(node.vram_total_bytes / (1024 * 1024)) : 0);
  const vramUsedMb =
    node.vram_used_mb ??
    (node.vram_used_bytes ? Math.round(node.vram_used_bytes / (1024 * 1024)) : 0);
  const vramFreeMb = node.vram_free_mb ?? Math.max(0, vramTotalMb - vramUsedMb);
  const tsIp = node.tailscale_ip ?? node.tailscale_ips?.[0] ?? null;
  const kvPinned = (node.pinned_models?.length ?? 0) > 0 || loadedModels.length > 0;

  useEffect(() => {
    if (highlighted && rowRef.current) {
      rowRef.current.scrollIntoView({ behavior: "smooth", block: "nearest" });
    }
  }, [highlighted]);

  const addRoleTag = (e: React.FormEvent) => {
    e.preventDefault();
    const tag = roleDraft.trim();
    if (!tag) return;
    if (!roles.includes(tag)) {
      onSaveRoles(node.node_id, [...roles, tag]);
    }
    setRoleDraft("");
  };

  return (
    <li
      ref={rowRef}
      className={`card ${highlighted ? "border-accent ring-1 ring-accent/40" : ""}`}
    >
      <div className="flex items-center gap-1.5 mb-1 flex-wrap">
        <span
          className={`dot ${opState === "online" && connState === "connected" ? "dot-on" : ""}`}
        />
        <span className="truncate font-medium text-foreground">
          {node.hostname || node.name || node.node_id.slice(0, 12)}
        </span>
        {node.os && (
          <span className="px-1.5 py-0.2 text-[10px] border border-border rounded text-muted uppercase">
            {node.os}
          </span>
        )}
        <span className={`px-1.5 py-0.2 text-[10px] border rounded ${stateCls}`}>{opState}</span>
        {connState === "reconnecting" && (
          <span
            className={`px-1.5 py-0.2 text-[10px] border rounded ${STATE_BADGE_CLASSES.reconnecting}`}
          >
            reconnecting
          </span>
        )}
        {kvPinned && (
          <span className="px-1.5 py-0.2 text-[9px] border border-success/40 bg-success/10 text-success rounded">
            KV-Pinned
          </span>
        )}
        {node.lock_loaded_model && (
          <span className="px-1.5 py-0.2 text-[9px] border border-accent/45 bg-accent/10 text-accent rounded">
            Model Locked
          </span>
        )}
        <span className="ml-auto text-[10px] text-muted">{node.trust}</span>
      </div>

      <div className="text-[10px] text-muted flex flex-wrap gap-x-2 metric-num">
        <span>{tsIp ? `Tailscale ${tsIp}` : `${node.address}:${node.api_port}`}</span>
        {activeTransport(node) && <span>{activeTransport(node)}</span>}
        {node.in_flight_requests != null && (
          <span>
            in-flight {node.in_flight_requests}/{node.max_concurrency ?? 1}
          </span>
        )}
        {node.link_quality?.rtt_ms != null && <span>{node.link_quality.rtt_ms.toFixed(1)} ms</span>}
      </div>

      <SegmentedVramMeter totalMb={vramTotalMb} usedMb={vramUsedMb} freeMb={vramFreeMb} />

      {/* Loaded models */}
      {loadedModels.length > 0 && (
        <div className="mt-1.5 flex flex-wrap gap-1">
          {loadedModels.map((m) => (
            <span
              key={m.id}
              className="px-1.5 py-0.5 text-[10px] rounded bg-recessed border border-border text-foreground truncate max-w-full font-mono"
              title={m.id}
            >
              warm: {m.id}
            </span>
          ))}
        </div>
      )}
      {models.length > loadedModels.length && (
        <div
          className="mt-1 text-[10px] text-muted truncate metric-num"
          title={models.map((m) => m.id).join(", ")}
        >
          {models.length} model{models.length === 1 ? "" : "s"} total
        </div>
      )}

      {/* Editable role tags */}
      <div className="mt-1.5 flex flex-wrap items-center gap-1">
        {roles.map((r) => (
          <span
            key={r}
            className="inline-flex items-center gap-1 px-1.5 py-0.5 text-[10px] rounded border border-border bg-elevated/60 text-foreground"
          >
            {r}
            <button
              type="button"
              onClick={() => onSaveRoles(node.node_id, roles.filter((x) => x !== r))}
              className="text-muted hover:text-destructive"
              title="Remove role"
            >
              ×
            </button>
          </span>
        ))}
        <form onSubmit={addRoleTag} className="inline-flex items-center gap-1">
          <input
            type="text"
            value={roleDraft}
            onChange={(e) => setRoleDraft(e.target.value)}
            placeholder="+role"
            className="field w-16 px-1 py-0.5 text-[10px]"
          />
        </form>
      </div>

      {/* Advertised MCP tools */}
      {mcpTools.length > 0 && (
        <div className="mt-1.5 flex flex-wrap gap-1">
          {mcpTools.slice(0, 6).map((t) => (
            <span key={`${t.server}-${t.name}`} className="inline-flex items-center gap-1">
              <span
                className={`px-1 py-0.5 text-[9px] rounded border ${TIER_CLASSES[t.permission_tier] ?? "border-border text-muted"}`}
                title={`${t.server}: ${t.description} (${t.permission_tier})`}
              >
                {t.name}
              </span>
              {upstreamToolBadge(t) && (
                <span
                  className="pill px-1 py-0 text-[9px] border-accent/45 text-accent"
                  title="Served by an external MCP upstream"
                >
                  {upstreamToolBadge(t)}
                </span>
              )}
            </span>
          ))}
          {mcpTools.length > 6 && (
            <span className="text-[9px] text-muted metric-num">+{mcpTools.length - 6} tools</span>
          )}
        </div>
      )}

      {connState === "reconnecting" ? (
        <div className="mt-1 text-[10px] text-warning">Reconnecting — probing saved addresses</div>
      ) : (
        node.last_error && <div className="mt-1 text-[10px] text-destructive">{node.last_error}</div>
      )}
      {node.pending_address && (
        <div className="mt-1 flex items-center gap-1 text-[11px] metric-num">
          <span className="text-muted">
            observed {node.pending_address}:{node.pending_api_port}
          </span>
          <button onClick={() => onAcceptMove(node.node_id)} className="btn px-2 py-0.5 text-[10px]">
            use this address
          </button>
        </div>
      )}

      {/* Tactile Mechanical Node Controls */}
      <div className="mt-2 flex flex-wrap gap-1.5">
        <TactileSwitch
          pressed={Boolean(node.draining)}
          disabled={Boolean(drainBusy)}
          variant="warning"
          onClick={() => onDrainToggle(node.node_id, !node.draining)}
          label={drainBusy ? "updating…" : node.draining ? "Draining (Resume)" : "Drain / Pause"}
          title="Stop routing new workloads to this node"
        />
        <TactileSwitch
          pressed={Boolean(node.lock_loaded_model)}
          disabled={Boolean(lockBusy)}
          variant="accent"
          onClick={() => onLockToggle(node.node_id, !node.lock_loaded_model)}
          label={lockBusy ? "saving…" : node.lock_loaded_model ? "Model Locked" : "Lock Model"}
          title="Pin currently loaded model in VRAM"
        />
        <button
          type="button"
          onClick={() => onTestInference(node.node_id)}
          disabled={probing}
          className="btn px-2 py-0.5 text-[10px]"
        >
          {probing ? "testing…" : "Test Inference"}
        </button>
      </div>

      {probeResult && (
        <div
          className={`mt-1.5 p-1.5 text-[10px] rounded border metric-num ${
            probeResult.ok ? "border-success/40 bg-success/10" : "border-destructive/40 bg-destructive/10"
          }`}
        >
          <div className="font-medium">
            {probeResult.ok ? "PASS" : "FAIL"} · {probeResult.latency_ms} ms
            {probeResult.tokens_per_sec != null ? ` · ${probeResult.tokens_per_sec} tok/s` : ""}
            {probeResult.model ? ` · ${probeResult.model}` : ""}
          </div>
          {probeResult.error ? (
            <div className="text-destructive mt-0.5">{probeResult.error}</div>
          ) : (
            <div className="text-muted mt-0.5 truncate">{probeResult.output}</div>
          )}
        </div>
      )}

      {!node.self && (
        <div className="mt-1.5 flex flex-wrap gap-1">
          {node.trust !== "trusted" && node.trust !== "paired" && node.trust !== "revoked" && (
            <button onClick={() => onTrust(node.node_id)} className="btn px-2 py-0.5 text-[10px]">
              trust
            </button>
          )}
          {connState !== "connected" && (
            <button onClick={() => onConnect(node.node_id)} className="btn px-2 py-0.5 text-[10px]">
              connect
            </button>
          )}
          {connState === "connected" && (
            <button onClick={() => onDisconnect(node.node_id)} className="btn px-2 py-0.5 text-[10px]">
              disconnect
            </button>
          )}
          {(connState === "disconnected" || connState === "unavailable" || connState === "connecting") && (
            <button onClick={() => onReconnect(node.node_id)} className="btn px-2 py-0.5 text-[10px]">
              reconnect
            </button>
          )}
          {(node.trust === "trusted" || node.trust === "paired") && (
            <button onClick={() => onRevoke(node.node_id)} className="btn px-2 py-0.5 text-[10px]">
              revoke
            </button>
          )}
          <button onClick={() => onRemove(node.node_id)} className="btn px-2 py-0.5 text-[10px] text-destructive">
            remove
          </button>
        </div>
      )}
      <div className="mt-1.5">
        <button onClick={onToggle} className="btn px-2 py-0.5 text-[10px]">
          {open ? "hide details" : "inspect"}
        </button>
      </div>
      {open && (
        <dl className="mt-2 space-y-1 text-[10px] text-muted metric-num border-t border-border pt-1.5">
          <div className="break-all">id {node.node_id}</div>
          <div>
            os {node.os || "—"} · {node.arch || "—"}
          </div>
          <div>
            heartbeat {formatWhen(node.last_heartbeat)} · seen {formatWhen(node.last_seen)}
          </div>
          {node.inference_url && <div className="break-all">inference {node.inference_url}</div>}
          {(node.endpoints ?? []).map((ep) => (
            <div key={`${ep.address}:${ep.api_port}`} className="truncate">
              {ep.active ? "active " : "path "}
              {ep.address}:{ep.api_port}
              {ep.network_type ? ` · ${ep.network_type}` : ""}
              {ep.interface ? ` (${ep.interface})` : ""}
            </div>
          ))}
          {(node.gpus ?? []).map((gpu) => (
            <div key={gpu.index}>
              gpu {gpu.index} {gpu.name || gpu.vendor || ""}{" "}
              {formatGb(gpu.vram_used_bytes ?? null)}/{formatGb(gpu.vram_total_bytes ?? null)}
            </div>
          ))}
          {mcpTools.map((t) => (
            <div key={`full-${t.server}-${t.name}`} className="truncate">
              mcp [{t.permission_tier}] {t.name} ({t.server})
              {t.upstream ? ` · upstream ${t.upstream}` : ""}
            </div>
          ))}
        </dl>
      )}
    </li>
  );
});

const ADD_ERROR_LABELS: Record<string, string> = {
  connection_refused: "Connection refused",
  connection_timed_out: "Connection timed out",
  auth_mismatch: "Auth / pairing mismatch",
  dns_error: "DNS error",
  subnet_denied: "Subnet blocked",
  unreachable: "Peer unreachable",
  invalid_response: "Invalid peer response",
};

export function NodeManagement() {
  const {
    activeActivity,
    nodeGridVisible,
    setNodeGridVisible,
    focusedNodeId,
    clearFocusedNode,
    nodesRefreshToken,
    pushToast,
  } = useWorkspace();

  const [nodes, setNodes] = useState<NodeInfo[] | null>(null);
  const [error, setError] = useState("");
  const [adding, setAdding] = useState(false);
  const [addAddress, setAddAddress] = useState("");
  const [addError, setAddError] = useState<{ category?: string; message: string } | null>(null);
  const [openId, setOpenId] = useState<string | null>(null);
  const [highlightedId, setHighlightedId] = useState<string | null>(null);
  const [autoDiscover, setAutoDiscover] = useState(false);
  const [discovering, setDiscovering] = useState(false);
  const [discoveryResult, setDiscoveryResult] = useState<TailscaleDiscoveryResult | null>(null);
  const [probingNode, setProbingNode] = useState<Record<string, boolean>>({});
  const [probeResults, setProbeResults] = useState<Record<string, NodeProbeResult>>({});
  const [fanoutPrompt, setFanoutPrompt] = useState("Reply with OK and your node role.");
  const [fanoutBusy, setFanoutBusy] = useState(false);
  const [fanoutResult, setFanoutResult] = useState<FanoutTestResponse | null>(null);
  const [busyActions, setBusyActions] = useState<Record<string, boolean>>({});
  const [upstreams, setUpstreams] = useState<McpUpstreamStatus[]>([]);
  const [upstreamError, setUpstreamError] = useState("");
  const [upstreamBusy, setUpstreamBusy] = useState<Record<string, boolean>>({});
  const refreshInterval = useRef<number | null>(null);
  const mountedRef = useRef(true);
  const refreshSeqRef = useRef(0);
  const addInputRef = useRef<HTMLInputElement>(null);

  const refresh = useCallback(async () => {
    const seq = ++refreshSeqRef.current;
    if (!getAdminKey()) {
      if (mountedRef.current) {
        setNodes(null);
        setError("Admin key required to view nodes.");
      }
      return;
    }
    try {
      const list = await listNodes();
      if (!mountedRef.current || seq !== refreshSeqRef.current) return;
      setNodes(list);
      setError("");
    } catch (e) {
      if (!mountedRef.current || seq !== refreshSeqRef.current) return;
      setError(e instanceof Error ? e.message : String(e));
    }
  }, []);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    if (activeActivity !== "nodes") {
      if (refreshInterval.current) {
        window.clearInterval(refreshInterval.current);
        refreshInterval.current = null;
      }
      return;
    }
    void refresh();
    refreshInterval.current = window.setInterval(() => void refresh(), 3_000);
    return () => {
      if (refreshInterval.current) {
        window.clearInterval(refreshInterval.current);
        refreshInterval.current = null;
      }
    };
  }, [activeActivity, refresh, nodesRefreshToken]);

  useEffect(() => {
    if (activeActivity !== "nodes" || !getAdminKey()) return;
    let cancelled = false;
    const load = async () => {
      try {
        const res = await listMcpUpstreams();
        if (cancelled || !mountedRef.current) return;
        setUpstreams(res.upstreams ?? []);
        setUpstreamError("");
      } catch (e) {
        if (cancelled || !mountedRef.current) return;
        setUpstreamError(e instanceof Error ? e.message : String(e));
      }
    };
    void load();
    const timer = window.setInterval(() => void load(), 5_000);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, [activeActivity, nodesRefreshToken]);

  const refreshUpstream = useCallback(
    async (name: string) => {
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
    },
    [pushToast],
  );

  useEffect(() => {
    if (!focusedNodeId) return;
    setOpenId(focusedNodeId);
    setHighlightedId(focusedNodeId);
    clearFocusedNode();
    const t = window.setTimeout(() => setHighlightedId(null), 3500);
    return () => window.clearTimeout(t);
  }, [focusedNodeId, clearFocusedNode]);

  const refreshSoon = useRef(0);
  useTelemetrySocket(
    () => {
      window.clearTimeout(refreshSoon.current);
      refreshSoon.current = window.setTimeout(() => void refresh(), 400);
    },
    getApiKey(),
    activeActivity === "nodes",
  );
  useEffect(() => () => window.clearTimeout(refreshSoon.current), []);

  const handleDiscoverTailscale = useCallback(async () => {
    setDiscovering(true);
    setError("");
    try {
      const res = await discoverTailscalePeers();
      setDiscoveryResult(res);
      await refresh();
      pushToast({
        tone: res.available ? "success" : "warning",
        title: res.available ? "Tailscale probe complete" : "Tailscale unavailable",
        detail: res.available
          ? `${res.discovered.length} newly discovered (${res.total_candidates} candidates)`
          : res.error ?? undefined,
      });
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setDiscovering(false);
    }
  }, [pushToast, refresh]);

  useEffect(() => {
    if (!autoDiscover) return;
    void handleDiscoverTailscale();
    const timer = window.setInterval(() => void handleDiscoverTailscale(), 15_000);
    return () => window.clearInterval(timer);
  }, [autoDiscover, handleDiscoverTailscale]);

  const change = async (nodeId: string, trust: "trusted" | "revoked", acceptMove = false) => {
    try {
      await setTrust(nodeId, trust, acceptMove);
      await refresh();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  const run = async (action: (id: string) => Promise<void>, nodeId: string) => {
    try {
      await action(nodeId);
      await refresh();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  const handleRemove = async (nodeId: string) => {
    if (!window.confirm("Remove this node from the swarm?")) return;
    await run(removeNode, nodeId);
  };

  const handleAdd = async (e: React.FormEvent) => {
    e.preventDefault();
    setAddError(null);
    setAdding(true);
    try {
      await addNode(normalizePeerAddress(addAddress));
      setAddAddress("");
      await refresh();
      pushToast({ tone: "success", title: "Peer added to swarm" });
    } catch (e) {
      if (e instanceof ApiError) {
        setAddError({ category: e.category, message: e.message });
      } else {
        setAddError({ message: e instanceof Error ? e.message : String(e) });
      }
    } finally {
      setAdding(false);
    }
  };

  const applyUpdatedNode = (updated: NodeInfo) => {
    setNodes((prev) =>
      prev ? prev.map((n) => (n.node_id === updated.node_id ? updated : n)) : prev,
    );
  };

  const handleDrainToggle = async (nodeId: string, draining: boolean) => {
    const key = `${nodeId}:drain`;
    if (busyActions[key]) return;
    setBusyActions((prev) => ({ ...prev, [key]: true }));
    try {
      const updated = await toggleNodeDrain(nodeId, draining);
      if (!mountedRef.current) return;
      applyUpdatedNode(updated);
      void refresh();
      pushToast({
        tone: draining ? "warning" : "success",
        title: `${updated.hostname || updated.name}: ${draining ? "Draining" : "Resumed"}`,
      });
    } catch (e) {
      if (mountedRef.current) setError(e instanceof Error ? e.message : String(e));
    } finally {
      if (mountedRef.current) {
        setBusyActions((prev) => {
          const next = { ...prev };
          delete next[key];
          return next;
        });
      }
    }
  };

  const handleLockToggle = async (nodeId: string, locked: boolean) => {
    const key = `${nodeId}:lock`;
    if (busyActions[key]) return;
    setBusyActions((prev) => ({ ...prev, [key]: true }));
    try {
      const updated = await updateNodeSettings(nodeId, { lock_loaded_model: locked });
      if (!mountedRef.current) return;
      applyUpdatedNode(updated);
      void refresh();
      pushToast({
        tone: "info",
        title: `${updated.hostname || updated.name}: Model ${locked ? "locked" : "unlocked"}`,
      });
    } catch (e) {
      if (mountedRef.current) setError(e instanceof Error ? e.message : String(e));
    } finally {
      if (mountedRef.current) {
        setBusyActions((prev) => {
          const next = { ...prev };
          delete next[key];
          return next;
        });
      }
    }
  };

  const handleSaveRoles = async (nodeId: string, roles: string[]) => {
    const key = `${nodeId}:roles`;
    if (busyActions[key]) return;
    setBusyActions((prev) => ({ ...prev, [key]: true }));
    try {
      const updated = await updateNodeSettings(nodeId, { roles });
      if (!mountedRef.current) return;
      applyUpdatedNode(updated);
      void refresh();
    } catch (e) {
      if (mountedRef.current) setError(e instanceof Error ? e.message : String(e));
    } finally {
      if (mountedRef.current) {
        setBusyActions((prev) => {
          const next = { ...prev };
          delete next[key];
          return next;
        });
      }
    }
  };

  const handleTestInference = async (nodeId: string) => {
    setProbingNode((prev) => ({ ...prev, [nodeId]: true }));
    try {
      const res = await testNodeInference(nodeId);
      setProbeResults((prev) => ({ ...prev, [nodeId]: res }));
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setProbingNode((prev) => ({ ...prev, [nodeId]: false }));
    }
  };

  const handleFanoutTest = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!fanoutPrompt.trim()) return;
    setFanoutBusy(true);
    try {
      const res = await testMultiNodeFanout(fanoutPrompt.trim());
      setFanoutResult(res);
      const okCount = res.results.filter((r) => r.ok).length;
      pushToast({
        tone: okCount === res.tested_nodes && okCount > 0 ? "success" : "warning",
        title: `Fan-out test: ${okCount}/${res.tested_nodes} passed`,
      });
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setFanoutBusy(false);
    }
  };

  if (activeActivity !== "nodes") return null;
  const upstreamSummary = summarizeUpstreams(upstreams);

  return (
    <div className="flex flex-col h-full min-h-0 bg-panel overflow-hidden">
      <div className="sticky top-0 z-10 flex items-center justify-between gap-1 px-3 py-2 border-b border-border bg-elevated/80 backdrop-blur-sm shrink-0 flex-wrap">
        <h2 className="text-[11px] uppercase tracking-wider text-muted shrink-0">Nodes</h2>
        <div className="flex items-center gap-1 flex-wrap">
          <TactileSwitch
            pressed={autoDiscover}
            variant="accent"
            onClick={() => setAutoDiscover((v) => !v)}
            label="Auto-Discover"
            title="Automatically probe Tailscale peers every 15s"
          />
          <button
            type="button"
            onClick={() => void handleDiscoverTailscale()}
            disabled={discovering}
            className="btn text-[10px] px-2 py-0.5"
            title="Probe online Tailscale peers now"
          >
            {discovering ? "probing…" : "Discover"}
          </button>
          <button
            type="button"
            onClick={() => setNodeGridVisible(!nodeGridVisible)}
            className="btn px-2 py-0.5 text-[10px]"
            title="Toggle compact grid layout"
          >
            {nodeGridVisible ? "List" : "Grid"}
          </button>
          <button type="button" onClick={() => void refresh()} className="btn text-[10px] px-2 py-0.5">
            Reload
          </button>
        </div>
      </div>

      <div className="flex-1 overflow-y-auto min-h-0 p-2">
        {error && (
          <div className="mb-2 p-1.5 text-xs text-destructive border border-destructive/30 rounded bg-destructive/10">
            {error}
          </div>
        )}
        {discoveryResult && (
          <div className="mb-2 p-1.5 text-[10px] border border-border rounded bg-elevated/40 text-muted metric-num">
            {discoveryResult.available ? (
              <>
                Tailscale probed {discoveryResult.total_candidates} peer(s); discovered{" "}
                {discoveryResult.discovered.length}: {discoveryResult.discovered.join(", ") || "none new"}
              </>
            ) : (
              <>Tailscale unavailable: {discoveryResult.error}</>
            )}
          </div>
        )}
        {!getAdminKey() && (
          <div className="mb-2 p-2 text-xs text-muted border border-border/50 rounded bg-elevated/30">
            Loading nodes needs the admin key in Settings.
          </div>
        )}

        {getAdminKey() && (
          <div className="mb-2 rounded border border-border bg-elevated/40 p-2">
            <div className="flex items-center justify-between gap-2 flex-wrap">
              <h3 className="text-[10px] uppercase tracking-wider text-muted">
                External MCP Upstreams
              </h3>
              <span className="text-[10px] text-muted metric-num">
                {upstreamSummary.healthy} healthy · {upstreamSummary.degraded} degraded ·{" "}
                {upstreamSummary.unavailable} down · {upstreamSummary.tools} tools
              </span>
            </div>
            {upstreamError && (
              <p className="mt-1 text-[10px] text-destructive break-words">{upstreamError}</p>
            )}
            {upstreams.length === 0 ? (
              <p className="mt-1 text-[10px] text-muted">
                No external MCP upstreams configured.
              </p>
            ) : (
              <ul className="mt-1.5 space-y-1">
                {upstreams.map((u) => {
                  const tone = upstreamStateTone(u.state);
                  const led =
                    tone === "success" ? "success" : tone === "warning" ? "warn" : "danger";
                  const err = truncateError(u.last_error);
                  return (
                    <li
                      key={u.name}
                      className="flex items-center gap-1.5 flex-wrap rounded border border-border/70 bg-recessed/60 px-1.5 py-1 text-[10px]"
                    >
                      <span
                        className={`led-dot led-dot-${led}`}
                        title={upstreamStateLabel(u.state)}
                      />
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
                        onClick={() => void refreshUpstream(u.name)}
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

        <div className="mb-2">
          <form onSubmit={handleAdd} className="flex gap-1">
            <input
              ref={addInputRef}
              type="text"
              value={addAddress}
              onChange={(e) => setAddAddress(e.target.value)}
              placeholder="100.x.x.x:8080 or MagicDNS:8080"
              className="field flex-1 px-2 py-1 text-xs font-mono"
              disabled={adding}
            />
            <button
              type="submit"
              disabled={adding || !addAddress.trim()}
              className="btn btn-primary text-xs px-2 py-1"
            >
              {adding ? "adding…" : "add node"}
            </button>
          </form>
          {addError && (
            <div className="mt-1.5 p-1.5 text-xs text-destructive border border-destructive/30 rounded bg-destructive/10">
              {addError.category && (
                <span className="font-semibold mr-1.5">
                  [{ADD_ERROR_LABELS[addError.category] ?? addError.category}]
                </span>
              )}
              <span>{addError.message}</span>
            </div>
          )}
        </div>

        {/* Multi-node fan-out live verification */}
        <div className="mb-3 p-2 border border-border rounded bg-elevated/25">
          <form onSubmit={handleFanoutTest} className="flex gap-1">
            <input
              type="text"
              value={fanoutPrompt}
              onChange={(e) => setFanoutPrompt(e.target.value)}
              placeholder="Fan-out prompt across active nodes"
              className="field flex-1 px-2 py-1 text-[10px]"
            />
            <button type="submit" disabled={fanoutBusy} className="btn text-[10px] px-2 py-1">
              {fanoutBusy ? "testing…" : "test fan-out"}
            </button>
          </form>
          {fanoutResult && (
            <div className="mt-2 grid grid-cols-1 gap-1.5">
              {fanoutResult.results.map((r) => (
                <div
                  key={r.node_id}
                  className={`p-1.5 text-[10px] rounded border metric-num ${
                    r.ok ? "border-success/40 bg-success/10" : "border-destructive/40 bg-destructive/10"
                  }`}
                >
                  <div className="flex justify-between font-medium">
                    <span>{r.node_name}</span>
                    <span>
                      {r.ok ? "PASS" : "FAIL"} · {r.latency_ms}ms
                      {r.tokens_per_sec != null ? ` · ${r.tokens_per_sec} tok/s` : ""}
                    </span>
                  </div>
                  <div className="text-muted truncate">{r.error || r.output}</div>
                </div>
              ))}
            </div>
          )}
        </div>

        {nodes ? (
          nodes.length === 0 ? (
            <div className="card p-3 text-center space-y-2">
              <div className="text-xs font-medium text-foreground">No Swarm Nodes Discovered</div>
              <div className="text-[11px] text-muted">
                Probe your Tailscale tailnet or add a peer endpoint manually.
              </div>
              <div className="flex items-center justify-center gap-1.5">
                <button
                  type="button"
                  onClick={() => void handleDiscoverTailscale()}
                  disabled={discovering}
                  className="btn btn-primary px-2.5 py-1 text-[11px]"
                >
                  {discovering ? "Probing…" : "Discover Tailscale Peers"}
                </button>
                <button
                  type="button"
                  onClick={() => addInputRef.current?.focus()}
                  className="btn px-2.5 py-1 text-[11px]"
                >
                  Add Peer IP
                </button>
              </div>
            </div>
          ) : (
            <ul className="space-y-2 text-xs">
              {nodes.map((n) => (
                <NodeRow
                  key={n.node_id}
                  node={n}
                  open={openId === n.node_id}
                  highlighted={highlightedId === n.node_id}
                  onToggle={() => setOpenId((current) => (current === n.node_id ? null : n.node_id))}
                  onTrust={(id) => change(id, "trusted")}
                  onRevoke={(id) => change(id, "revoked")}
                  onAcceptMove={(id) => run(reconnectNode, id)}
                  onConnect={(id) => run(connectNode, id)}
                  onDisconnect={(id) => run(disconnectNode, id)}
                  onReconnect={(id) => run(reconnectNode, id)}
                  onRemove={handleRemove}
                  onDrainToggle={(id, draining) => void handleDrainToggle(id, draining)}
                  onLockToggle={(id, locked) => void handleLockToggle(id, locked)}
                  onSaveRoles={(id, roles) => void handleSaveRoles(id, roles)}
                  onTestInference={(id) => void handleTestInference(id)}
                  probeResult={probeResults[n.node_id]}
                  probing={Boolean(probingNode[n.node_id])}
                  drainBusy={Boolean(busyActions[`${n.node_id}:drain`])}
                  lockBusy={Boolean(busyActions[`${n.node_id}:lock`])}
                />
              ))}
            </ul>
          )
        ) : (
          <div className="text-xs text-muted p-2">Loading nodes…</div>
        )}
      </div>
    </div>
  );
}
