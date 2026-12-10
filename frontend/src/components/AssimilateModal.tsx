// On-demand llama.cpp RPC assimilation ("Borg mode"). Every control calls the
// real /api/swarm/assimilate endpoints; a refused pre-flight shows each check.
import { useCallback, useEffect, useMemo, useState } from "react";
import {
  AssimilateRefusedError,
  assimilateStatus,
  getAdminKey,
  listNodes,
  releaseAssimilate,
  startAssimilate,
  type AssimilateCheck,
  type AssimilateStatus,
  type NodeInfo,
} from "../lib/api";
import { useWorkspace } from "../lib/store";
import { pooledVramLabel } from "../lib/topologyHelpers";

const EMPTY_STATUS: AssimilateStatus = {
  state: "idle",
  model: null,
  coordinator_node_id: null,
  pooled_vram_bytes: 0,
  free_vram_bytes: 0,
  started_at_ms: null,
  idle_deadline_ms: null,
  workers: [],
  model_ready: false,
};

const STATE_TONE: Record<string, string> = {
  idle: "border-border text-muted",
  draining: "border-warning/60 text-warning",
  launching_rpc: "border-warning/60 text-warning",
  active: "border-success/60 text-success",
  releasing: "border-accent/60 text-accent",
};

export function AssimilateModal() {
  const { assimilateOpen, setAssimilateOpen, pushToast, nodesRefreshToken } = useWorkspace();
  const [nodes, setNodes] = useState<NodeInfo[]>([]);
  const [status, setStatus] = useState<AssimilateStatus>(EMPTY_STATUS);
  const [model, setModel] = useState("");
  const [selectedWorkers, setSelectedWorkers] = useState<string[]>([]);
  const [idleTimeout, setIdleTimeout] = useState("900");
  const [checks, setChecks] = useState<AssimilateCheck[]>([]);
  const [refusal, setRefusal] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");

  const hasAdminKey = Boolean(getAdminKey());
  const idle = status.state === "idle";

  const refreshStatus = useCallback(async () => {
    if (!hasAdminKey) return;
    try {
      setStatus(await assimilateStatus());
      setError("");
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }, [hasAdminKey]);

  useEffect(() => {
    if (!assimilateOpen) return;
    if (!hasAdminKey) {
      setError("Admin key required to manage RPC assimilation.");
      return;
    }
    void refreshStatus();
    void listNodes()
      .then((list) => setNodes(list))
      .catch(() => setNodes([]));
  }, [assimilateOpen, hasAdminKey, refreshStatus, nodesRefreshToken]);

  useEffect(() => {
    if (!assimilateOpen || !hasAdminKey) return;
    const timer = window.setInterval(() => void refreshStatus(), 2000);
    return () => window.clearInterval(timer);
  }, [assimilateOpen, hasAdminKey, refreshStatus]);

  useEffect(() => {
    if (!assimilateOpen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        setAssimilateOpen(false);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [assimilateOpen, setAssimilateOpen]);

  const candidates = useMemo(
    () => nodes.filter((node) => !node.self),
    [nodes],
  );

  const toggleWorker = (nodeId: string) => {
    setSelectedWorkers((prev) =>
      prev.includes(nodeId) ? prev.filter((id) => id !== nodeId) : [...prev, nodeId],
    );
  };

  const handleStart = async () => {
    if (!model.trim()) {
      setError("Enter the target model id or GGUF path.");
      return;
    }
    if (selectedWorkers.length === 0) {
      setError("Select at least one worker node.");
      return;
    }
    setBusy(true);
    setError("");
    setRefusal("");
    setChecks([]);
    try {
      const timeout = Number.parseInt(idleTimeout, 10);
      const next = await startAssimilate({
        model: model.trim(),
        workers: selectedWorkers,
        idle_timeout_secs: Number.isFinite(timeout) && timeout > 0 ? timeout : null,
      });
      setStatus(next);
      pushToast({
        tone: "success",
        title: "RPC cluster started",
        detail: `${next.model ?? model.trim()} · ${next.workers.length} worker(s)`,
      });
    } catch (e) {
      if (e instanceof AssimilateRefusedError) {
        setRefusal(e.message);
        setChecks(e.checks);
        pushToast({ tone: "warning", title: "Assimilation refused", detail: e.message });
      } else {
        const message = e instanceof Error ? e.message : String(e);
        setError(message);
        pushToast({ tone: "danger", title: "Assimilation failed", detail: message });
      }
    } finally {
      setBusy(false);
    }
  };

  const handleRelease = async () => {
    setBusy(true);
    setError("");
    try {
      const next = await releaseAssimilate();
      setStatus(next);
      pushToast({ tone: "info", title: "RPC cluster released" });
    } catch (e) {
      const message = e instanceof Error ? e.message : String(e);
      setError(message);
      pushToast({ tone: "danger", title: "Release failed", detail: message });
    } finally {
      setBusy(false);
    }
  };

  if (!assimilateOpen) return null;

  return (
    <div
      className="absolute inset-0 z-40 flex items-center justify-center bg-canvas/70 backdrop-blur-sm p-4"
      role="dialog"
      aria-modal="true"
      aria-label="Assimilate RPC cluster"
      onPointerDown={(e) => {
        if (e.target === e.currentTarget) setAssimilateOpen(false);
      }}
    >
      <div className="w-[34rem] max-w-full max-h-full overflow-y-auto rounded-lg border border-border-strong bg-panel shadow-2xl text-xs">
        <div className="flex items-start justify-between gap-2 px-3 py-2 border-b border-border">
          <div>
            <div className="flex items-center gap-1.5">
              <span className="font-semibold text-foreground">Assimilate RPC Cluster</span>
              <span className={`pill px-1.5 py-0 text-[9px] ${STATE_TONE[status.state] ?? ""}`}>
                {status.state}
              </span>
            </div>
            <div className="text-[10px] text-muted metric-num">
              Pooled {pooledVramLabel(status.pooled_vram_bytes)} · free{" "}
              {pooledVramLabel(status.free_vram_bytes)} · {status.workers.length} worker(s)
            </div>
          </div>
          <button
            type="button"
            onClick={() => setAssimilateOpen(false)}
            className="btn px-1.5 py-0.5 text-[10px] text-muted hover:text-foreground"
            aria-label="Close assimilate dialog"
          >
            ×
          </button>
        </div>

        <div className="px-3 py-2.5 space-y-2.5">
          <label className="block">
            <span className="text-[10px] uppercase tracking-wider text-muted">Target model</span>
            <input
              type="text"
              value={status.model ?? model}
              disabled={!idle || busy}
              onChange={(e) => setModel(e.target.value)}
              placeholder="qwen2.5-coder-7b or /models/model.gguf"
              className="mt-0.5 w-full rounded border border-border bg-recessed px-2 py-1 text-xs text-foreground disabled:opacity-60"
            />
          </label>

          <label className="block">
            <span className="text-[10px] uppercase tracking-wider text-muted">
              Idle timeout (seconds)
            </span>
            <input
              type="number"
              min={0}
              value={idleTimeout}
              disabled={!idle || busy}
              onChange={(e) => setIdleTimeout(e.target.value)}
              className="mt-0.5 w-32 rounded border border-border bg-recessed px-2 py-1 text-xs text-foreground metric-num disabled:opacity-60"
            />
          </label>

          <div>
            <div className="text-[10px] uppercase tracking-wider text-muted">Workers</div>
            {candidates.length === 0 ? (
              <p className="mt-1 text-[10px] text-muted">No peer nodes are online.</p>
            ) : (
              <ul className="mt-1 space-y-1 max-h-40 overflow-y-auto">
                {candidates.map((node) => {
                  const workerStatus = status.workers.find((w) => w.node_id === node.node_id);
                  const checked = selectedWorkers.includes(node.node_id);
                  return (
                    <li
                      key={node.node_id}
                      className="flex items-center justify-between gap-2 rounded border border-border/60 bg-recessed/50 px-1.5 py-1"
                    >
                      <label className="flex items-center gap-1.5 min-w-0">
                        <input
                          type="checkbox"
                          checked={checked}
                          disabled={!idle || busy}
                          onChange={() => toggleWorker(node.node_id)}
                        />
                        <span className="truncate text-foreground">
                          {node.hostname || node.name}
                        </span>
                        <span className="text-[9px] text-muted metric-num truncate">
                          {node.vram_free_mb != null ? `${node.vram_free_mb} MB free` : ""}
                        </span>
                      </label>
                      {workerStatus && (
                        <span
                          className={`pill px-1 py-0 text-[9px] shrink-0 metric-num ${
                            workerStatus.launched
                              ? "border-success/60 text-success"
                              : "border-border text-muted"
                          }`}
                          title={workerStatus.error ?? undefined}
                        >
                          {workerStatus.rpc_addr ?? (workerStatus.launched ? "launched" : "idle")}
                        </span>
                      )}
                    </li>
                  );
                })}
              </ul>
            )}
          </div>

          {refusal && (
            <div className="rounded border border-destructive/60 bg-destructive/10 p-2">
              <div className="font-semibold text-destructive">Pre-flight refused</div>
              <p className="mt-0.5 text-[10px] text-foreground break-words">{refusal}</p>
              <ul className="mt-1 space-y-0.5">
                {checks.map((check) => (
                  <li key={check.check} className="text-[10px] metric-num">
                    <span className={check.ok ? "text-success" : "text-destructive"}>
                      {check.ok ? "✓" : "✕"} {check.check}
                    </span>
                    <span className="text-muted"> — {check.detail}</span>
                  </li>
                ))}
              </ul>
            </div>
          )}

          {error && <p className="text-[10px] text-destructive break-words">{error}</p>}

          {!idle && status.workers.length > 0 && (
            <div className="rounded border border-border/70 bg-recessed/50 p-2">
              <div className="text-[10px] uppercase tracking-wider text-muted">Active workers</div>
              <ul className="mt-1 space-y-0.5">
                {status.workers.map((worker) => (
                  <li
                    key={worker.node_id}
                    className="flex items-center justify-between gap-2 text-[10px] metric-num"
                  >
                    <span className="truncate text-foreground">{worker.name}</span>
                    <span className={worker.error ? "text-destructive" : "text-muted"}>
                      {worker.error ?? worker.rpc_addr ?? "pending"}
                    </span>
                  </li>
                ))}
              </ul>
            </div>
          )}

          <div className="flex items-center justify-end gap-1.5 pt-1.5 border-t border-border/70">
            <button
              type="button"
              disabled={!idle || busy || !hasAdminKey}
              onClick={() => void handleStart()}
              className="btn btn-primary px-3 py-1 text-[11px]"
            >
              {busy && idle ? "Starting…" : "Start Cluster"}
            </button>
            <button
              type="button"
              disabled={idle || busy}
              onClick={() => void handleRelease()}
              className="btn px-3 py-1 text-[11px] border-destructive/60 text-destructive"
            >
              Release Cluster
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
