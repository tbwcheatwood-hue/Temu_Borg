// AI assistant panel: the existing chat interface, preserved and docked into
// the IDE. Conversation history, model routing, tool execution, and swarm
// orchestration all go through the same backend APIs as before.
import { useCallback, useEffect, useRef, useState } from "react";
import { ConversationPane } from "./ConversationPane";
import { MarkdownMessage } from "./MarkdownMessage";
import { DiffCardGroup } from "./DiffCard";
import { ToolCard } from "./ToolCard";
import { TelemetryFooter } from "./TelemetryFooter";
import { ContextMeter } from "./ContextMeter";
import { ContextAutocomplete, type AutocompleteAction } from "./ContextAutocomplete";
import { buildContextPayload, type ContextAttachment } from "../lib/context";
import { estimateAttachmentsTokens, estimateMessagesTokens, estimateTokens } from "../lib/tokens";
import { parseDetectedChanges } from "../lib/diffParser";
import { parseThinking } from "../lib/thinking";
import { useWorkspace } from "../lib/store";
import { useConversations, type ConversationMeta } from "../lib/conversations";
import { publishChatSnapshot } from "../lib/chatRuntime";
import {
  diagnosisMarkdown,
  diagnosticTargetName,
  isDiagnosticPrompt,
  runDiagnosis,
  selectDiagnosis,
  useDiagnostics,
} from "../lib/diagnostics";
import { useTelemetrySocket } from "../lib/telemetrySocket";
import {
  ApiError,
  agentCompletion,
  chatCompletion,
  checkpointDiff,
  checkpointRevert,
  fsRead,
  getApiKey,
  getContextBudget,
  health,
  listModels,
  listNodes,
  listOllamaModels,
  resolveAgentApproval,
  submitTask,
  cancelTask,
  type AgentEvent,
  type CheckpointDiff,
  type ContextBudgetResponse,
  type DiffDecisionRecord,
  type IdeMode,
  type ModelInfo,
  type ResponseTelemetry,
  type RunMode,
  type ToolCardItem,
  type WorkflowView,
  workspacePng,
} from "../lib/api";

const AUTO_MODEL = "(auto: first loaded)";
const QR_NAME = /qr-[0-9a-fA-F]+\.png/g;

function formatVram(used: number | null, total: number | null): string {
  const gib = (bytes: number) => `${(bytes / 1024 ** 3).toFixed(1)} GiB`;
  if (used == null) return total == null ? "VRAM unknown" : gib(total);
  return `${gib(used)} / ${total == null ? "?" : gib(total)}`;
}
export { formatVram };
function formatTemp(celsius: number | null | undefined): string {
  if (celsius == null || Number.isNaN(celsius)) return "—";
  return `${Math.round(celsius)}°`;
}
export { formatTemp };
function formatFan(rpm: number | null | undefined, percent: number | null | undefined): string {
  if (rpm != null && !Number.isNaN(rpm)) return `${Math.round(rpm)} rpm`;
  if (percent != null && !Number.isNaN(percent)) return `${Math.round(percent)}%`;
  return "—";
}
export { formatFan };
function formatGb(bytes: number | null | undefined): string {
  if (bytes == null || Number.isNaN(bytes)) return "—";
  const hundredths = Math.round((bytes * 100) / 1024 ** 3);
  return `${(hundredths / 100).toFixed(2)}gb`;
}
export { formatGb };
function vramPercent(used: number | null | undefined, total: number | null | undefined): string {
  if (used == null || total == null || total === 0 || Number.isNaN(used) || Number.isNaN(total)) return "—";
  return `${Math.round((used / total) * 100)}%`;
}
export { vramPercent };
type IdePlan = {
  stack?: string;
  create?: unknown;
  modify?: unknown;
  verify?: string;
  steps?: unknown;
};

type TimelineStep = {
  id: string;
  label: string;
  node: string;
  ms?: number;
  pending: boolean;
};

function asList(value: unknown): string[] {
  if (!Array.isArray(value)) return [];
  return value.map((item) => (typeof item === "string" ? item : JSON.stringify(item)));
}

function argText(value: unknown, key: string): string {
  if (!value || typeof value !== "object") return "";
  const raw = (value as Record<string, unknown>)[key];
  return typeof raw === "string" ? raw : "";
}

function resultLabel(event: AgentEvent, args: unknown): string {
  const name = event.name || "tool";
  const mark = event.ok ? "PASS" : "FAIL";
  if (name === "list_files") {
    const n = (event.output || "").split("\n").filter((line) => line && line !== "(no files)" && line !== "[truncated]").length;
    return `Listed ${n} files`;
  }
  if (name === "search_code") {
    const n = (event.output || "").split("\n").filter(Boolean).length;
    return `Searched code · ${n} hits`;
  }
  if (name === "read_file") return `Read ${argText(args, "path") || "file"}`;
  if (name === "write_file" || name === "edit_file" || name === "delete_file") {
    return `Edited ${argText(args, "path") || "file"}`;
  }
  if (name === "run_command") {
    const cmd = argText(args, "cmd") || argText(args, "command") || "command";
    return `Ran ${cmd} (${mark})`;
  }
  return `${name} (${mark})`;
}

function collapseEdits(steps: TimelineStep[]): TimelineStep[] {
  const out: TimelineStep[] = [];
  for (const step of steps) {
    const prev = out[out.length - 1];
    if (step.label.startsWith("Edited ") && prev?.label.startsWith("Edited ") && !step.pending && !prev.pending) {
      const prevN = prev.label.includes(" files") ? Number(prev.label.match(/(\d+)/)?.[1] ?? 1) : 1;
      out[out.length - 1] = {
        ...prev,
        label: `Edited ${prevN + 1} files`,
        ms: (prev.ms ?? 0) + (step.ms ?? 0),
        node: step.node || prev.node,
      };
    } else {
      out.push(step);
    }
  }
  return out;
}

function qrNames(...chunks: Array<string | null | undefined>): string[] {
  const found = new Set<string>();
  for (const chunk of chunks) {
    if (!chunk) continue;
    for (const match of chunk.matchAll(QR_NAME)) found.add(match[0]);
  }
  return [...found];
}

function QrPicture({ name }: { name: string }) {
  const [src, setSrc] = useState("");
  useEffect(() => {
    let drop = false;
    let url = "";
    workspacePng(name)
      .then((next) => {
        if (drop) URL.revokeObjectURL(next);
        else {
          url = next;
          setSrc(next);
        }
      })
      .catch(() => setSrc(""));
    return () => {
      drop = true;
      if (url) URL.revokeObjectURL(url);
    };
  }, [name]);
  if (!src) return null;
  return (
    <a href={src} download={name} className="inline-block mt-2 bg-white p-2">
      <img src={src} alt={name} width={192} height={192} className="h-48 w-48" style={{ imageRendering: "pixelated" }} />
    </a>
  );
}

