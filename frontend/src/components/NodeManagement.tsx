// Node Management panel: real nodes from /api/nodes (admin key), trust toggles,
// and observed address adoption. No mocks.
import { useCallback, useEffect, useState } from "react";
import { useWorkspace } from "../lib/store";
import {
  formatGb,
  formatTemp,
  formatFan,
  vramPercent,
  getAdminKey,
  listNodes,
  setTrust,
  type NodeInfo,
} from "../lib/api";

export function NodeManagement() {
  const { activeActivity, setNodeGridVisible } = useWorkspace();
  const [nodes, setNodes] = useState<NodeInfo[] | null>(null);
  const [error, setError] = useState("");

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
      setNodes(null);
      setError(e instanceof Error ? e.message : String(e));
    }
  }, []);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  const change = async (nodeId: string, trust: "trusted" | "revoked", acceptMove = false) => {
    try {
      await setTrust(nodeId, trust, acceptMove);
      await refresh();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  if (activeActivity !== "nodes") return null;

  return (
    <div className="flex flex-col h-full min-h-0 border-r border-border bg-surface overflow-hidden">
      <div className="flex items-center justify-between px-3 py-2 border-b border-border bg-raised">
        <h2 className="text-[11px] uppercase tracking-wider text-muted shrink-0">Nodes</h2>
        <div className="flex items-center gap-1">
          <button
            onClick={() => setNodeGridVisible((v) => !v)}
            className={`px-2 py-1 text-xs ${typeof window !== "undefined" ? "" : ""}`}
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
        {nodes ? (
          nodes.length === 0 ? (
            <div className="text-xs text-muted">No nodes observed.</div>
          ) : (
            <ul className="space-y-2 text-xs">
              {nodes.map((n) => (
                <li key={n.node_id} className="card">
                  <div className="flex items-center gap-2 mb-1">
                    <span className={n.online ? "dot dot-on" : "dot"} />
                    <span className="truncate text-foreground">{n.name || n.node_id.slice(0, 12)}</span>
                    <span className="ml-auto text-muted">{n.trust}</span>
                  </div>
                  <div className="mt-1 text-[11px] text-muted">
                    VRAM {vramPercent(n.vram_used_bytes, n.vram_total_bytes)} ({formatGb(n.vram_used_bytes)}/{formatGb(n.vram_total_bytes)})
                    {n.link_class ? ` · ${n.link_class}` : ""}
                  </div>
                  {n.pending_address && (
                    <div className="mt-1 flex items-center gap-1 text-[11px]">
                      <span className="text-muted">observed {n.pending_address}:{n.pending_api_port}</span>
                      <button
                        onClick={() => change(n.node_id, "trusted", true)}
                        className="btn px-2 py-0.5 text-[10px]"
                      >
                        use this address
                      </button>
                    </div>
                  )}
                  <div className="mt-1 flex gap-1">
                    <button onClick={() => change(n.node_id, "trusted")} className="btn px-2 py-0.5 text-[10px]">
                      trust
                    </button>
                    <button onClick={() => change(n.node_id, "revoked")} className="btn px-2 py-0.5 text-[10px]">
                      revoke
                    </button>
                  </div>
                </li>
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
