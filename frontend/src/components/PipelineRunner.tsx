// Multi-Agent Pipeline Runner & Cross-Node MCP Trace panel.
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useWorkspace } from "../lib/store";
import { TactileSwitch } from "./TactileSwitch";
import {
  getAdminKey,
  getPipelinePresets,
  listNodes,
  preflightPipeline,
  resolveMcpApproval,
  runPipelineStream,
  type NodeInfo,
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
  trace_id?: string | null;
  startedAt: number;
  finishedAt?: number;
  approxTokens: number;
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
  args?: unknown;
  latency_ms?: number;
  output?: string;
  truncated?: boolean;
}

export function PipelineRunner() {
  const {
    activeActivity,
    focusNodeSettings,
    pushToast,
    pipelineLaunchRequest,
    clearPipelineLaunch,
    openTrace,
  } = useWorkspace();

  const [preset, setPreset] = useState<PipelineSpec | null>(null);
  const [specText, setSpecText] = useState("");
  const [showSpecEditor, setShowSpecEditor] = useState(false);
  const [prompt, setPrompt] = useState("");
  const [preflight, setPreflight] = useState<PreflightReport | null>(null);
  const [running, setRunning] = useState(false);
  const [error, setError] = useState("");
  const [stages, setStages] = useState<Record<string, StageState>>({});
  const [stageOrder, setStageOrder] = useState<string[]>([]);
  const [activeStageId, setActiveStageId] = useState<string | null>(null);
  const [mcpTrace, setMcpTrace] = useState<McpTraceItem[]>([]);
  const [loopCount, setLoopCount] = useState(0);
  const [maxLoops, setMaxLoops] = useState(3);
  const [loopLimitReached, setLoopLimitReached] = useState(false);
  const [finalOutput, setFinalOutput] = useState("");
  const [resolvingApprovals, setResolvingApprovals] = useState<Record<string, boolean>>({});
  const [nodeMap, setNodeMap] = useState<Record<string, NodeInfo>>({});
  const [nowTick, setNowTick] = useState(() => Date.now());

  const abortRef = useRef<AbortController | null>(null);
  const mountedRef = useRef(true);
  const promptRef = useRef<HTMLTextAreaElement>(null);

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

  useEffect(() => {
    if (activeActivity !== "pipelines" || !getAdminKey()) return;
    let cancelled = false;
    void listNodes()
      .then((list) => {
        if (cancelled) return;
        const map: Record<string, NodeInfo> = {};
        for (const n of list) map[n.node_id] = n;
        setNodeMap(map);
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [activeActivity]);

  useEffect(() => {
    if (!running) return;
    const timer = window.setInterval(() => setNowTick(Date.now()), 250);
    return () => window.clearInterval(timer);
  }, [running]);

  useEffect(() => {
    if (!pipelineLaunchRequest) return;
    const req = pipelineLaunchRequest;
    clearPipelineLaunch();
    if (req.prompt) setPrompt(req.prompt);
    requestAnimationFrame(() => promptRef.current?.focus());
  }, [pipelineLaunchRequest, clearPipelineLaunch]);

  const currentPayload = useCallback(() => {
    if (showSpecEditor && specText.trim()) {
      return { spec_text: specText };
    }
    return preset ? { spec: preset } : {};
  }, [showSpecEditor, specText, preset]);

  const handlePreflight = useCallback(async () => {
    setError("");
    try {
      const report = await preflightPipeline(currentPayload());
      setPreflight(report);
      pushToast({
        tone: report.ok ? "success" : "warning",
        title: report.ok ? "Pre-flight capability gate passed" : "Pre-flight capability gate blocked",
        detail: `${report.eligible_nodes}/${report.checked_nodes} eligible nodes`,
      });
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }, [currentPayload, pushToast]);

  const handleApproval = useCallback(
    async (item: McpTraceItem, approved: boolean) => {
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
        pushToast({
          tone: approved ? "success" : "info",
          title: `MCP ${item.tool} ${approved ? "approved" : "denied"}`,
        });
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
    },
    [pushToast, resolvingApprovals],
  );

  const handleEvent = useCallback(
    (ev: PipelineEventPayload) => {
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
          const now = Date.now();
          setActiveStageId(sid);
          setStageOrder((prev) => (prev.includes(sid) ? prev : [...prev, sid]));
          setStages((prev) => {
            const updated: Record<string, StageState> = {};
            for (const [k, v] of Object.entries(prev)) {
              updated[k] = k !== sid && !v.finishedAt ? { ...v, finishedAt: now } : v;
            }
            const existing = prev[sid];
            updated[sid] = {
              stage_id: sid,
              role: ev.role ?? existing?.role ?? "",
              node_id: ev.node_id ?? "",
              node_name: ev.node_name ?? "",
              model: ev.model ?? "",
              affinity_hit: Boolean(ev.affinity_hit),
              failover: existing?.failover ?? false,
              iteration: ev.iteration ?? 1,
              trace_id: ev.trace_id ?? existing?.trace_id ?? null,
              startedAt: now,
              approxTokens: 0,
              output: "",
            };
            return updated;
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
              [sid]: {
                ...cur,
                approxTokens: cur.approxTokens + Math.max(1, Math.round(delta.length / 4)),
                output: cur.output + delta,
              },
            };
          });
          break;
        }
        case "node_failover": {
          const sid = ev.stage_id ?? "";
          pushToast({
            tone: "warning",
            title: `Pipeline failover on stage ${sid || "unknown"}`,
            detail: ev.reason || `${ev.failed_node_id ?? ""} -> ${ev.new_node_id ?? "retry"}`,
          });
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
              args: ev.args,
              status: "dispatched",
            },
          ]);
          break;
        case "tool_call_approval_needed": {
          const item: McpTraceItem = {
            id: ev.approval_id ?? `${ev.stage_id}-${ev.tool}-${Date.now()}`,
            stage_id: ev.stage_id ?? "",
            tool: ev.tool ?? "",
            target_node_id: ev.target_node_id ?? "",
            permission_tier: ev.permission_tier ?? "mutating",
            approval_id: ev.approval_id,
            args: ev.args,
            status: "approval_needed",
          };
          setMcpTrace((prev) => [...prev, item]);
          const nodeName =
            nodeMap[item.target_node_id]?.hostname ||
            nodeMap[item.target_node_id]?.name ||
            item.target_node_id.slice(0, 8) ||
            "local";
          pushToast({
            tone: "warning",
            durationMs: 12000,
            title: `MCP Approval Required: ${item.tool}`,
            detail: `Target ${nodeName} (${item.permission_tier})`,
            action: item.approval_id
              ? {
                  label: "Approve",
                  onClick: () => void handleApproval(item, true),
                }
              : undefined,
          });
          break;
        }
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
        case "pipeline_finished": {
          const doneAt = Date.now();
          setActiveStageId(null);
          setStages((prev) => {
            const updated: Record<string, StageState> = {};
            for (const [k, v] of Object.entries(prev)) {
              updated[k] = v.finishedAt ? v : { ...v, finishedAt: doneAt };
            }
            return updated;
          });
          setLoopLimitReached(Boolean(ev.loop_limit_reached));
          if (ev.error) setError(ev.error);
          if (ev.final_artifact?.output) setFinalOutput(ev.final_artifact.output);
          break;
        }
      }
    },
    [handleApproval, nodeMap, pushToast],
  );

  const pendingApprovals = useMemo(
    () => mcpTrace.filter((t) => t.status === "approval_needed" && Boolean(t.approval_id)),
    [mcpTrace],
  );

  const stepperIds = useMemo(() => {
    const presetIds =
      preset?.stages.flatMap((step) =>
        "stage_id" in step ? [step.stage_id] : step.parallel.map((p) => p.stage_id),
      ) ?? ["architect", "coder", "critic"];
    const merged = [...presetIds];
    for (const sid of stageOrder) {
      if (!merged.includes(sid)) merged.push(sid);
    }
    return merged;
  }, [preset, stageOrder]);

  if (activeActivity !== "pipelines") return null;

  const handleRun = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!prompt.trim() || running) return;
    setError("");
    setStages({});
    setStageOrder([]);
    setActiveStageId(null);
    setMcpTrace([]);
    setLoopCount(0);
    setLoopLimitReached(false);
    setFinalOutput("");
    setRunning(true);

    const ctrl = new AbortController();
    abortRef.current = ctrl;
    try {
      await runPipelineStream(
        { prompt: prompt.trim(), ...currentPayload() },
        handleEvent,
        ctrl.signal,
      );
    } catch (err) {
      if ((err as Error).name !== "AbortError") {
        setError(err instanceof Error ? err.message : String(err));
      }
    } finally {
      setRunning(false);
      setActiveStageId(null);
      abortRef.current = null;
    }
  };

  const handleStop = () => {
    abortRef.current?.abort();
  };

  return (
    <div className="flex flex-col h-full min-h-0 bg-panel overflow-hidden">
      <div className="sticky top-0 z-10 flex items-center justify-between gap-1 px-3 py-2 border-b border-border bg-elevated/80 backdrop-blur-sm shrink-0">
        <h2 className="text-[11px] uppercase tracking-wider text-muted">Pipelines</h2>
        <div className="flex items-center gap-1">
          <TactileSwitch
            pressed={showSpecEditor}
            onClick={() => setShowSpecEditor((v) => !v)}
            label={showSpecEditor ? "Hide Spec" : "Edit Spec"}
          />
          <button type="button" onClick={() => void handlePreflight()} className="btn text-[10px] px-2 py-0.5">
            Pre-Flight
          </button>
        </div>
      </div>

      <div className="flex-1 overflow-y-auto min-h-0 p-2 space-y-2 text-xs">
        {/* High-Visibility Inline MCP Tool Approval Banner */}
        {pendingApprovals.map((item) => {
          const aid = item.approval_id!;
          const targetNode = nodeMap[item.target_node_id];
          const targetLabel =
            targetNode?.hostname ||
            targetNode?.name ||
            item.target_node_id.slice(0, 10) ||
            "local";
          const targetIp = targetNode?.tailscale_ip || targetNode?.address;
          return (
            <div
              key={`banner-${aid}`}
              className="rounded-md border-2 border-warning/80 bg-warning/15 p-2.5 space-y-1.5 shadow-lg"
            >
              <div className="flex items-center justify-between gap-2 flex-wrap">
                <div className="flex items-center gap-1.5">
                  <span className="led-dot led-dot-warn" />
                  <span className="font-semibold text-warning text-[11px] uppercase tracking-wide">
                    MCP Approval Required
                  </span>
                </div>
                <span className="pill px-1.5 py-0 text-[9px] border-warning/50 text-warning uppercase">
                  {item.permission_tier}
                </span>
              </div>
              <div className="text-[11px] text-foreground metric-num">
                Tool <code className="text-accent font-mono">{item.tool}</code> on{" "}
                <strong>{targetLabel}</strong>
                {targetIp ? <span className="text-muted"> ({targetIp})</span> : null}
              </div>
              {item.args !== undefined && (
                <pre className="whitespace-pre-wrap break-words text-[10px] font-mono bg-recessed/90 border border-border rounded p-1.5 max-h-24 overflow-y-auto text-foreground/90">
                  {JSON.stringify(item.args, null, 2)}
                </pre>
              )}
              <div className="flex gap-1.5 pt-0.5">
                <TactileSwitch
                  pressed={false}
                  variant="success"
                  disabled={Boolean(resolvingApprovals[aid])}
                  onClick={() => void handleApproval(item, true)}
                  label={resolvingApprovals[aid] ? "approving…" : "Approve Execution"}
                />
                <TactileSwitch
                  pressed={false}
                  variant="danger"
                  disabled={Boolean(resolvingApprovals[aid])}
                  onClick={() => void handleApproval(item, false)}
                  label="Deny"
                />
              </div>
            </div>
          );
        })}

        <div className="p-2 border border-border rounded bg-elevated/30">
          <div className="flex items-center justify-between gap-2">
            <span className="font-medium text-foreground">
              {preset?.name ?? "Architect -> Coder -> Critic"}
            </span>
            <span className="pill px-1.5 py-0 text-[10px] metric-num text-foreground">
              Iter {loopCount}/{maxLoops}
              {loopLimitReached ? " · limit" : ""}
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

        {/* Horizontal Pipeline Stage Stepper */}
        <div className="flex items-stretch gap-1 overflow-x-auto pb-1">
          {stepperIds.map((sid, idx) => {
            const st = stages[sid];
            const isActive = activeStageId === sid;
            const isDone = Boolean(st?.finishedAt);
            const nodeInfo = st?.node_id ? nodeMap[st.node_id] : undefined;
            const ip = nodeInfo?.tailscale_ip || nodeInfo?.address || "";
            const elapsedSec = st
              ? Math.max(0.1, ((st.finishedAt ?? nowTick) - st.startedAt) / 1000)
              : 0;
            const tps = st && elapsedSec > 0 ? Math.round(st.approxTokens / elapsedSec) : 0;

            return (
              <div key={sid} className="flex items-center gap-1 flex-1 min-w-[6.5rem]">
                <div
                  className={`flex-1 rounded border p-1.5 text-[10px] transition-colors ${
                    isActive
                      ? "border-accent bg-accent/10"
                      : isDone
                        ? "border-success/45 bg-success/10"
                        : "border-border bg-recessed/50"
                  }`}
                >
                  <div className="flex items-center gap-1">
                    <span
                      className={`led-dot ${
                        isActive
                          ? "led-dot-accent"
                          : isDone
                            ? "led-dot-success"
                            : ""
                      }`}
                    />
                    <span className="font-medium capitalize text-foreground truncate">{sid}</span>
                    {st && <span className="ml-auto metric-num text-muted">#{st.iteration}</span>}
                  </div>
                  {st ? (
                    <div className="mt-1 space-y-0.5 text-[9px] text-muted metric-num">
                      <div className="truncate text-foreground/90">
                        {st.node_name || st.node_id.slice(0, 8)}
                        {ip ? ` · ${ip}` : ""}
                      </div>
                      <div className="flex items-center justify-between gap-1">
                        <span>{elapsedSec.toFixed(1)}s</span>
                        <span>{tps} tok/s</span>
                      </div>
                    </div>
                  ) : (
                    <div className="mt-1 text-[9px] text-muted">pending</div>
                  )}
                </div>
                {idx < stepperIds.length - 1 && (
                  <span className="text-muted text-[10px] shrink-0">→</span>
                )}
              </div>
            );
          })}
        </div>

        <form onSubmit={handleRun} className="space-y-1.5">
          <textarea
            ref={promptRef}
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
              className="btn btn-primary flex-1 text-xs py-1"
            >
              {running ? "running pipeline…" : "Run Pipeline"}
            </button>
            {running && (
              <button type="button" onClick={handleStop} className="btn text-xs px-2 py-1 text-destructive">
                stop
              </button>
            )}
          </div>
        </form>

        {/* Actionable Pre-Flight Capability Gate */}
        {preflight && (
          <div
            className={`p-2 rounded border text-[10px] space-y-1.5 ${
              preflight.ok
                ? "border-success/40 bg-success/10"
                : "border-destructive/50 bg-destructive/10"
            }`}
          >
            <div className="flex items-center justify-between gap-2">
              <span className="font-semibold metric-num">
                Pre-Flight Gate: {preflight.ok ? "PASS" : "BLOCKED"} ({preflight.eligible_nodes}/
                {preflight.checked_nodes} eligible)
              </span>
              {!preflight.ok && (
                <button
                  type="button"
                  onClick={() => focusNodeSettings()}
                  className="btn px-1.5 py-0.5 text-[10px] border-destructive/50 text-foreground"
                >
                  Node Settings →
                </button>
              )}
            </div>
            {preflight.missing_capabilities.map((m, i) => (
              <div
                key={i}
                className="flex items-start justify-between gap-1.5 rounded border border-destructive/30 bg-recessed/60 p-1.5"
              >
                <div className="min-w-0">
                  <span className="pill px-1 py-0 text-[9px] uppercase text-destructive border-destructive/40 mr-1">
                    {m.kind}
                  </span>
                  <span className="font-medium text-foreground">[{m.stage_id}]</span>{" "}
                  <span className="text-muted">{m.detail}</span>
                </div>
                <button
                  type="button"
                  onClick={() => focusNodeSettings()}
                  className="btn px-1.5 py-0 text-[9px] shrink-0"
                >
                  Fix
                </button>
              </div>
            ))}
          </div>
        )}

        {error && (
          <div className="p-2 text-[11px] text-destructive border border-destructive/30 rounded bg-destructive/10">
            {error}
          </div>
        )}

        {/* Actionable Empty State */}
        {stageOrder.length === 0 && !running && !finalOutput && (
          <div className="card p-3 text-center space-y-2">
            <div className="text-xs font-medium text-foreground">Pipeline Ready</div>
            <div className="text-[11px] text-muted">
              Verify node roles, VRAM headroom, and MCP tools or launch a preset run.
            </div>
            <div className="flex items-center justify-center gap-1.5 flex-wrap">
              <button
                type="button"
                onClick={() => void handlePreflight()}
                className="btn px-2.5 py-1 text-[11px]"
              >
                Run Pre-Flight Check
              </button>
              <button
                type="button"
                onClick={() => {
                  if (!prompt.trim()) {
                    setPrompt("Audit workspace code quality, propose minimal fixes, and verify tests.");
                  }
                  requestAnimationFrame(() => promptRef.current?.focus());
                }}
                className="btn btn-primary px-2.5 py-1 text-[11px]"
              >
                Prefill Preset Prompt
              </button>
            </div>
          </div>
        )}

        {/* Stage Progress & Streaming Tokens */}
        {stageOrder.map((sid) => {
          const s = stages[sid];
          if (!s) return null;
          const elapsedSec = Math.max(0.1, ((s.finishedAt ?? nowTick) - s.startedAt) / 1000);
          const tps = Math.round(s.approxTokens / elapsedSec);
          const nodeInfo = s.node_id ? nodeMap[s.node_id] : undefined;
          const ip = nodeInfo?.tailscale_ip || nodeInfo?.address || "";
          return (
            <div key={sid} className="card space-y-1">
              <div className="flex items-center gap-1 flex-wrap">
                <span className="font-medium text-foreground capitalize">{s.stage_id}</span>
                <span className="pill px-1 py-0 text-[10px] metric-num">
                  {s.node_name || s.node_id.slice(0, 8)}
                  {ip ? ` (${ip})` : ""}
                </span>
                <span className="pill px-1 py-0 text-[10px] font-mono truncate max-w-[140px]">
                  {s.model}
                </span>
                {s.affinity_hit && (
                  <span className="px-1 py-0 text-[9px] border border-success/40 bg-success/10 text-success rounded">
                    KV-Pinned
                  </span>
                )}
                {s.failover && (
                  <span className="px-1 py-0 text-[9px] border border-warning/45 bg-warning/10 text-warning rounded">
                    FAILOVER
                  </span>
                )}
                {s.trace_id && (
                  <button
                    type="button"
                    onClick={() => {
                      if (s.trace_id) openTrace(s.trace_id);
                    }}
                    className="px-1 py-0 text-[9px] border border-border rounded text-muted hover:text-accent"
                    title="Open the trace waterfall for this stage"
                  >
                    Trace
                  </button>
                )}
                <span className="ml-auto text-[10px] text-muted metric-num">
                  Iter {s.iteration} · {elapsedSec.toFixed(1)}s · {tps} tok/s
                </span>
              </div>
              {s.output && (
                <pre className="whitespace-pre-wrap text-[10px] text-muted bg-recessed/70 p-1.5 rounded max-h-40 overflow-y-auto font-mono">
                  {s.output}
                </pre>
              )}
            </div>
          );
        })}

        {/* Cross-Node MCP Trace */}
        {mcpTrace.length > 0 && (
          <div className="space-y-1">
            <div className="text-[10px] uppercase tracking-wider text-muted">MCP Tool Trace</div>
            {mcpTrace.map((t) => (
              <div key={t.id} className="p-1.5 border border-border rounded bg-elevated/30 text-[10px] space-y-1">
                <div className="flex items-center gap-1 flex-wrap metric-num">
                  <span className="font-medium text-foreground">{t.tool}</span>
                  <span className="text-muted">@{t.target_node_id.slice(0, 8) || "local"}</span>
                  <span className="pill px-1 py-0 text-[9px]">{t.permission_tier}</span>
                  <span className="ml-auto text-muted">
                    {t.status}
                    {t.latency_ms != null ? ` · ${t.latency_ms}ms` : ""}
                  </span>
                </div>
                {t.output && (
                  <pre className="whitespace-pre-wrap text-[9px] text-muted max-h-24 overflow-y-auto font-mono">
                    {t.output}
                  </pre>
                )}
              </div>
            ))}
          </div>
        )}

        {finalOutput && (
          <div className="p-2 border border-success/40 rounded bg-success/10">
            <div className="text-[10px] uppercase tracking-wider text-success mb-1">Final Artifact</div>
            <pre className="whitespace-pre-wrap text-[10px] text-foreground max-h-48 overflow-y-auto font-mono">
              {finalOutput}
            </pre>
          </div>
        )}
      </div>
    </div>
  );
}