export function AssistantPanel() {
  const {
    setAssistantVisible,
    openFiles,
    activeFile,
    editorSelection,
    getActiveTerminalContext,
    workspaceFiles,
    refreshWorkspaceFiles,
    openFile,
    reloadOpenFile,
    pendingAssistantDraft,
    clearAssistantDraft,
    pendingChatAttachment,
    clearChatAttachment,
    noteAgentTouch,
    clearAgentTouched,
    openTrace,
    diagnoseRequest,
    clearDiagnosisRequest,
    setCenterTab,
    pushToast,
    focusedNodeId: focusedNode,
  } = useWorkspace();
  const [apiKey] = useState(getApiKey);
  const [models, setModels] = useState<ModelInfo[]>([]);
  const [, setStatus] = useState("checking…");
  const [model, setModel] = useState(AUTO_MODEL);
  const [prompt, setPrompt] = useState("");
  const [attachments, setAttachments] = useState<ContextAttachment[]>([]);
  const [autoAttachActive, setAutoAttachActive] = useState(false);
  const [atTrigger, setAtTrigger] = useState<{ start: number; end: number; query: string } | null>(null);
  const [contextWarnings, setContextWarnings] = useState<string[]>([]);
  const chats = useConversations();
  const messages = chats.active?.messages ?? [];
  const diagnostics = useDiagnostics();
  const [output, setOutput] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [drawerOpen, setDrawerOpen] = useState(false);
  const [optionsOpen, setOptionsOpen] = useState(false);
  const [useTools, setUseTools] = useState(true);
  const [runMode, setRunMode] = useState<RunMode>("automatic");
  const [ideMode, setIdeMode] = useState<IdeMode>("agent");
  const [timeline, setTimeline] = useState<TimelineStep[]>([]);
  const [timelineOpen, setTimelineOpen] = useState(true);
  const [planCard, setPlanCard] = useState<IdePlan | null>(null);
  const [review, setReview] = useState<CheckpointDiff | null>(null);
  const [diffOpen, setDiffOpen] = useState(false);
  const [diffTab, setDiffTab] = useState("");
  const [kept, setKept] = useState(false);
  const [reverting, setReverting] = useState(false);
  const [stages, setStages] = useState<WorkflowView["nodes"]>([]);
  const [consensusLine, setConsensusLine] = useState("");
  const [protocol, setProtocol] = useState<"auto" | "native" | "assisted">("auto");
  const [backend, setBackend] = useState<"swarm" | "ollama" | "openai">("swarm");
  const [ollamaModels, setOllamaModels] = useState<string[]>([]);
  const [toolCards, setToolCards] = useState<ToolCardItem[]>([]);
  const [liveTelemetry, setLiveTelemetry] = useState<ResponseTelemetry | null>(null);
  const [contextBudget, setContextBudget] = useState<ContextBudgetResponse | null>(null);
  const localId = useRef("");
  const sessionIdRef = useRef<string>(crypto.randomUUID());
  const chatAbort = useRef<AbortController | null>(null);
  const orchId = useRef<string | null>(null);
  const generation = useRef(0);
  const metaReady = useRef(false);
  const thinkStartRef = useRef<number | null>(null);
  const thinkDurationRef = useRef<number | null>(null);
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const stickToBottomRef = useRef(true);
  const promptRef = useRef<HTMLTextAreaElement | null>(null);
  const openFilesRef = useRef(openFiles);
  openFilesRef.current = openFiles;
  const nodeNameRef = useRef("");
  const toolArgsRef = useRef<Map<string, unknown>>(new Map());

  const currentMeta = useCallback(
    (): ConversationMeta => ({ model, backend, protocol, runMode, tools: useTools }),
    [model, backend, protocol, runMode, useTools],
  );

  useEffect(() => {
    const meta = chats.active?.meta;
    if (meta) {
      setModel(meta.model || AUTO_MODEL);
      setBackend(meta.backend);
      setProtocol(meta.protocol);
      setRunMode(meta.runMode);
      setUseTools(meta.tools);
    }
    metaReady.current = true;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    if (!metaReady.current || !chats.active) return;
    chats.setMeta(chats.active.id, currentMeta());
  }, [chats.active, currentMeta, chats.setMeta]);

  const refreshModels = useCallback(async () => {
    try {
      setModels(await listModels());
    } catch (e) {
      setStatus(e instanceof ApiError && e.status === 401 ? "API key required" : "gateway unreachable");
    }
  }, []);

  useEffect(() => {
    let cancelled = false;
    const poll = async () => {
      try {
        const h = await health();
        if (cancelled) return;
        localId.current = h.node_id;
        setStatus(`${h.status} · node ${h.node_id.slice(0, 12)}`);
      } catch {
        if (!cancelled) setStatus("gateway offline");
      }
    };
    void poll();
    void refreshModels();
    const healthTimer = setInterval(poll, 2_000);
    const modelTimer = setInterval(refreshModels, 5_000);
    return () => {
      cancelled = true;
      clearInterval(healthTimer);
      clearInterval(modelTimer);
    };
  }, [refreshModels]);

  useEffect(() => {
    if (backend !== "ollama") return;
    let cancelled = false;
    listOllamaModels()
      .then((names) => {
        if (!cancelled) setOllamaModels(names);
      })
      .catch(() => {
        if (!cancelled) setOllamaModels([]);
      });
    return () => {
      cancelled = true;
    };
  }, [backend, apiKey]);

  useEffect(() => {
    if (backend === "ollama" && ollamaModels.length > 0 && !ollamaModels.includes(model)) {
      setModel(ollamaModels[0]);
    }
  }, [backend, ollamaModels, model]);

  useEffect(() => {
    let cancelled = false;
    const targetModel = model === AUTO_MODEL ? undefined : model;
    const pullBudget = async () => {
      try {
        const next = await getContextBudget(targetModel);
        if (!cancelled) setContextBudget(next);
      } catch {
        if (!cancelled) setContextBudget(null);
      }
    };
    void pullBudget();
    const timer = window.setInterval(() => void pullBudget(), 5_000);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, [model, messages.length, busy]);

  useEffect(() => {
    if (!drawerOpen) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") setDrawerOpen(false);
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [drawerOpen]);

  useEffect(() => {
    const el = scrollRef.current;
    if (!el || !stickToBottomRef.current) return;
    el.scrollTop = el.scrollHeight;
  }, [messages.length, output, busy]);

  const updateThinkingTimers = (fullText: string) => {
    if (!/<think>/i.test(fullText)) return;
    if (thinkStartRef.current === null) {
      thinkStartRef.current = Date.now();
    }
    const parsed = parseThinking(fullText);
    const hasThinkSeg = parsed.segments.some((seg) => seg.type === "think");
    if (hasThinkSeg && !parsed.hasOpenThink && thinkDurationRef.current === null && thinkStartRef.current !== null) {
      thinkDurationRef.current = Math.max(0, Date.now() - thinkStartRef.current);
    }
  };

  const reduceToolCardEvent = (current: ToolCardItem[], event: AgentEvent): ToolCardItem[] => {
    if (event.type === "tool_call_delta") {
      const id = event.id || `partial-${event.index ?? 0}`;
      const found = current.find((item) => item.id === id);
      if (!found) {
        return [
          ...current,
          {
            id,
            name: event.name || "tool",
            state: "assembling",
            argumentsPreview: event.arguments_delta || "",
          },
        ];
      }
      return current.map((item) =>
        item.id === id
          ? {
              ...item,
              name: event.name || item.name,
              argumentsPreview: `${item.argumentsPreview || ""}${event.arguments_delta || ""}`.slice(-1000),
            }
          : item,
      );
    }
    if (event.type === "tool_start") {
      const id = event.id || event.name || "tool";
      const existing = current.find((item) => item.id === id || (item.state === "assembling" && item.name === event.name));
      if (!existing) {
        return [
          ...current,
          {
            id,
            name: event.name || "tool",
            executionId: event.execution_id,
            sessionId: event.session_id,
            state: "running",
            arguments: event.arguments,
            timestampMs: event.timestamp_ms,
          },
        ];
      }
      return current.map((item) =>
        item.id === existing.id
          ? {
              ...item,
              id,
              name: event.name || item.name,
              executionId: event.execution_id ?? item.executionId,
              sessionId: event.session_id ?? item.sessionId,
              state: "running",
              arguments: event.arguments ?? item.arguments,
              timestampMs: event.timestamp_ms ?? item.timestampMs,
            }
          : item,
      );
    }
    if (event.type === "tool_request") {
      const id = event.id || event.name || "tool";
      const nextState: ToolCardItem["state"] = event.status === "finished" ? "completed" : "running";
      const found = current.some((item) => item.id === id);
      if (!found) {
        return [
          ...current,
          {
            id,
            name: event.name || "tool",
            state: nextState,
            arguments: event.arguments,
          },
        ];
      }
      return current.map((item) =>
        item.id === id
          ? {
              ...item,
              name: event.name || item.name,
              state: item.state === "approval_required" ? item.state : nextState,
              arguments: event.arguments ?? item.arguments,
            }
          : item,
      );
    }
    if (event.type === "tool_approval_required") {
      const id = event.id || event.name || "tool";
      const found = current.some((item) => item.id === id);
      const patch: Partial<ToolCardItem> = {
        state: "approval_required",
        approvalId: event.approval_id,
        approvalState: "pending",
        permissionTier: event.permission_tier,
        reason: event.reason,
        expiresAtMs: event.expires_at_ms,
        executionId: event.execution_id,
        sessionId: event.session_id,
        arguments: event.arguments,
        timestampMs: event.timestamp_ms,
      };
      if (!found) {
        return [...current, { id, name: event.name || "tool", ...patch } as ToolCardItem];
      }
      return current.map((item) => (item.id === id ? { ...item, ...patch } : item));
    }
    if (event.type === "tool_result") {
      const id = event.id || event.name || "tool";
      const finalState: ToolCardItem["state"] = event.ok
        ? "completed"
        : event.approval_state === "denied"
          ? "denied"
          : event.approval_state === "timed_out"
            ? "timed_out"
            : "error";
      const found = current.some((item) => item.id === id);
      const patch: Partial<ToolCardItem> = {
        state: finalState,
        approvalState: event.approval_state,
        output: event.output,
        stdout: event.stdout,
        stderr: event.stderr,
        preview: event.preview,
        durationMs: event.duration_ms,
        timestampMs: event.timestamp_ms,
      };
      if (!found) {
        return [...current, { id, name: event.name || "tool", ...patch } as ToolCardItem];
      }
      return current.map((item) => (item.id === id ? { ...item, ...patch } : item));
    }
    if (event.type === "tool_error") {
      const id = event.id || event.name || "tool";
      const errState: ToolCardItem["state"] =
        event.approval_state === "denied"
          ? "denied"
          : event.approval_state === "timed_out"
            ? "timed_out"
            : "error";
      const found = current.some((item) => item.id === id);
      const patch: Partial<ToolCardItem> = {
        state: errState,
        approvalState: event.approval_state,
        error: event.error,
        stderr: event.stderr,
        durationMs: event.duration_ms,
        timestampMs: event.timestamp_ms,
      };
      if (!found) {
        return [...current, { id, name: event.name || "tool", ...patch } as ToolCardItem];
      }
      return current.map((item) => (item.id === id ? { ...item, ...patch } : item));
    }
    return current;
  };

  const applyAgentEvent = (
    event: AgentEvent,
    streamed: { yes: boolean },
    cardAcc: { items: ToolCardItem[] },
    telemetryAcc: { value: ResponseTelemetry | null },
  ) => {
    if (event.type === "text" && event.delta) {
      streamed.yes = true;
      setOutput((current) => {
        const next = current + event.delta;
        updateThinkingTimers(next);
        return next;
      });
    }
    if (event.type === "status" && event.protocol) {
      setError("");
    }
    if (
      event.type === "tool_call_delta" ||
      event.type === "tool_start" ||
      event.type === "tool_request" ||
      event.type === "tool_approval_required" ||
      event.type === "tool_result" ||
      event.type === "tool_error"
    ) {
      cardAcc.items = reduceToolCardEvent(cardAcc.items, event);
      setToolCards(cardAcc.items);
    }
    if (event.type === "telemetry") {
      const nextTel: ResponseTelemetry = {
        scope: event.scope === "swarm" ? "swarm" : "agent",
        nodeId: event.node_id ?? null,
        nodeName: event.node_name ?? null,
        model: event.model ?? null,
        tokensGenerated: event.tokens_generated ?? null,
        tokensPerSec: event.tokens_per_sec ?? null,
        ttftMs: event.ttft_ms ?? null,
        totalDurationMs: event.total_duration_ms ?? null,
        toolDurationMs: event.tool_duration_ms ?? null,
        final: event.final_sample ?? false,
      };
      telemetryAcc.value = nextTel;
      setLiveTelemetry(nextTel);
    }
    if (event.type === "error" && event.message) {
      setError(event.message);
    }
    if (event.type === "done" && event.content) {
      setOutput((current) => {
        const next = current.includes(event.content || "") ? current : `${current}${current ? "\n" : ""}${event.content}`;
        updateThinkingTimers(next);
        return next;
      });
    }
  };

  const noteIdeEvent = (event: AgentEvent, mode: IdeMode) => {
    if (event.type === "telemetry" && event.node_name) nodeNameRef.current = event.node_name;
    if (event.type === "tool_start" && event.id) toolArgsRef.current.set(event.id, event.arguments);
    if (event.type === "file_changed" && event.path) {
      const path = event.path;
      noteAgentTouch(path);
      void refreshWorkspaceFiles(true);
      const existing = openFilesRef.current.find((file) => file.path === path);
      if (!existing) openFile(path);
      else {
        void fsRead(path)
          .then((body) => reloadOpenFile(path, body.content, true))
          .catch(() => undefined);
      }
    }
    if ((event.type === "checkpoint_created" || event.type === "turn_complete") && event.turn_id) {
      const turnId = event.turn_id;
      if (event.type === "turn_complete") {
        void checkpointDiff(turnId)
          .then((diff) => {
            if (diff.files.length > 0) {
              setReview(diff);
              setDiffTab(diff.files[0]?.path ?? "");
              setDiffOpen(false);
              setKept(false);
            }
          })
          .catch(() => undefined);
      }
    }
    if (event.type === "plan_ready" && mode === "plan" && event.plan && typeof event.plan === "object") {
      setPlanCard(event.plan as IdePlan);
    }
    if (event.type === "phase_change" && event.phase) {
      const phase = event.phase;
      const label = phase === "planning" ? "Planning" : phase === "editing" ? "Editing" : phase === "verifying" ? "Verifying" : phase === "fixing" ? "Fixing" : phase;
      setTimeline((prev) => [
        ...prev,
        { id: `phase-${prev.length}-${phase}`, label, node: nodeNameRef.current, pending: false },
      ]);
    }
    if (event.type === "tool_start") {
      setTimeline((prev) => [
        ...prev,
        { id: event.id || `start-${prev.length}`, label: `Running ${event.name || "tool"}…`, node: nodeNameRef.current, pending: true },
      ]);
    }
    if (event.type === "tool_result") {
      const args = event.id ? toolArgsRef.current.get(event.id) : undefined;
      const label = resultLabel(event, args);
      setTimeline((prev) => {
        const next = [...prev];
        let idx = -1;
        for (let i = next.length - 1; i >= 0; i -= 1) {
          if (next[i].pending) {
            idx = i;
            break;
          }
        }
        const step: TimelineStep = {
          id: event.id || `result-${next.length}`,
          label,
          node: nodeNameRef.current,
          ms: event.duration_ms,
          pending: false,
        };
        if (idx >= 0) next[idx] = step;
        else next.push(step);
        return collapseEdits(next);
      });
    }
    if (event.type === "verify_result") {
      const mark = event.ok ? "PASS" : "FAIL";
      setTimeline((prev) => [
        ...prev,
        {
          id: `verify-${prev.length}`,
          label: `Ran ${event.command || "verify"} (${mark})`,
          node: nodeNameRef.current,
          pending: false,
        },
      ]);
    }
    if (event.type === "checkpoint_created") {
      setTimeline((prev) => [...prev, { id: `ckpt-${prev.length}`, label: "Checkpoint saved", node: nodeNameRef.current, pending: false }]);
    }
  };

  const revertTurn = async () => {
    if (!review || reverting) return;
    setReverting(true);
    try {
      await checkpointRevert(review.turn_id);
      setReview(null);
      setDiffOpen(false);
      await refreshWorkspaceFiles(true);
      await Promise.all(
        openFilesRef.current.map(async (file) => {
          try {
            const body = await fsRead(file.path);
            reloadOpenFile(file.path, body.content, true);
          } catch {
            // The file was removed with the turn.
          }
        }),
      );
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setReverting(false);
    }
  };

  const handleResolveApproval = async (approvalId: string, approved: boolean) => {
    await resolveAgentApproval(approvalId, sessionIdRef.current, approved);
    setToolCards((current) =>
      current.map((item) =>
        item.approvalId === approvalId
          ? {
              ...item,
              state: approved ? "approved" : "denied",
              approvalState: approved ? "approved" : "denied",
            }
          : item,
      ),
    );
  };

  const abandonTurn = () => {
    generation.current += 1;
    const controller = chatAbort.current;
    chatAbort.current = null;
    const id = orchId.current;
    orchId.current = null;
    controller?.abort();
    if (id) void cancelTask(id).catch(() => undefined);
    thinkStartRef.current = null;
    thinkDurationRef.current = null;
    setBusy(false);
    setOutput("");
    setToolCards([]);
    setLiveTelemetry(null);
    setStages([]);
    setConsensusLine("");
    setError("");
  };

  const newChat = () => {
    abandonTurn();
    chats.startNew();
    setPrompt("");
    setDrawerOpen(false);
  };

  const openChat = (id: string) => {
    if (id !== chats.active?.id) {
      abandonTurn();
      const next = chats.conversations.find((item) => item.id === id);
      chats.select(id);
      if (next?.meta) {
        setModel(next.meta.model || AUTO_MODEL);
        setBackend(next.meta.backend);
        setProtocol(next.meta.protocol);
        setRunMode(next.meta.runMode);
        setUseTools(next.meta.tools);
      }
    }
    setPrompt("");
    setDrawerOpen(false);
  };

  const detectAtTrigger = (value: string, caret: number | null) => {
    const pos = caret ?? value.length;
    const prefix = value.slice(0, pos);
    const match = prefix.match(/(?:^|\s)@([^\s]*)$/);
    if (!match) {
      setAtTrigger(null);
      return;
    }
    const query = match[1];
    const start = pos - query.length - 1;
    setAtTrigger({ start, end: pos, query });
    void refreshWorkspaceFiles();
  };

  const addAttachment = (next: ContextAttachment) => {
    setAttachments((prev) => {
      if (next.kind === "file" || next.kind === "active") {
        if (prev.some((item) => (item.kind === "file" || item.kind === "active") && item.path === next.path)) {
          return prev;
        }
      } else if (next.kind === "selection") {
        if (
          prev.some(
            (item) =>
              item.kind === "selection" &&
              item.path === next.path &&
              item.startLine === next.startLine &&
              item.endLine === next.endLine,
          )
        ) {
          return prev;
        }
      } else if (next.kind === "folder") {
        if (prev.some((item) => item.kind === "folder" && item.path === next.path)) return prev;
      } else if (next.kind === "terminal") {
        const filtered = prev.filter((item) => !(item.kind === "terminal" && item.sessionId === next.sessionId));
        return [...filtered, next];
      }
      return [...prev, next];
    });
  };

  const handleAutocompleteSelect = (action: AutocompleteAction) => {
    if (!atTrigger) return;
    if (action.kind === "category") {
      const replacement = "@file ";
      const updated = `${prompt.slice(0, atTrigger.start)}${replacement}${prompt.slice(atTrigger.end)}`;
      const nextCaret = atTrigger.start + replacement.length;
      setPrompt(updated);
      setAtTrigger({ start: atTrigger.start, end: nextCaret, query: "file " });
      void refreshWorkspaceFiles();
      requestAnimationFrame(() => {
        promptRef.current?.focus();
        promptRef.current?.setSelectionRange(nextCaret, nextCaret);
      });
      return;
    }

    // Remove the @token from visible prompt text
    const before = prompt.slice(0, atTrigger.start);
    const after = prompt.slice(atTrigger.end).replace(/^\s+/, "");
    const cleaned = `${before}${before && after && !before.endsWith(" ") ? " " : ""}${after}`;
    setPrompt(cleaned);
    setAtTrigger(null);

    if (action.kind === "active" && activeFile) {
      addAttachment({
        id: `active:${activeFile.path}`,
        kind: "active",
        path: activeFile.path,
        name: activeFile.name,
      });
    } else if (action.kind === "selection" && editorSelection?.hasSelection) {
      addAttachment({
        id: `sel:${editorSelection.filePath}:${editorSelection.startLine}-${editorSelection.endLine}`,
        kind: "selection",
        path: editorSelection.filePath,
        name: editorSelection.fileName,
        startLine: editorSelection.startLine,
        endLine: editorSelection.endLine,
        language: editorSelection.language,
        text: editorSelection.text,
      });
    } else if (action.kind === "terminal") {
      const snap = getActiveTerminalContext();
      if (snap) {
        addAttachment({
          id: `term:${snap.sessionId}`,
          kind: "terminal",
          sessionId: snap.sessionId,
          sessionName: snap.sessionName,
          lines: snap.lines,
          status: snap.status,
          exitCode: snap.exitCode,
          updatedAt: snap.updatedAt,
        });
      }
    } else if (action.kind === "file") {
      addAttachment({
        id: `file:${action.path}`,
        kind: "file",
        path: action.path,
        name: action.name,
      });
    }

    requestAnimationFrame(() => {
      promptRef.current?.focus();
    });
  };

  const sendWithPrompt = async (overridePrompt?: string, modeOverride?: IdeMode) => {
    const visiblePrompt = (overridePrompt ?? prompt).trim();
    if (!visiblePrompt || busy) return;
    if (isDiagnosticPrompt(visiblePrompt)) {
      setPrompt("");
      setAttachments([]);
      setAtTrigger(null);
      const named = diagnosticTargetName(visiblePrompt);
      void diagnoseNode(
        {
          nodeId: named ? undefined : focusedNode || localId.current || undefined,
          nodeName: named ?? (focusedNode ? "selected node" : "this node"),
          resolveName: Boolean(named),
        },
        visiblePrompt,
      );
      return;
    }
    clearAgentTouched();
    const mode = modeOverride ?? ideMode;
    const direct = runMode === "direct";
    const pool = backend === "ollama" ? ollamaModels.map((id) => ({ id, loaded: true, local: true })) : models;
    const chosen =
      model === AUTO_MODEL ? (pool.find((m) => m.loaded && m.local) ?? pool.find((m) => m.local))?.id : model;
    if ((direct || useTools) && !chosen) {
      setError(backend === "ollama" ? "No Ollama model is listed." : "No model available. Wait for the model list to load.");
      return;
    }

    const effectiveAttachments: ContextAttachment[] = [...attachments];
    if (
      autoAttachActive &&
      activeFile &&
      !effectiveAttachments.some((item) => (item.kind === "file" || item.kind === "active") && item.path === activeFile.path)
    ) {
      effectiveAttachments.unshift({
        id: `active:${activeFile.path}`,
        kind: "active",
        path: activeFile.path,
        name: activeFile.name,
      });
    }

    const builtContext = await buildContextPayload(
      effectiveAttachments,
      openFiles,
      editorSelection,
      getActiveTerminalContext(),
    );
    setContextWarnings(builtContext.warnings);

    const user = {
      role: "user",
      content: visiblePrompt,
      ...(builtContext.summaries.length > 0 ? { attachments: builtContext.summaries } : {}),
    };
    const outbound = [...messages, user];
    const apiMessages = outbound.map((msg, idx) => {
      const isLastUser = idx === outbound.length - 1 && msg.role === "user";
      const content =
        isLastUser && builtContext.contextBlock
          ? `${builtContext.contextBlock}\n\n${msg.content}`
          : msg.content;
      return { role: msg.role, content };
    });
    const conversationId = chats.active && chats.active.messages.length === 0 ? chats.active.id : chats.active?.id ?? chats.startNew();
    const meta = currentMeta();
    const turn = generation.current;
    chats.writeMessages(conversationId, outbound, meta);
    setPrompt("");
    setAttachments([]);
    setAtTrigger(null);
    setBusy(true);
    setOutput("");
    setToolCards([]);
    setLiveTelemetry(null);
    setStages([]);
    setConsensusLine("");
    setError("");
    setTimeline([]);
    setPlanCard(null);
    setReview(null);
    setKept(false);
    toolArgsRef.current = new Map();
    nodeNameRef.current = "";
    thinkStartRef.current = null;
    thinkDurationRef.current = null;
    stickToBottomRef.current = true;
    const controller = new AbortController();
    chatAbort.current = controller;
    const streamed = { yes: false };
    const cardAcc: { items: ToolCardItem[] } = { items: [] };
    const telemetryAcc: { value: ResponseTelemetry | null } = { value: null };
    const toolNotes: string[] = [];
    const images: string[] = [];
    let assistant = "";
    try {
      if (useTools && chosen) {
        await agentCompletion(
          {
            model: chosen,
            messages: apiMessages,
            protocol,
            backend,
            session_id: sessionIdRef.current,
            mode,
            max_steps: mode === "agent" ? 25 : 8,
          },
          (event) => {
            applyAgentEvent(event, streamed, cardAcc, telemetryAcc);
            noteIdeEvent(event, mode);
            if (event.type === "tool_result") {
              const status = event.ok ? "ok" : "error";
              toolNotes.push(`${event.name || "tool"}: ${status} ${(event.output || "").slice(0, 400)}`);
              if (event.preview) images.push(event.preview);
            }
            if (event.type === "text" && event.delta) {
              assistant += event.delta;
              updateThinkingTimers(assistant);
            }
            if (event.type === "done" && event.content) {
              assistant = event.content;
              updateThinkingTimers(assistant);
            }
          },
          controller.signal,
        );
      } else if (!direct) {
        const id = crypto.randomUUID().replace(/-/g, "");
        orchId.current = id;
        const orchestratorPrompt = builtContext.contextBlock
          ? `${builtContext.contextBlock}\n\n${visiblePrompt}`
          : visiblePrompt;
        const workflow = await submitTask(
          { id, prompt: orchestratorPrompt, mode: runMode, model: model === AUTO_MODEL ? undefined : model, tools: useTools },
          controller.signal,
        );
        assistant = workflow.final_text || "";
        updateThinkingTimers(assistant);
        setStages(workflow.nodes);
        for (const node of workflow.nodes) {
          for (const tool of node.tools ?? []) {
            if (tool.preview) images.push(tool.preview);
            if (tool.output) toolNotes.push(`${node.role} ${tool.name}: ${tool.ok ? "ok" : "error"} ${tool.output.slice(0, 400)}`);
            cardAcc.items.push({
              id: `${node.id}:${tool.id}`,
              name: `${node.role}:${tool.name}`,
              state: tool.ok ? "completed" : "error",
              output: tool.output,
              preview: tool.preview ?? undefined,
            });
          }
        }
        if (cardAcc.items.length > 0) setToolCards(cardAcc.items);
        if (workflow.telemetry) {
          telemetryAcc.value = {
            scope: "swarm",
            model: workflow.telemetry.model ?? null,
            totalDurationMs: workflow.telemetry.total_duration_ms ?? null,
            agentCount: workflow.telemetry.agent_count ?? workflow.nodes.length,
            final: true,
          };
          setLiveTelemetry(telemetryAcc.value);
        }
        if (workflow.consensus) {
          const how = workflow.consensus.automatic ? "automatic" : "needs a person";
          setConsensusLine(`${workflow.consensus.verdict} · ${how}${workflow.consensus.security_veto ? " · security veto" : ""}`);
        }
        if (workflow.error) setError(workflow.error);
        setOutput(assistant);
      } else if (chosen) {
        await chatCompletion(
          { model: chosen, messages: apiMessages, session_id: sessionIdRef.current },
          (t) => {
            assistant += t;
            updateThinkingTimers(assistant);
            setOutput((o) => o + t);
          },
          controller.signal,
          (t) => {
            telemetryAcc.value = t;
            setLiveTelemetry(t);
          },
        );
      }
      const notes = toolNotes.length ? `\n\nTool results:\n${toolNotes.join("\n")}` : "";
      const content = `${assistant.trim()}${notes}`.trim();
      if (generation.current !== turn) return;
      const thinkingDurationMs = thinkDurationRef.current ?? undefined;
      chats.writeMessages(
        conversationId,
        [
          ...outbound,
          {
            role: "assistant",
            content: content || "(no reply)",
            images,
            ...(thinkingDurationMs !== undefined ? { thinkingDurationMs } : {}),
            ...(telemetryAcc.value ? { telemetry: telemetryAcc.value } : {}),
            ...(cardAcc.items.length > 0 ? { toolCards: cardAcc.items } : {}),
          },
        ],
        meta,
      );
      setOutput("");
      setToolCards([]);
      setLiveTelemetry(null);
    } catch (e) {
      if (generation.current !== turn) return;
      if (e instanceof DOMException && e.name === "AbortError") {
        if (assistant.trim()) {
          const thinkingDurationMs = thinkDurationRef.current ?? undefined;
          chats.writeMessages(
            conversationId,
            [
              ...outbound,
              {
                role: "assistant",
                content: `${assistant.trim()}\n\nStopped.`,
                ...(thinkingDurationMs !== undefined ? { thinkingDurationMs } : {}),
                ...(telemetryAcc.value ? { telemetry: telemetryAcc.value } : {}),
                ...(cardAcc.items.length > 0 ? { toolCards: cardAcc.items } : {}),
              },
            ],
            meta,
          );
          setOutput("");
          setToolCards([]);
          setLiveTelemetry(null);
        } else {
          setOutput("Stopped.");
        }
      } else {
        setError(e instanceof Error ? e.message : String(e));
      }
    } finally {
      if (chatAbort.current === controller) chatAbort.current = null;
      if (orchId.current && generation.current === turn) orchId.current = null;
      if (generation.current === turn) setBusy(false);
    }
  };

  const send = () => sendWithPrompt();

  const approvePlan = () => {
    setIdeMode("agent");
    setPlanCard(null);
    void sendWithPrompt("Approved. Execute the plan.", "agent");
  };

  useEffect(() => {
    if (!pendingAssistantDraft) return;
    const draft = pendingAssistantDraft;
    clearAssistantDraft();
    setAssistantVisible(true);
    if (draft.autoSend && !busy) {
      void sendWithPrompt(draft.text);
    } else {
      setPrompt(draft.text);
      requestAnimationFrame(() => promptRef.current?.focus());
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [pendingAssistantDraft]);

  useEffect(() => {
    if (!pendingChatAttachment) return;
    const item = pendingChatAttachment;
    clearChatAttachment();
    addAttachment({ id: item.id, kind: item.kind, path: item.path, name: item.name });
  }, [pendingChatAttachment, clearChatAttachment]);

  const stop = () => {
    const id = orchId.current;
    chatAbort.current?.abort();
    if (id) void cancelTask(id).catch(() => undefined);
  };

  // Mirror the active conversation and run for the center Chat Output tab.
  // Closing that tab unmounts only the view, never this panel or the request.
  useEffect(() => {
    publishChatSnapshot({
      conversationId: chats.active?.id ?? "",
      conversationTitle: chats.active?.title ?? "Chat",
      messages,
      output,
      busy: busy || diagnostics.busy,
      error: error || diagnostics.error,
      toolCards,
      timeline,
      stages: stages.map((stage) => ({ id: stage.id, role: stage.role, status: stage.state })),
    });
  }, [
    chats.active?.id,
    chats.active?.title,
    messages,
    output,
    busy,
    error,
    diagnostics.busy,
    diagnostics.error,
    toolCards,
    timeline,
    stages,
  ]);

  const diagnoseNode = async (
    target: { nodeId?: string; nodeName?: string; jobId?: string; resolveName?: boolean },
    userText?: string,
  ) => {
    if (busy) return;
    let nodeId = target.nodeId;
    if (!nodeId && target.resolveName) {
      try {
        const nodes = await listNodes();
        const wanted = (target.nodeName ?? "").trim().toLowerCase();
        const exact = nodes.filter((node) => node.name.trim().toLowerCase() === wanted);
        if (exact.length !== 1) {
          pushToast({
            tone: "warning",
            title: exact.length ? "Node name is ambiguous" : "Node not found",
            detail: exact.length
              ? `More than one node is named ${target.nodeName}. Select one in Topology.`
              : `No node named ${target.nodeName} is known. Check the name, then retry.`,
          });
          return;
        }
        nodeId = exact[0].node_id;
      } catch (err) {
        pushToast({
          tone: "danger",
          title: "Could not resolve the node",
          detail: err instanceof Error ? err.message : String(err),
        });
        return;
      }
    }
    setCenterTab({ kind: "chat" });
    const report = await runDiagnosis({
      nodeId,
      jobId: target.jobId,
      model: model === AUTO_MODEL ? undefined : model,
    });
    if (!report) {
      pushToast({
        tone: "danger",
        title: "Diagnosis failed",
        detail: diagnostics.error || "The checks did not run.",
      });
      return;
    }
    selectDiagnosis(report.run_id);
    let explanation = diagnosisMarkdown(report);
    // Optional: let a loaded model rephrase the fixed facts. It gets no tool
    // access, a bounded time budget, and its text is appended after the
    // deterministic explanation. A failure keeps the deterministic text.
    const summaryModel =
      model !== AUTO_MODEL
        ? model
        : (models.find((entry) => entry.loaded && entry.local)?.id ?? null);
    if (summaryModel) {
      const controller = new AbortController();
      const timer = window.setTimeout(() => controller.abort(), 8000);
      try {
        let text = "";
        await chatCompletion(
          {
            model: summaryModel,
            max_tokens: 160,
            messages: [
              {
                role: "system",
                content:
                  "You summarize a fixed swarm diagnostic report. Use only the supplied JSON facts. Do not invent measurements, do not claim any check passed, and give no actions beyond the reported next steps. Reply in at most two short sentences.",
              },
              {
                role: "user",
                content: JSON.stringify({
                  conclusion: report.conclusion,
                  route: report.route,
                  findings: report.findings,
                }),
              },
            ],
          },
          (delta) => {
            text += delta;
          },
          controller.signal,
        );
        if (text.trim()) explanation += `\n\n**Model summary:** ${text.trim()}`;
      } catch {
        // Deterministic explanation stands on its own.
      } finally {
        window.clearTimeout(timer);
      }
    }
    const activeId = chats.active?.id;
    if (!activeId) return;
    const userMessage = {
      role: "user",
      content: userText?.trim() || `Diagnose ${target.nodeName ?? "this node"}.`,
    };
    chats.writeMessages(
      activeId,
      [
        ...messages,
        userMessage,
        {
          role: "assistant",
          content: explanation,
          diagnosisRunId: report.run_id,
        },
      ],
      currentMeta(),
    );
    pushToast({
      tone: report.findings.some((f) => f.severity === "blocker") ? "warning" : "success",
      title: `Diagnosis: ${target.nodeName ?? "this node"}`,
      detail: report.conclusion.slice(0, 140),
    });
  };

  useEffect(() => {
    if (!diagnoseRequest) return;
    const request = diagnoseRequest;
    clearDiagnosisRequest();
    void diagnoseNode({ nodeId: request.nodeId, nodeName: request.nodeName, jobId: request.jobId });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [diagnoseRequest]);

  return (
    <div className="relative flex flex-col h-full min-h-0 bg-surface">
      {/* Header bar */}
      <div className="flex items-center gap-1.5 px-2.5 py-2 border-b border-border bg-raised shrink-0">
        <button
          type="button"
          onClick={() => setDrawerOpen((v) => !v)}
          aria-expanded={drawerOpen}
          className={`btn px-2 py-0.5 text-[11px] inline-flex items-center gap-1 min-w-0 ${drawerOpen ? "border-accent text-foreground" : "text-muted hover:text-foreground"}`}
          title="Toggle conversations drawer"
        >
          <span aria-hidden="true">☰</span>
          <span className="truncate max-w-[10rem]">{chats.active?.title || "Chats"}</span>
        </button>
        <button
          type="button"
          onClick={newChat}
          className="btn px-2 py-0.5 text-[11px] text-muted hover:text-foreground shrink-0"
          title="Start a new chat"
        >
          + New
        </button>
        <span
          className={`pill px-1.5 py-0 text-[9px] shrink-0 ${
            chats.syncStatus === "conflict"
              ? "border-amber-500/40 text-amber-300"
              : chats.syncStatus === "offline"
                ? "text-muted"
                : "text-emerald-300 border-emerald-500/30"
          }`}
          title={chats.syncError || `Conversation storage: ${chats.syncStatus}`}
        >
          {chats.syncStatus === "online" ? "sqlite" : chats.syncStatus}
        </span>
        <button
          type="button"
          onClick={() => setOptionsOpen((v) => !v)}
          aria-expanded={optionsOpen}
          className={`btn ml-auto px-1.5 py-0.5 text-[11px] shrink-0 ${optionsOpen ? "border-accent text-foreground" : "text-muted hover:text-foreground"}`}
          title="Model & backend options"
        >
          ⚙
        </button>
        <button
          type="button"
          onClick={() => setAssistantVisible(false)}
          className="text-[11px] text-muted hover:text-foreground px-1 py-0.5 shrink-0"
          title="Collapse assistant panel"
          aria-label="Collapse assistant panel"
        >
          〈
        </button>
      </div>

      {/* Mode & model toolbar */}
      <div className="px-2.5 py-1.5 border-b border-border bg-raised/30 shrink-0 space-y-1.5">
        <div className="flex flex-wrap items-center gap-1.5 text-[11px]">
          <select
            value={runMode}
            onChange={(e) => setRunMode(e.target.value as RunMode)}
            aria-label="Run mode"
            className="field px-1.5 py-0.5 text-[11px]"
          >
            <option value="automatic">automatic</option>
            <option value="direct">direct</option>
            <option value="swarm">swarm</option>
            <option value="consensus">consensus</option>
            <option value="resource-saver">resource-saver</option>
          </select>
          <select
            value={model}
            onChange={(e) => setModel(e.target.value)}
            aria-label="Model"
            className="field px-1.5 py-0.5 text-[11px] flex-1 min-w-[7rem]"
          >
            <option value={AUTO_MODEL}>{AUTO_MODEL}</option>
            {(backend === "ollama" ? ollamaModels : models.map((m) => m.id)).map((id) => (
              <option key={id} value={id}>{id}</option>
            ))}
          </select>
          <label className="text-[11px] text-muted inline-flex items-center gap-1 cursor-pointer select-none shrink-0">
            <input type="checkbox" checked={useTools} onChange={(e) => setUseTools(e.target.checked)} />
            tools
          </label>
        </div>
        {optionsOpen && (
          <div className="flex flex-wrap items-center gap-2 pt-1 border-t border-border/60 text-[11px]">
            <span className="text-muted">backend</span>
            <select
              value={backend}
              onChange={(e) => setBackend(e.target.value as "swarm" | "ollama" | "openai")}
              className="field px-1.5 py-0.5 text-[11px]"
            >
              <option value="swarm">swarm</option>
              <option value="ollama">ollama</option>
              <option value="openai">openai</option>
            </select>
            <span className="text-muted">protocol</span>
            <select
              value={protocol}
              onChange={(e) => setProtocol(e.target.value as "auto" | "native" | "assisted")}
              className="field px-1.5 py-0.5 text-[11px]"
            >
              <option value="auto">auto</option>
              <option value="native">native</option>
              <option value="assisted">assisted</option>
            </select>
          </div>
        )}
      </div>

      {/* Collapsible conversation drawer */}
      {drawerOpen && (
        <div className="absolute inset-0 top-[37px] z-30 flex">
          <div className="w-full max-w-[20rem] h-full border-r border-border bg-surface shadow-2xl">
            <ConversationPane
              conversations={chats.conversations}
              activeId={chats.active?.id ?? ""}
              onNew={newChat}
              onSelect={openChat}
              onRename={chats.rename}
              onTogglePin={chats.togglePin}
              onDelete={chats.remove}
              onClearAll={() => {
                abandonTurn();
                chats.clearAll();
              }}
              onClose={() => setDrawerOpen(false)}
            />
          </div>
          <div
            className="flex-1 bg-black/50"
            onClick={() => setDrawerOpen(false)}
            aria-hidden="true"
          />
        </div>
      )}

      {/* Compact activity summary. The full transcript lives in Chat Output. */}
      <div className="flex-1 min-h-0 overflow-y-auto px-3 py-3 space-y-2">
        {messages.length === 0 && !output && !busy && (
          <div className="h-full flex items-center justify-center text-xs text-muted py-8">
            Ask the swarm something.
          </div>
        )}
        {messages.length > 0 && (
          <div className="rounded-md border border-border/70 bg-bg/40 px-2.5 py-2 space-y-1.5">
            <div className="text-[10px] uppercase tracking-wide text-muted">Latest activity</div>
            <div className="text-xs text-foreground line-clamp-2 break-words">
              {messages[messages.length - 1]?.role === "assistant"
                ? messages[messages.length - 1].content.replace(/[#*`>\n]+/g, " ").slice(0, 180)
                : messages[messages.length - 1]?.content}
            </div>
            <div className="flex flex-wrap items-center gap-1.5 text-[10px] text-muted">
              <span>{messages.length} messages</span>
              {toolCards.length > 0 && <span>· {toolCards.length} tool card(s)</span>}
              {diagnostics.busy && <span className="text-accent">· running checks</span>}
            </div>
          </div>
        )}
        {(output || busy) && (
          <div className="rounded-md border border-accent/40 bg-panel/60 px-2.5 py-2 space-y-1" aria-live="polite">
            <div className="text-[10px] uppercase tracking-wide text-accent">
              assistant{diagnostics.busy ? " · diagnosis" : busy ? " · streaming" : ""}
            </div>
            <div className="text-xs text-muted">
              {diagnostics.busy
                ? "Running read-only checks. The explanation streams into Chat Output."
                : "Reply streaming. Open Chat Output to read the full transcript."}
            </div>
          </div>
        )}
        <div className="flex flex-wrap gap-1.5">
          <button
            type="button"
            onClick={() => setCenterTab({ kind: "chat" })}
            className="btn px-2 py-0.5 text-[11px]"
          >
            Open Chat Output
          </button>
          <button
            type="button"
            onClick={() => setCenterTab({ kind: "triage" })}
            className="btn px-2 py-0.5 text-[11px] text-muted hover:text-foreground"
          >
            Open Triage
          </button>
        </div>
        {error && <div className="text-xs text-red-400 break-words">error: {error}</div>}
      </div>

      {/* Composer */}
      <div className="relative border-t border-border bg-surface p-2.5 flex-shrink-0 space-y-2">
        {planCard && (
          <div className="rounded border border-accent/40 bg-raised/70 p-2 space-y-1.5 text-xs">
            <div className="text-[10px] uppercase tracking-wide text-accent">Plan ready</div>
            {planCard.stack && <div>Stack: {planCard.stack}</div>}
            {planCard.verify && <div className="text-muted">Verify: {planCard.verify}</div>}
            {asList(planCard.steps).length > 0 && (
              <ol className="list-decimal pl-4 space-y-0.5">
                {asList(planCard.steps).map((step, index) => (
                  <li key={`${index}-${step}`}>{step}</li>
                ))}
              </ol>
            )}
            {asList(planCard.create).length > 0 && <div className="text-muted">Create: {asList(planCard.create).join(", ")}</div>}
            {asList(planCard.modify).length > 0 && <div className="text-muted">Modify: {asList(planCard.modify).join(", ")}</div>}
            <button type="button" disabled={busy} onClick={approvePlan} className="btn btn-primary px-2 py-1 text-[11px]">
              Approve & Execute (Switch to Agent)
            </button>
          </div>
        )}
        {review && !kept && (
          <div className="rounded border border-border bg-raised/80 px-2 py-1.5 space-y-1">
            <div className="flex flex-wrap items-center gap-1.5 text-[11px]">
              <span>
                {review.files.length} files changed (+{review.added} / -{review.removed})
              </span>
              <button type="button" onClick={() => setDiffOpen((open) => !open)} className="btn px-1.5 py-0.5 text-[10px]">
                View Diffs
              </button>
              <button type="button" onClick={() => setKept(true)} className="btn px-1.5 py-0.5 text-[10px]">
                Keep All
              </button>
              <button type="button" onClick={() => void revertTurn()} disabled={reverting} className="btn px-1.5 py-0.5 text-[10px]">
                {reverting ? "Reverting…" : "Revert Turn"}
              </button>
            </div>
            {diffOpen && (
              <div>
                <div className="flex gap-1 overflow-x-auto">
                  {review.files.map((file) => (
                    <button
                      key={file.path}
                      type="button"
                      onClick={() => setDiffTab(file.path)}
                      className={`pill px-1.5 py-0.5 text-[10px] shrink-0 ${diffTab === file.path ? "text-foreground border-accent" : "text-muted"}`}
                    >
                      {file.path} (+{file.added}/-{file.removed})
                    </button>
                  ))}
                </div>
                <pre className="mt-1 max-h-48 overflow-auto rounded bg-bg/80 p-2 text-[10px] font-mono whitespace-pre-wrap text-foreground">
                  {review.files.find((file) => file.path === diffTab)?.diff || review.files[0]?.diff}
                </pre>
              </div>
            )}
          </div>
        )}
        {atTrigger && (
          <ContextAutocomplete
            query={atTrigger.query}
            workspaceFiles={workspaceFiles}
            activeFile={activeFile}
            editorSelection={editorSelection}
            terminalSnapshot={getActiveTerminalContext()}
            onSelect={handleAutocompleteSelect}
            onDismiss={() => setAtTrigger(null)}
          />
        )}

        {/* Context pills & attachments */}
        <div className="flex flex-wrap items-center gap-1 text-[10px]">
          <button
            type="button"
            onClick={() => setAutoAttachActive((v) => !v)}
            aria-pressed={autoAttachActive}
            className={`pill px-1.5 py-0.5 inline-flex items-center gap-1 cursor-pointer ${
              autoAttachActive ? "pill-alert bg-raised/70 text-foreground" : "hover:border-border-strong"
            }`}
            title={
              activeFile
                ? `Auto-attach active file (${activeFile.path}${activeFile.dirty ? ", unsaved" : ""})`
                : "Auto-attach active editor file when open"
            }
          >
            <span>{autoAttachActive ? "✓ Active File" : "+ Active File"}</span>
            {autoAttachActive && activeFile && (
              <span className="text-muted truncate max-w-[8rem]">
                · {activeFile.name}
                {activeFile.dirty ? " ● unsaved" : ""}
              </span>
            )}
          </button>

          {attachments.map((att) => (
            <span
              key={att.id}
              className="pill px-1.5 py-0.5 inline-flex items-center gap-1 bg-raised/60 text-foreground"
              title={att.kind === "terminal" ? att.sessionName : att.path}
            >
              <span className="text-accent">@{att.kind}</span>
              <span className="truncate max-w-[9rem]">
                {att.kind === "selection"
                  ? `${att.name}:L${att.startLine}-L${att.endLine}`
                  : att.kind === "terminal"
                    ? att.sessionName
                    : att.name}
              </span>
              <button
                type="button"
                onClick={() => setAttachments((prev) => prev.filter((item) => item.id !== att.id))}
                className="text-muted hover:text-foreground ml-0.5"
                aria-label={`Remove ${att.kind} attachment`}
              >
                ×
              </button>
            </span>
          ))}

          {editorSelection?.hasSelection && !attachments.some((a) => a.kind === "selection") && (
            <button
              type="button"
              onClick={() =>
                addAttachment({
                  id: `sel:${editorSelection.filePath}:${editorSelection.startLine}-${editorSelection.endLine}`,
                  kind: "selection",
                  path: editorSelection.filePath,
                  name: editorSelection.fileName,
                  startLine: editorSelection.startLine,
                  endLine: editorSelection.endLine,
                  language: editorSelection.language,
                  text: editorSelection.text,
                })
              }
              className="pill px-1.5 py-0.5 text-muted hover:text-foreground cursor-pointer"
              title="Attach current editor selection"
            >
              + Selection (L{editorSelection.startLine}-L{editorSelection.endLine})
            </button>
          )}
        </div>

        {contextWarnings.length > 0 && (
          <div className="text-[10px] text-amber-300 break-words">
            {contextWarnings.join(" · ")}
          </div>
        )}
        {error && <div className="text-xs text-red-400 break-words">error: {error}</div>}
        <ContextMeter
          historyTokens={estimateMessagesTokens(messages)}
          attachmentTokens={estimateAttachmentsTokens(
            autoAttachActive &&
              activeFile &&
              !attachments.some((item) => (item.kind === "file" || item.kind === "active") && item.path === activeFile.path)
              ? [{ id: `active:${activeFile.path}`, kind: "active", path: activeFile.path, name: activeFile.name }, ...attachments]
              : attachments,
            openFiles,
            editorSelection,
            getActiveTerminalContext(),
          )}
          draftTokens={estimateTokens(prompt)}
          modelLimit={
            models.find((m) => m.id === model)?.context_window ??
            contextBudget?.model_context_limit ??
            null
          }
          budget={contextBudget}
          compactedCount={chats.active?.compactedCount ?? 0}
          messageCount={messages.length}
          compacting={chats.compactingId === chats.active?.id}
          disabled={busy || !chats.active}
          onCompact={async () => {
            if (!chats.active) return;
            await chats.compact(chats.active.id, model === AUTO_MODEL ? undefined : model);
          }}
        />
        <div className="flex items-center justify-between gap-2">
          <div role="group" aria-label="IDE mode" className="inline-flex overflow-hidden rounded border border-border">
            {(["ask", "plan", "agent"] as const).map((mode) => (
              <button
                key={mode}
                type="button"
                aria-pressed={ideMode === mode}
                onClick={() => setIdeMode(mode)}
                className={`px-2 py-0.5 text-[10px] capitalize ${
                  ideMode === mode ? "bg-accent/20 text-foreground" : "text-muted hover:text-foreground"
                }`}
              >
                {mode}
              </button>
            ))}
          </div>
        </div>
        <div className="flex gap-1.5 items-end">
          <textarea
            ref={promptRef}
            value={prompt}
            onChange={(e) => {
              const val = e.target.value;
              setPrompt(val);
              detectAtTrigger(val, e.target.selectionStart);
            }}
            onClick={(e) => detectAtTrigger(e.currentTarget.value, e.currentTarget.selectionStart)}
            onKeyUp={(e) => {
              if (!["ArrowUp", "ArrowDown", "Enter", "Tab", "Escape"].includes(e.key)) {
                detectAtTrigger(e.currentTarget.value, e.currentTarget.selectionStart);
              }
            }}
            onKeyDown={(e) => {
              if (e.key === "Enter" && !e.shiftKey && !atTrigger) {
                e.preventDefault();
                void send();
              }
            }}
            placeholder="Prompt (@file, @selection, @terminal, @active · Enter to send)"
            rows={2}
            disabled={busy}
            className="field flex-1 p-2 resize-none text-xs"
          />
          <div className="flex flex-col gap-1">
            <button onClick={send} disabled={busy || !prompt.trim()} className="btn btn-primary px-3 py-1.5 text-xs">
              {busy ? (useTools || runMode === "direct" ? "streaming…" : "working…") : "send"}
            </button>
            <button
              type="button"
              onClick={() =>
                void diagnoseNode({
                  nodeId: focusedNode || localId.current || undefined,
                  nodeName: focusedNode ? "selected node" : "this node",
                })
              }
              disabled={busy || diagnostics.busy}
              className="btn px-2 py-1 text-[10px] text-muted hover:text-foreground"
              title="Run read-only checks and explain why this node is not taking jobs"
            >
              {diagnostics.busy ? "checking…" : "Diagnose"}
            </button>
            {busy && (
              <button type="button" onClick={stop} className="btn px-3 py-1 text-xs">
                stop
              </button>
            )}
          </div>
        </div>
      </div>
    </div>
  );
}
