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
  formatGb,
  getAdminKey,
  getApiKey,
  listNodes,
  normalizePeerAddress,
  reconnectNode,
  removeNode,
  setTrust,
  type NodeInfo,
} from "../lib/api";

const CONNECTION_LABELS: Record<string, string> = {
  unknown: "unknown",
  connecting: "connecting",
  connected: "connected",
  disconnected: "disconnected",
  unavailable: "unavailable",
};

const CONNECTION_CLASSES: Record<string, string> = {
  unknown: "text-muted",
  connecting: "text-warning",
  connected: "text-success",
  disconnected: "text-destructive",
  unavailable: "text-destructive",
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
}) {
  const connState = (node.connection_state ?? "unknown").toLowerCase();
  const label = CONNECTION_LABELS[connState] ?? connState;
  const cls = CONNECTION_CLASSES[connState] ?? "text-muted";
  const models = node.models ?? [];
  const caps = node.capabilities ?? [];
  return (
    <li className="card">
      <div className="flex items-center gap-2 mb-1">
        <span className={`dot ${connState === "connected" ? "dot-on" : ""}`} />
        <span className="truncate text-foreground">{node.name || node.hostname || node.node_id.slice(0, 12)}</span>
        <span className="ml-auto text-xs text-muted">{node.trust}</span>
      </div>
      <div className="mt-1 text-[11px] text-muted">
        <span className={`text-xs ${cls}`}>{label}</span>
        {node.availability && node.availability !== "healthy" && node.availability !== "unknown"
          ? ` (${node.availability.replace(/_/g, " ")})`
          : ""}
        {node.execution_ready ? " · ready" : ""}
        {" · "}VRAM {formatGb(node.vram_used_bytes)}/{formatGb(node.vram_total_bytes)}
        {node.link_class ? ` · ${node.link_class}` : ""}
        {node.link_quality?.quality_tier ? ` · ${node.link_quality.quality_tier}` : ""}
        {node.link_quality?.rtt_ms != null ? ` (${node.link_quality.rtt_ms.toFixed(1)} ms)` : ""}
        {(node.endpoints?.length ?? 0) > 1 ? ` · ${node.endpoints?.length} paths` : ""}
      </div>
      {(node.self || (node.address && node.address !== "0.0.0.0")) && (
        <div className="mt-1 text-[10px] text-muted break-words" title={node.node_id}>
          {node.hostname ? `${node.hostname} · ` : ""}
          {node.self ? (
            (node.lan_ips?.length ?? 0) > 0 || (node.tailscale_ips?.length ?? 0) > 0 ? (
              <>
                {node.lan_ips?.map((ip, i) => (
                  <span key={`lan-${ip}`}>
                    {i > 0 ? " · " : ""}
                    LAN {ip}:{node.api_port}
                  </span>
                ))}
                {node.tailscale_ips?.map((ip, i) => (
                  <span key={`ts-${ip}`}>
                    {(node.lan_ips?.length ?? 0) > 0 || i > 0 ? " · " : ""}
                    Tailscale {ip}:{node.api_port}
                  </span>
                ))}
              </>
            ) : (
              <>
                {node.address}:{node.api_port}
                {(node.address === "127.0.0.1" || node.address === "::1") && " (loopback only)"}
              </>
            )
          ) : (
            `${node.address}:${node.api_port}`
          )}
        </div>
      )}
      {(node.cpu_cores || node.ram_total_bytes) && (
        <div className="mt-1 text-[10px] text-muted">
          {node.cpu_cores ? `${node.cpu_cores} cpu` : "cpu —"}
          {" · "}RAM {formatGb(node.ram_available_bytes)}/{formatGb(node.ram_total_bytes)}
        </div>
      )}
      {models.length > 0 && (
        <div className="mt-1 text-[10px] text-muted truncate" title={models.map((model) => model.id).join(", ")}>
          {models.length} model{models.length === 1 ? "" : "s"}
          {models.some((model) => model.loaded) ? " · loaded" : ""}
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
      {!node.self && (
        <div className="mt-2 flex flex-wrap gap-1">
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
      <div className="mt-2">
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
          {caps.length > 0 && <div>capabilities {caps.join(", ")}</div>}
          {models.map((model) => (
            <div key={model.id} className="truncate">
              {model.loaded ? "loaded" : "available"} {model.id}
              {model.memory_bytes ? ` · ${formatGb(model.memory_bytes)}` : ""}
            </div>
          ))}
          {(node.gpus ?? []).map((gpu) => (
            <div key={gpu.index}>
              gpu {gpu.index} {gpu.name || gpu.vendor || ""} {formatGb(gpu.vram_used_bytes)}/{formatGb(gpu.vram_total_bytes ?? null)}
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
  const refreshInterval = useRef<number | null>(null);

  const refresh = useCallback(async () => {
    if (!getAdminKey()) {
      setNodes(null);
      setError("Admin key required to view nodes.");
      return;
    }
    try {
      setNodes(await listNodes());
      setError("");
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }, []);

  useEffect(() => {
    void refresh();
    refreshInterval.current = window.setInterval(() => void refresh(), 3_000);
    return () => {
      if (refreshInterval.current) window.clearInterval(refreshInterval.current);
    };
  }, [refresh]);

  const refreshSoon = useRef(0);
  useTelemetrySocket(() => {
    window.clearTimeout(refreshSoon.current);
    refreshSoon.current = window.setTimeout(() => void refresh(), 400);
  }, getApiKey());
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

  if (activeActivity !== "nodes") return null;

  return (
    <div className="flex flex-col h-full min-h-0 border-r border-border bg-surface overflow-hidden">
      <div className="flex items-center justify-between px-3 py-2 border-b border-border bg-raised">
        <h2 className="text-[11px] uppercase tracking-wider text-muted shrink-0">Nodes</h2>
        <div className="flex items-center gap-1">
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
        {!getAdminKey() && (
          <div className="mb-2 p-2 text-xs text-muted border border-border/50 rounded bg-raised/30">
            Loading nodes needs the admin key. Chat uses the gateway key.
          </div>
        )}
        <div className="mb-3">
          <form onSubmit={handleAdd} className="flex gap-1">
            <input
              type="text"
              value={addAddress}
              onChange={(e) => setAddAddress(e.target.value)}
              placeholder="host:port or ip:port (e.g. gamingpc:8080)"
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
