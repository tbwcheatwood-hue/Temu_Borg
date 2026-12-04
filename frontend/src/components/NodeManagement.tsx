// Node Management panel: real nodes from /api/nodes (admin key), trust toggles,
// connection-state monitoring from the heartbeat monitor, manual node add/remove,
// and observed address adoption.
import { useCallback, useEffect, useRef, useState } from "react";
import { useWorkspace } from "../lib/store";
import { useTelemetrySocket } from "../lib/telemetrySocket";
import {
  addNode,
  ApiError,
  connectNode,
  disconnectNode,
  discoverTailscalePeers,
  formatGb,
  getAdminKey,
  getApiKey,
  listNodes,
  normalizePeerAddress,
  reconnectNode,
  removeNode,
  setTrust,
  testMultiNodeFanout,
  testNodeInference,
  toggleNodeDrain,
  updateNodeSettings,
  type FanoutTestResponse,
  type NodeInfo,
  type NodeProbeResult,
  type TailscaleDiscoveryResult,
} from "../lib/api";

const STATE_BADGE_CLASSES: Record<string, string> = {
  online: "text-success border-success/40 bg-success/10",
  draining: "text-warning border-warning/40 bg-warning/10",
  degraded: "text-destructive border-destructive/40 bg-destructive/10",
};

const TIER_CLASSES: Record<string, string> = {
  read_only: "text-success border-success/30",
  mutating: "text-warning border-warning/30",
  restricted: "text-destructive border-destructive/30",
};

function formatWhen(unix: number | null | undefined): string {
  if (!unix) return "—";
  return new Date(unix * 1000).toLocaleString();
}

