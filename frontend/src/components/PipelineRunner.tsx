// Multi-Agent Pipeline Runner & Cross-Node MCP Trace panel.
import { useEffect, useRef, useState } from "react";
import { useWorkspace } from "../lib/store";
import {
  getPipelinePresets,
  preflightPipeline,
  resolveMcpApproval,
  runPipelineStream,
  type PipelineEventPayload,
  type PipelineSpec,
  type PreflightReport,
} from "../lib/api";

interface StageState {
  stage_id: string;
  role: string;
  node_id: string;
  node_name: string;
  model: string;
  affinity_hit: boolean;
  failover: boolean;
  iteration: number;
  output: string;
}

interface McpTraceItem {
  id: string;
  stage_id: string;
  tool: string;
  target_node_id: string;
  permission_tier: string;
  status: "dispatched" | "approval_needed" | "approved" | "denied" | "done" | "error";
  approval_id?: string;
  latency_ms?: number;
  output?: string;
  truncated?: boolean;
}

export function PipelineRunner() {
  const { activeActivity } = useWorkspace();
  const [preset, setPreset] = useState<PipelineSpec | null>(null);
  const [specText, setSpecText] = useState("");
  const [showSpecEditor, setShowSpecEditor] = useState(false);
  const [prompt, setPrompt] = useState("");
  const [preflight, setPreflight] = useState<PreflightReport | null>(null);
  const [running, setRunning] = useState(false);
  const [error, setError] = useState("");
  const [stages, setStages] = useState<Record<string, StageState>>({});
  const [stageOrder, setStageOrder] = useState<string[]>([]);
  const [mcpTrace, setMcpTrace] = useState<McpTraceItem[]>([]);
  const [loopCount, setLoopCount] = useState(0);
  const [maxLoops, setMaxLoops] = useState(3);
  const [loopLimitReached, setLoopLimitReached] = useState(false);
  const [finalOutput, setFinalOutput] = useState("");
  const [resolvingApprovals, setResolvingApprovals] = useState<Record<string, boolean>>({});
  const abortRef = useRef<AbortController | null>(null);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    let cancelled = false;
    getPipelinePresets()
      .then((list) => {
        if (!cancelled && list.length > 0) {
          setPreset(list[0]);
          setSpecText(JSON.stringify(list[0], null, 2));
          setMaxLoops(list[0].max_iterations ?? 3);
        }
      })
      .catch(() => {
        // user can retry or inspect keys
      });
    return () => {
      cancelled = true;
      mountedRef.current = false;
      abortRef.current?.abort();
    };
  }, []);

  if (activeActivity !== "pipelines") return null;

  const currentPayload = () => {
    if (showSpecEditor && specText.trim()) {
      return { spec_text: specText };
    }
    return preset ? { spec: preset } : {};
  };

  const handlePreflight = async () => {
    setError("");
    try {
      const report = await preflightPipeline(currentPayload());
      setPreflight(report);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  const handleApproval = async (item: McpTraceItem, approved: boolean) => {
    const aid = item.approval_id;
    if (!aid || resolvingApprovals[aid]) return;
    setResolvingApprovals((prev) => ({ ...prev, [aid]: true }));
    try {
      await resolveMcpApproval(aid, approved);
      if (!mountedRef.current) return;
      setMcpTrace((prev) =>
        prev.map((t) =>
          t.approval_id === aid
            ? { ...t, status: approved ? "approved" : "denied" }
            : t,
        ),
      );
    } catch (e) {
      if (mountedRef.current) {
        setError(e instanceof Error ? e.message : String(e));
      }
    } finally {
      if (mountedRef.current) {
        setResolvingApprovals((prev) => {
          const next = { ...prev };
          delete next[aid];
          return next;
        });
      }
    }
  };

  const handleEvent = (ev: PipelineEventPayload) => {
    switch (ev.event) {
      case "preflight_result":
        setPreflight({
          ok: Boolean(ev.ok),
          checked_nodes: ev.checked_nodes ?? 0,
          eligible_nodes: ev.eligible_nodes ?? 0,
          missing_capabilities: ev.missing_capabilities ?? [],
          stage_assignments: ev.stage_assignments ?? {},
        });
        break;
      case "pipeline_started":
        setMaxLoops(ev.max_iterations ?? 3);
        break;
      case "stage_assigned": {
        const sid = ev.stage_id ?? "stage";
        setStageOrder((prev) => (prev.includes(sid) ? prev : [...prev, sid]));
        setStages((prev) => {
          const existing = prev[sid];
          return {
            ...prev,
            [sid]: {
              stage_id: sid,
              role: ev.role ?? existing?.role ?? "",
              node_id: ev.node_id ?? "",
              node_name: ev.node_name ?? "",
              model: ev.model ?? "",
              affinity_hit: Boolean(ev.affinity_hit),
              failover: existing?.failover ?? false,
              iteration: ev.iteration ?? 1,
              output: "",
            },
          };
        });
        break;
      }
      case "token_chunk": {
        const sid = ev.stage_id ?? "";
        const delta = ev.delta ?? "";
        if (!sid || !delta) break;
        setStages((prev) => {
          const cur = prev[sid];
          if (!cur) return prev;
          return {
            ...prev,
            [sid]: { ...cur, output: cur.output + delta },
          };
        });
        break;
      }
      case "node_failover": {
        const sid = ev.stage_id ?? "";
        if (!sid) break;
        setStages((prev) => {
          const cur = prev[sid];
          if (!cur) return prev;
          return {
            ...prev,
            [sid]: { ...cur, failover: true },
          };
        });
        break;
      }
      case "loop_retry":
        setLoopCount(ev.iteration ?? 0);
        setMaxLoops(ev.max_iterations ?? 3);
        break;
      case "tool_call_dispatched":
        setMcpTrace((prev) => [
          ...prev,
          {
            id: `${ev.stage_id}-${ev.tool}-${prev.length}`,
            stage_id: ev.stage_id ?? "",
            tool: ev.tool ?? "",
            target_node_id: ev.target_node_id ?? "",
            permission_tier: ev.permission_tier ?? "read_only",
            status: "dispatched",
          },
        ]);
        break;
      case "tool_call_approval_needed":
        setMcpTrace((prev) => [
          ...prev,
          {
            id: ev.approval_id ?? `${ev.stage_id}-${ev.tool}-${prev.length}`,
            stage_id: ev.stage_id ?? "",
            tool: ev.tool ?? "",
            target_node_id: ev.target_node_id ?? "",
            permission_tier: ev.permission_tier ?? "mutating",
            status: "approval_needed",
            approval_id: ev.approval_id,
          },
        ]);
        break;
      case "tool_call_result":
        setMcpTrace((prev) => {
          const matchIdx = [...prev]
            .reverse()
            .findIndex(
              (t) =>
                t.stage_id === (ev.stage_id ?? "") &&
                t.tool === (ev.tool ?? "") &&
                t.status !== "done" &&
                t.status !== "error",
            );
          if (matchIdx >= 0) {
            const idx = prev.length - 1 - matchIdx;
            return prev.map((t, i) =>
              i === idx
                ? {
                    ...t,
                    target_node_id: ev.target_node_id ?? t.target_node_id,
                    status: ev.ok ? "done" : "error",
                    latency_ms: ev.latency_ms,
                    output: ev.output,
                    truncated: ev.truncated,
                  }
                : t,
            );
          }
          return [
            ...prev,
            {
              id: `res-${ev.stage_id}-${ev.tool}-${prev.length}`,
              stage_id: ev.stage_id ?? "",
              tool: ev.tool ?? "",
              target_node_id: ev.target_node_id ?? "",
              permission_tier: "read_only",
              status: ev.ok ? "done" : "error",
              latency_ms: ev.latency_ms,
              output: ev.output,
              truncated: ev.truncated,
            },
          ];
        });
        break;
      case "pipeline_finished":
        setLoopLimitReached(Boolean(ev.loop_limit_reached));
        if (ev.error) setError(ev.error);
        if (ev.final_artifact?.output) setFinalOutput(ev.final_artifact.output);
        break;
    }
  };

  const handleRun = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!prompt.trim() || running) return;
    setError("");
    setStages({});
    setStageOrder([]);
    setMcpTrace([]);
    setLoopCount(0);
    setLoopLimitReached(false);
    setFinalOutput("");
    setRunning(true);

    const ctrl = new AbortController();
    abortRef.current = ctrl;
    try {
      await runPipelineStream({ prompt: prompt.trim(), ...currentPayload() }, handleEvent, ctrl.signal);
    } catch (err) {
      if ((err as Error).name !== "AbortError") {
        setError(err instanceof Error ? err.message : String(err));
      }
    } finally {
      setRunning(false);
      abortRef.current = null;
    }
  };

  const handleStop = () => {
    abortRef.current?.abort();
  };

  return (
    <div className="flex flex-col h-full min-h-0 border-r border-border bg-surface overflow-hidden">
      <div className="flex items-center justify-between px-3 py-2 border-b border-border bg-raised">
        <h2 className="text-[11px] uppercase tracking-wider text-muted">Pipelines</h2>
        <div className="flex items-center gap-1">
          <button
            type="button"
            onClick={() => setShowSpecEditor((v) => !v)}
            className="btn text-[10px] px-2 py-0.5"
          >
            {showSpecEditor ? "hide spec" : "edit spec"}
          </button>
          <button type="button" onClick={handlePreflight} className="btn text-[10px] px-2 py-0.5">
            pre-flight
          </button>
        </div>
      </div>

      <div className="flex-1 overflow-y-auto min-h-0 p-2 space-y-2 text-xs">
        <div className="p-2 border border-border rounded bg-raised/30">
          <div className="flex items-center justify-between">
            <span className="font-medium text-foreground">
              {preset?.name ?? "Architect -> Coder -> Critic"}
            </span>
            <span className="text-[10px] text-muted">
              Loop {loopCount}/{maxLoops}
              {loopLimitReached ? " (limit reached)" : ""}
            </span>
          </div>
          {showSpecEditor && (
            <textarea
              value={specText}
              onChange={(e) => setSpecText(e.target.value)}
              rows={8}
              className="field w-full mt-2 p-1.5 font-mono text-[10px]"
              placeholder="JSON or YAML pipeline spec"
            />
          )}
        </div>

        <form onSubmit={handleRun} className="space-y-1.5">
          <textarea
            value={prompt}
            onChange={(e) => setPrompt(e.target.value)}
            rows={3}
            placeholder="Describe task for Architect -> Coder -> Critic pipeline..."
            className="field w-full p-2 text-xs"
            disabled={running}
          />
          <div className="flex gap-1">
            <button
              type="submit"
              disabled={running || !prompt.trim()}
              className="btn flex-1 text-xs py-1 bg-accent text-accent-ink"
            >
              {running ? "running pipeline…" : "run pipeline"}
            </button>
            {running && (
              <button type="button" onClick={handleStop} className="btn text-xs px-2 py-1 text-destructive">
                stop
              </button>
            )}
          </div>
        </form>

        {/* Pre-Flight Capability Gate Indicator */}
        {preflight && (
          <div
            className={`p-2 rounded border text-[10px] ${
              preflight.ok
                ? "border-success/40 bg-success/10"
                : "border-destructive/40 bg-destructive/10"
            }`}
          >
            <div className="font-medium">
              Pre-Flight Gate: {preflight.ok ? "PASS" : "BLOCKED"} ({preflight.eligible_nodes}/
              {preflight.checked_nodes} eligible nodes)
            </div>
            {preflight.missing_capabilities.map((m, i) => (
              <div key={i} className="text-destructive mt-0.5">
                [{m.stage_id}] {m.kind}: {m.detail}
              </div>
            ))}
          </div>
        )}

        {error && (
          <div className="p-2 text-[11px] text-destructive border border-destructive/30 rounded bg-destructive/10">
            {error}
          </div>
        )}

        {/* Stage Progress & Streaming Tokens */}
        {stageOrder.map((sid) => {
          const s = stages[sid];
          if (!s) return null;
          return (
            <div key={sid} className="card space-y-1">
              <div className="flex items-center gap-1 flex-wrap">
                <span className="font-medium text-foreground">{s.stage_id}</span>
                <span className="px-1 py-0.2 text-[10px] border border-border rounded text-muted">
                  {s.node_name || s.node_id.slice(0, 8)}
                </span>
                <span className="px-1 py-0.2 text-[10px] border border-border rounded text-muted truncate max-w-[140px]">
                  {s.model}
                </span>
                {s.affinity_hit && (
                  <span className="px-1 py-0.2 text-[9px] border border-success/40 text-success rounded">
                    KV-HIT
                  </span>
                )}
                {s.failover && (
                  <span className="px-1 py-0.2 text-[9px] border border-warning/40 text-warning rounded">
                    FAILOVER
                  </span>
                )}
                <span className="ml-auto text-[10px] text-muted">iter {s.iteration}</span>
              </div>
              {s.output && (
                <pre className="whitespace-pre-wrap text-[10px] text-muted bg-raised/40 p-1.5 rounded max-h-40 overflow-y-auto">
                  {s.output}
                </pre>
              )}
            </div>
          );
        })}

        {/* Cross-Node MCP Trace & Interactive Approvals */}
        {mcpTrace.length > 0 && (
          <div className="space-y-1">
            <div className="text-[10px] uppercase tracking-wider text-muted">MCP Tool Trace</div>
            {mcpTrace.map((t) => (
              <div key={t.id} className="p-1.5 border border-border rounded bg-raised/30 text-[10px] space-y-1">
                <div className="flex items-center gap-1 flex-wrap">
                  <span className="font-medium">{t.tool}</span>
                  <span className="text-muted">@{t.target_node_id.slice(0, 8) || "local"}</span>
                  <span className="px-1 border border-border rounded text-[9px]">{t.permission_tier}</span>
                  <span className="ml-auto text-muted">
                    {t.status}
                    {t.latency_ms != null ? ` · ${t.latency_ms}ms` : ""}
                  </span>
                </div>
                {t.status === "approval_needed" && t.approval_id && (
                  <div className="flex gap-1">
                    <button
                      type="button"
                      disabled={Boolean(resolvingApprovals[t.approval_id])}
                      onClick={() => void handleApproval(t, true)}
                      className="btn px-2 py-0.5 text-[10px] bg-success/20 border-success text-success disabled:opacity-50"
                    >
                      {resolvingApprovals[t.approval_id] ? "saving…" : "approve"}
                    </button>
                    <button
                      type="button"
                      disabled={Boolean(resolvingApprovals[t.approval_id])}
                      onClick={() => void handleApproval(t, false)}
                      className="btn px-2 py-0.5 text-[10px] bg-destructive/20 border-destructive text-destructive disabled:opacity-50"
                    >
                      deny
                    </button>
                  </div>
                )}
                {t.output && (
                  <pre className="whitespace-pre-wrap text-[9px] text-muted max-h-24 overflow-y-auto">
                    {t.output}
                  </pre>
                )}
              </div>
            ))}
          </div>
        )}

        {finalOutput && (
          <div className="p-2 border border-success/40 rounded bg-success/5">
            <div className="text-[10px] uppercase tracking-wider text-success mb-1">Final Artifact</div>
            <pre className="whitespace-pre-wrap text-[10px] text-foreground max-h-48 overflow-y-auto">
              {finalOutput}
            </pre>
          </div>
        )}
      </div>
    </div>
  );
}
