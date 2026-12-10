import { useEffect, useMemo, useState } from "react";
import {
  handoffToNode,
  listNodes,
  type HandoffResult,
  type NodeInfo,
} from "../lib/api";
import {
  describeHandoff,
  handoffPhase,
  peerOptions,
  recoveryActions,
  stepTone,
} from "../lib/handoffHelpers";

interface HandoffDialogProps {
  onClose: () => void;
  onRefreshNodes?: () => void;
}

/** Guided handoff: drain, demote, promote, verify. Forced promotion is explicit. */
export function HandoffDialog({ onClose, onRefreshNodes }: HandoffDialogProps) {
  const [nodes, setNodes] = useState<NodeInfo[]>([]);
  const [selfId, setSelfId] = useState("");
  const [target, setTarget] = useState("");
  const [busy, setBusy] = useState(false);
  const [result, setResult] = useState<HandoffResult | null>(null);
  const [error, setError] = useState("");

  useEffect(() => {
    void listNodes()
      .then((list) => {
        setNodes(list);
        const me = list.find((node) => node.self);
        setSelfId(me?.node_id ?? "");
        const first = peerOptions(list, me?.node_id ?? "")[0];
        setTarget(first?.node_id ?? "");
      })
      .catch((e: unknown) => setError(e instanceof Error ? e.message : String(e)));
  }, []);

  const options = useMemo(() => peerOptions(nodes, selfId), [nodes, selfId]);
  const phase = handoffPhase(result);

  const run = async (force: boolean) => {
    if (!target) return;
    setBusy(true);
    setError("");
    try {
      setResult(await handoffToNode(target, force));
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div
      className="fixed inset-0 z-50 flex items-center justify-center bg-canvas/70 backdrop-blur-sm p-4"
      onClick={onClose}
      role="presentation"
    >
      <div
        role="dialog"
        aria-modal="true"
        aria-labelledby="handoff-title"
        className="w-[36rem] max-w-full max-h-full overflow-y-auto rounded-lg border border-border-strong bg-panel shadow-2xl text-xs"
        onClick={(event) => event.stopPropagation()}
      >
        <div className="flex items-center gap-2 border-b border-border px-4 py-2.5">
          <span className="led-dot led-dot-accent" aria-hidden="true" />
          <h2 id="handoff-title" className="text-sm font-semibold text-foreground">
            Hand off coordinator
          </h2>
          <button type="button" className="btn ml-auto px-2 py-0.5 text-[10px]" onClick={onClose}>
            Close
          </button>
        </div>
        <div className="space-y-3 px-4 py-3">
          <p className="text-muted">
            This drains new work on this node, waits for active requests and pipelines, demotes it,
            promotes the target, and checks the advertised role. It never elects a leader
            automatically.
          </p>
          <label className="block">
            <span className="text-[10px] uppercase tracking-wider text-muted">Target worker</span>
            <select
              value={target}
              onChange={(event) => setTarget(event.target.value)}
              className="field mt-1 w-full px-2 py-1 text-[11px]"
              disabled={busy}
            >
              {options.length === 0 && <option value="">No eligible peer</option>}
              {options.map((node) => (
                <option key={node.node_id} value={node.node_id}>
                  {node.name}
                  {node.hostname ? ` · ${node.hostname}` : ""}
                </option>
              ))}
            </select>
          </label>
          {error && <p className="text-destructive break-words">{error}</p>}
          {result && (
            <div className="space-y-1">
              <p className="text-foreground">{describeHandoff(result)}</p>
              <ul className="space-y-1">
                {result.steps.map((step, index) => {
                  const tone = stepTone(step.status);
                  return (
                    <li
                      key={`${step.step}-${index}`}
                      className="flex items-start gap-2 rounded border border-border/70 bg-recessed/60 px-2 py-1"
                    >
                      <span
                        className={`led-dot led-dot-${
                          tone === "success"
                            ? "success"
                            : tone === "warning"
                              ? "warn"
                              : tone === "danger"
                                ? "danger"
                                : "accent"
                        } mt-1`}
                      />
                      <div>
                        <div className="font-medium text-foreground">{step.step}</div>
                        <div className="text-[10px] text-muted break-words">{step.detail}</div>
                      </div>
                    </li>
                  );
                })}
              </ul>
              {phase !== "done" && recoveryActions(result).length > 0 && (
                <div className="rounded border border-warning/50 bg-warning/10 px-2 py-1.5">
                  <div className="text-[10px] uppercase tracking-wider text-warning">Recovery</div>
                  <ul className="list-disc pl-4 text-[10px] text-foreground">
                    {recoveryActions(result).map((action) => (
                      <li key={action}>{action}</li>
                    ))}
                  </ul>
                </div>
              )}
              {result.observed && (
                <p className="text-[10px] text-muted">
                  Observed: this node is {result.observed.mode}; {result.observed.active_coordinators.length}{" "}
                  other coordinator(s).
                </p>
              )}
            </div>
          )}
        </div>
        <div className="flex items-center justify-end gap-2 border-t border-border px-4 py-2.5">
          <button
            type="button"
            className="btn px-3 py-1"
            onClick={() => {
              onRefreshNodes?.();
              void listNodes().then((list) => setNodes(list)).catch(() => undefined);
            }}
            disabled={busy}
          >
            Refresh
          </button>
          {phase !== "done" && result && (
            <button
              type="button"
              className="btn px-3 py-1 border-warning/60 text-warning"
              onClick={() => void run(true)}
              disabled={busy || !target}
              title="Explicit override: promotes the target even if it reports a conflict"
            >
              Force promote (override)
            </button>
          )}
          <button
            type="button"
            className="btn btn-primary px-3 py-1"
            onClick={() => void run(false)}
            disabled={busy || !target}
          >
            {busy ? "Handing off…" : result ? "Retry" : "Start handoff"}
          </button>
        </div>
      </div>
    </div>
  );
}