function NodeRow({
  node,
  open,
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
  const connState = (node.connection_state ?? "unknown").toLowerCase();
  const opState = (node.state ?? (node.draining ? "draining" : node.healthy ? "online" : "degraded")).toLowerCase();
  const stateCls = STATE_BADGE_CLASSES[opState] ?? "text-muted border-border";
  const models = node.models ?? [];
  const loadedModels = models.filter((m) => m.loaded);
  const mcpTools = node.mcp_tools ?? [];
  const roles = node.roles ?? [];
  const vramTotalMb = node.vram_total_mb ?? (node.vram_total_bytes ? Math.round(node.vram_total_bytes / (1024 * 1024)) : 0);
  const vramUsedMb = node.vram_used_mb ?? (node.vram_used_bytes ? Math.round(node.vram_used_bytes / (1024 * 1024)) : 0);
  const vramFreeMb = node.vram_free_mb ?? Math.max(0, vramTotalMb - vramUsedMb);
  const vramPct = vramTotalMb > 0 ? Math.min(100, Math.round((vramUsedMb / vramTotalMb) * 100)) : 0;
  const tsIp = node.tailscale_ip ?? node.tailscale_ips?.[0] ?? null;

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
    <li className="card">
      <div className="flex items-center gap-1.5 mb-1 flex-wrap">
        <span className={`dot ${opState === "online" && connState === "connected" ? "dot-on" : ""}`} />
        <span className="truncate font-medium text-foreground">
          {node.hostname || node.name || node.node_id.slice(0, 12)}
        </span>
        {node.os && (
          <span className="px-1.5 py-0.2 text-[10px] border border-border rounded text-muted uppercase">
            {node.os}
          </span>
        )}
        <span className={`px-1.5 py-0.2 text-[10px] border rounded ${stateCls}`}>{opState}</span>
        {node.lock_loaded_model && (
          <span className="px-1.5 py-0.2 text-[10px] border border-accent/40 text-accent rounded">
            locked
          </span>
        )}
        <span className="ml-auto text-[10px] text-muted">{node.trust}</span>
      </div>

      <div className="text-[10px] text-muted flex flex-wrap gap-x-2">
        <span>{tsIp ? `Tailscale ${tsIp}` : `${node.address}:${node.api_port}`}</span>
        {node.in_flight_requests != null && (
          <span>
            in-flight {node.in_flight_requests}/{node.max_concurrency ?? 1}
          </span>
        )}
        {node.link_quality?.rtt_ms != null && <span>{node.link_quality.rtt_ms.toFixed(1)} ms</span>}
      </div>

      {/* Live GPU / VRAM bar */}
      <div className="mt-1.5">
        <div className="flex justify-between text-[10px] text-muted mb-0.5">
          <span>VRAM {vramTotalMb > 0 ? `${vramUsedMb}/${vramTotalMb} MB (${vramPct}%)` : "—"}</span>
          {vramTotalMb > 0 && <span>{vramFreeMb} MB free</span>}
        </div>
        {vramTotalMb > 0 && (
          <div className="w-full h-1.5 bg-raised rounded overflow-hidden border border-border/50">
            <div
              className={`h-full ${vramPct > 85 ? "bg-destructive" : vramPct > 65 ? "bg-warning" : "bg-accent"}`}
              style={{ width: `${vramPct}%` }}
            />
          </div>
        )}
      </div>

      {/* Loaded models */}
      {loadedModels.length > 0 && (
        <div className="mt-1.5 flex flex-wrap gap-1">
          {loadedModels.map((m) => (
            <span
              key={m.id}
              className="px-1.5 py-0.5 text-[10px] rounded bg-raised border border-border text-foreground truncate max-w-full"
              title={m.id}
            >
              warm: {m.id}
            </span>
          ))}
        </div>
      )}
      {models.length > loadedModels.length && (
        <div className="mt-1 text-[10px] text-muted truncate" title={models.map((m) => m.id).join(", ")}>
          {models.length} model{models.length === 1 ? "" : "s"} total
        </div>
      )}

      {/* Editable role tags */}
      <div className="mt-1.5 flex flex-wrap items-center gap-1">
        {roles.map((r) => (
          <span
            key={r}
            className="inline-flex items-center gap-1 px-1.5 py-0.5 text-[10px] rounded border border-border bg-raised/60 text-foreground"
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
            <span
              key={`${t.server}-${t.name}`}
              className={`px-1 py-0.5 text-[9px] rounded border ${TIER_CLASSES[t.permission_tier] ?? "border-border text-muted"}`}
              title={`${t.server}: ${t.description} (${t.permission_tier})`}
            >
              {t.name}
            </span>
          ))}
          {mcpTools.length > 6 && <span className="text-[9px] text-muted">+{mcpTools.length - 6} tools</span>}
        </div>
      )}

      {node.last_error && <div className="mt-1 text-[10px] text-accent">{node.last_error}</div>}
      {node.pending_address && (
        <div className="mt-1 flex items-center gap-1 text-[11px]">
          <span className="text-muted">observed {node.pending_address}:{node.pending_api_port}</span>
          <button onClick={() => onAcceptMove(node.node_id)} className="btn px-2 py-0.5 text-[10px]">
            use this address
          </button>
        </div>
      )}

      {/* Primary Node Controls */}
      <div className="mt-2 flex flex-wrap gap-1">
        <button
          disabled={drainBusy}
          onClick={() => onDrainToggle(node.node_id, !node.draining)}
          className={`btn px-2 py-0.5 text-[10px] disabled:opacity-50 ${node.draining ? "bg-warning/20 border-warning text-warning" : ""}`}
        >
          {drainBusy ? "updating…" : node.draining ? "resume node" : "drain / pause"}
        </button>
        <button
          disabled={lockBusy}
          onClick={() => onLockToggle(node.node_id, !node.lock_loaded_model)}
          className={`btn px-2 py-0.5 text-[10px] disabled:opacity-50 ${node.lock_loaded_model ? "bg-accent/20 border-accent text-accent" : ""}`}
        >
          {lockBusy ? "saving…" : node.lock_loaded_model ? "unlock model" : "lock model"}
        </button>
        <button
          onClick={() => onTestInference(node.node_id)}
          disabled={probing}
          className="btn px-2 py-0.5 text-[10px]"
        >
          {probing ? "testing…" : "test inference"}
        </button>
      </div>

      {probeResult && (
        <div
          className={`mt-1.5 p-1.5 text-[10px] rounded border ${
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
          {open ? "hide" : "inspect"}
        </button>
      </div>
      {open && (
        <dl className="mt-2 space-y-1 text-[10px] text-muted">
          <div className="break-all">id {node.node_id}</div>
          <div>os {node.os || "—"} · {node.arch || "—"}</div>
          <div>heartbeat {formatWhen(node.last_heartbeat)} · seen {formatWhen(node.last_seen)}</div>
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
              gpu {gpu.index} {gpu.name || gpu.vendor || ""} {formatGb(gpu.vram_used_bytes ?? null)}/{formatGb(gpu.vram_total_bytes ?? null)}
            </div>
          ))}
          {mcpTools.map((t) => (
            <div key={`full-${t.server}-${t.name}`} className="truncate">
              mcp [{t.permission_tier}] {t.name} ({t.server})
            </div>
          ))}
        </dl>
      )}
    </li>
  );
}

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
  const { activeActivity, nodeGridVisible, setNodeGridVisible } = useWorkspace();
  const [nodes, setNodes] = useState<NodeInfo[] | null>(null);
  const [error, setError] = useState("");
  const [adding, setAdding] = useState(false);
  const [addAddress, setAddAddress] = useState("");
  const [addError, setAddError] = useState<{ category?: string; message: string } | null>(null);
  const [openId, setOpenId] = useState<string | null>(null);
  const [discovering, setDiscovering] = useState(false);
  const [discoveryResult, setDiscoveryResult] = useState<TailscaleDiscoveryResult | null>(null);
  const [probingNode, setProbingNode] = useState<Record<string, boolean>>({});
  const [probeResults, setProbeResults] = useState<Record<string, NodeProbeResult>>({});
  const [fanoutPrompt, setFanoutPrompt] = useState("Reply with OK and your node role.");
  const [fanoutBusy, setFanoutBusy] = useState(false);
  const [fanoutResult, setFanoutResult] = useState<FanoutTestResponse | null>(null);
  const [busyActions, setBusyActions] = useState<Record<string, boolean>>({});
  const refreshInterval = useRef<number | null>(null);
  const mountedRef = useRef(true);
  const refreshSeqRef = useRef(0);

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
  }, [activeActivity, refresh]);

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

  const handleDiscoverTailscale = async () => {
    setDiscovering(true);
    setError("");
    try {
      const res = await discoverTailscalePeers();
      setDiscoveryResult(res);
      await refresh();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setDiscovering(false);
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
      setFanoutResult(await testMultiNodeFanout(fanoutPrompt.trim()));
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setFanoutBusy(false);
    }
  };

  if (activeActivity !== "nodes") return null;

  return (
    <div className="flex flex-col h-full min-h-0 border-r border-border bg-surface overflow-hidden">
      <div className="flex items-center justify-between px-3 py-2 border-b border-border bg-raised">
        <h2 className="text-[11px] uppercase tracking-wider text-muted shrink-0">Nodes</h2>
        <div className="flex items-center gap-1">
          <button
            onClick={handleDiscoverTailscale}
            disabled={discovering}
            className="btn text-[10px] px-2 py-1"
            title="Probe online Tailscale peers"
          >
            {discovering ? "probing…" : "discover tailscale"}
          </button>
          <button
            onClick={() => setNodeGridVisible(!nodeGridVisible)}
            className="px-2 py-1 text-xs"
            title="Toggle grid view"
          >
            grid
          </button>
          <button onClick={refresh} className="btn text-xs px-2 py-1">
            load
          </button>
        </div>
      </div>
      <div className="flex-1 overflow-y-auto min-h-0 p-2">
        {error && <div className="mb-2 p-1.5 text-xs text-accent border border-accent/20 rounded">{error}</div>}
        {discoveryResult && (
          <div className="mb-2 p-1.5 text-[10px] border border-border rounded bg-raised/40 text-muted">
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
          <div className="mb-2 p-2 text-xs text-muted border border-border/50 rounded bg-raised/30">
            Loading nodes needs the admin key. Chat uses the gateway key.
          </div>
        )}
        <div className="mb-2">
          <form onSubmit={handleAdd} className="flex gap-1">
            <input
              type="text"
              value={addAddress}
              onChange={(e) => setAddAddress(e.target.value)}
              placeholder="100.x.x.x:8080 or MagicDNS:8080"
              className="field flex-1 px-2 py-1 text-xs"
              disabled={adding}
            />
            <button
              type="submit"
              disabled={adding || !addAddress.trim()}
              className="btn text-xs px-2 py-1"
            >
              {adding ? "adding…" : "add node"}
            </button>
          </form>
          {addError && (
            <div className="mt-1.5 p-1.5 text-xs text-accent border border-accent/20 rounded bg-raised/40">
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
        <div className="mb-3 p-2 border border-border rounded bg-raised/20">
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
                  className={`p-1.5 text-[10px] rounded border ${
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
            <div className="text-xs text-muted">No nodes observed. Add a peer by hostname or ip:port above.</div>
          ) : (
            <ul className="space-y-2 text-xs">
              {nodes.map((n) => (
                <NodeRow
                  key={n.node_id}
                  node={n}
                  open={openId === n.node_id}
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
          <div className="text-xs text-muted">Loading nodes…</div>
        )}
      </div>
    </div>
  );
}
