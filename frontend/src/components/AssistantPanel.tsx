// AI assistant panel: the existing chat interface, preserved and docked into
// the IDE. Conversation history, model routing, tool execution, and swarm
// orchestration all go through the same backend APIs as before.
import { useCallback, useEffect, useRef, useState } from "react";
import { ConversationPane } from "./ConversationPane";
import { MarkdownMessage } from "./MarkdownMessage";
import { parseThinking } from "../lib/thinking";
import { useWorkspace } from "../lib/store";
import { useConversations, type ConversationMeta } from "../lib/conversations";
import { useTelemetrySocket } from "../lib/telemetrySocket";
import {
  ApiError,
  agentCompletion,
  chatCompletion,
  getApiKey,
  health,
  listModels,
  listOllamaModels,
  submitTask,
  cancelTask,
  type AgentEvent,
  type ModelInfo,
  type RunMode,
  type WorkflowView,
  workspacePng,
} from "../lib/api";

const AUTO_MODEL = "(auto: first loaded)";
const QR_NAME = /qr-[0-9a-fA-F]+\.png/g;

interface ToolTrace {
  id: string;
  name: string;
  status: string;
  detail: string;
}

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
  const { setAssistantVisible } = useWorkspace();
  const [apiKey] = useState(getApiKey);
  const [models, setModels] = useState<ModelInfo[]>([]);
  const [, setStatus] = useState("checking…");
  const [model, setModel] = useState(AUTO_MODEL);
  const [prompt, setPrompt] = useState("");
  const chats = useConversations();
  const messages = chats.active?.messages ?? [];
  const [output, setOutput] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [drawerOpen, setDrawerOpen] = useState(false);
  const [optionsOpen, setOptionsOpen] = useState(false);
  const [useTools, setUseTools] = useState(true);
  const [runMode, setRunMode] = useState<RunMode>("automatic");
  const [stages, setStages] = useState<WorkflowView["nodes"]>([]);
  const [consensusLine, setConsensusLine] = useState("");
  const [protocol, setProtocol] = useState<"auto" | "native" | "assisted">("auto");
  const [backend, setBackend] = useState<"swarm" | "ollama" | "openai">("swarm");
  const [ollamaModels, setOllamaModels] = useState<string[]>([]);
  const [trace, setTrace] = useState<ToolTrace[]>([]);
  const localId = useRef("");
  const chatAbort = useRef<AbortController | null>(null);
  const orchId = useRef<string | null>(null);
  const generation = useRef(0);
  const metaReady = useRef(false);
  const thinkStartRef = useRef<number | null>(null);
  const thinkDurationRef = useRef<number | null>(null);
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const stickToBottomRef = useRef(true);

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

  const applyAgentEvent = (event: AgentEvent, streamed: { yes: boolean }) => {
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
    if (event.type === "tool_call_delta") {
      const id = event.id || `partial-${event.index ?? 0}`;
      setTrace((current) => {
        const found = current.find((item) => item.id === id);
        if (!found) {
          return [...current, { id, name: event.name || "tool", status: "assembling", detail: event.arguments_delta || "" }];
        }
        return current.map((item) =>
          item.id === id ? { ...item, name: event.name || item.name, detail: `${item.detail}${event.arguments_delta || ""}`.slice(-400) } : item,
        );
      });
    }
    if (event.type === "tool_request") {
      const id = event.id || event.name || "tool";
      const detail = JSON.stringify(event.arguments ?? {}).slice(0, 400);
      setTrace((current) => {
        const found = current.some((item) => item.id === id);
        if (!found) return [...current, { id, name: event.name || "tool", status: event.status || "running", detail }];
        return current.map((item) => (item.id === id ? { ...item, name: event.name || item.name, status: event.status || "running", detail } : item));
      });
    }
    if (event.type === "tool_result") {
      const id = event.id || event.name || "tool";
      setTrace((current) =>
        current.map((item) => (item.id === id ? { ...item, status: event.ok ? "ok" : "error", detail: (event.output || "").slice(0, 500) } : item)),
      );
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
    setTrace([]);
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

  const send = async () => {
    if (!prompt.trim() || busy) return;
    const direct = runMode === "direct";
    const pool = backend === "ollama" ? ollamaModels.map((id) => ({ id, loaded: true, local: true })) : models;
    const chosen =
      model === AUTO_MODEL ? (pool.find((m) => m.loaded && m.local) ?? pool.find((m) => m.local))?.id : model;
    if (direct && !chosen) {
      setError(backend === "ollama" ? "No Ollama model is listed." : "No model available. Wait for the model list to load.");
      return;
    }
    const user = { role: "user", content: prompt.trim() };
    const outbound = [...messages, user];
    const conversationId = chats.active && chats.active.messages.length === 0 ? chats.active.id : chats.active?.id ?? chats.startNew();
    const meta = currentMeta();
    const turn = generation.current;
    chats.writeMessages(conversationId, outbound, meta);
    setPrompt("");
    setBusy(true);
    setOutput("");
    setTrace([]);
    setStages([]);
    setConsensusLine("");
    setError("");
    thinkStartRef.current = null;
    thinkDurationRef.current = null;
    stickToBottomRef.current = true;
    const controller = new AbortController();
    chatAbort.current = controller;
    const streamed = { yes: false };
    const toolNotes: string[] = [];
    const images: string[] = [];
    let assistant = "";
    try {
      if (!direct) {
        const id = crypto.randomUUID().replace(/-/g, "");
        orchId.current = id;
        const workflow = await submitTask(
          { id, prompt: user.content, mode: runMode, model: model === AUTO_MODEL ? undefined : model, tools: useTools },
          controller.signal,
        );
        assistant = workflow.final_text || "";
        updateThinkingTimers(assistant);
        setStages(workflow.nodes);
        for (const node of workflow.nodes) {
          for (const tool of node.tools ?? []) {
            if (tool.preview) images.push(tool.preview);
            if (tool.output) toolNotes.push(`${node.role} ${tool.name}: ${tool.ok ? "ok" : "error"} ${tool.output.slice(0, 400)}`);
          }
        }
        if (workflow.consensus) {
          const how = workflow.consensus.automatic ? "automatic" : "needs a person";
          setConsensusLine(`${workflow.consensus.verdict} · ${how}${workflow.consensus.security_veto ? " · security veto" : ""}`);
        }
        if (workflow.error) setError(workflow.error);
        setOutput(assistant);
      } else if (!chosen) {
        return;
      } else if (useTools) {
        await agentCompletion(
          { model: chosen, messages: outbound, protocol, backend },
          (event) => {
            applyAgentEvent(event, streamed);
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
      } else {
        await chatCompletion(
          { model: chosen, messages: outbound },
          (t) => {
            assistant += t;
            updateThinkingTimers(assistant);
            setOutput((o) => o + t);
          },
          controller.signal,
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
          },
        ],
        meta,
      );
      setOutput("");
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
              },
            ],
            meta,
          );
          setOutput("");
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

  const stop = () => {
    const id = orchId.current;
    chatAbort.current?.abort();
    if (id) void cancelTask(id).catch(() => undefined);
  };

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

      {/* Full-height message feed */}
      <div
        ref={scrollRef}
        onScroll={() => {
          const el = scrollRef.current;
          if (!el) return;
          stickToBottomRef.current = el.scrollHeight - el.scrollTop - el.clientHeight < 48;
        }}
        className="flex-1 min-h-0 overflow-y-auto px-3 py-3 space-y-3"
      >
        {messages.map((message, index) => {
          const isUser = message.role === "user";
          return (
            <div
              key={`${message.role}-${index}`}
              className={`rounded-md border px-2.5 py-2 ${
                isUser
                  ? "border-border bg-raised/50 ml-3"
                  : "border-border/70 bg-bg/40"
              }`}
            >
              <div className="text-[10px] uppercase tracking-wide text-muted mb-1">{message.role}</div>
              {isUser ? (
                <div className="text-xs whitespace-pre-wrap break-words leading-relaxed">{message.content}</div>
              ) : (
                <MarkdownMessage
                  content={message.content}
                  thinkingDurationMs={message.thinkingDurationMs}
                />
              )}
              {qrNames(message.content).map((name) => (
                <QrPicture key={name} name={name} />
              ))}
              {message.images?.map((src) => (
                <img key={src.slice(0, 64)} src={src} alt="generated" className="mt-2 h-40 w-40 bg-white p-2 rounded" />
              ))}
            </div>
          );
        })}

        {(output || busy || trace.length > 0 || stages.length > 0) && (
          <div className="rounded-md border border-border/80 bg-bg/50 px-2.5 py-2 space-y-2">
            <div className="text-[10px] uppercase tracking-wide text-muted">assistant</div>
            {stages.length > 0 && (
              <div className="flex flex-wrap gap-1">
                {stages.map((st) => (
                  <span key={st.id} className="pill px-1.5 py-0.5 text-[10px]">
                    {st.role}: {st.state}
                  </span>
                ))}
              </div>
            )}
            {consensusLine && <div className="text-[11px] text-accent">{consensusLine}</div>}
            {trace.length > 0 && (
              <div className="space-y-1">
                {trace.map((item) => (
                  <div key={item.id} className="rounded border border-border bg-raised/40 px-2 py-1 text-[11px]">
                    <span className="font-mono text-foreground">{item.name}</span>{" "}
                    <span className="text-muted">({item.status})</span>
                  </div>
                ))}
              </div>
            )}
            {output ? (
              <MarkdownMessage
                content={output}
                streaming={busy}
                thinkingStartedAt={thinkStartRef.current ?? undefined}
                thinkingDurationMs={thinkDurationRef.current ?? undefined}
              />
            ) : busy ? (
              <div className="text-xs text-muted">waiting for the first token…</div>
            ) : null}
          </div>
        )}

        {!output && !busy && messages.length === 0 && (
          <div className="h-full flex items-center justify-center text-xs text-muted py-8">
            Ask the swarm something.
          </div>
        )}
      </div>

      {/* Composer */}
      <div className="border-t border-border bg-surface p-2.5 flex-shrink-0 space-y-2">
        {error && <div className="text-xs text-red-400 break-words">error: {error}</div>}
        <div className="flex gap-1.5 items-end">
          <textarea
            value={prompt}
            onChange={(e) => setPrompt(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter" && !e.shiftKey) {
                e.preventDefault();
                void send();
              }
            }}
            placeholder="Prompt (Enter to send, Shift+Enter newline)"
            rows={2}
            disabled={busy}
            className="field flex-1 p-2 resize-none text-xs"
          />
          <div className="flex flex-col gap-1">
            <button onClick={send} disabled={busy || !prompt.trim()} className="btn btn-primary px-3 py-1.5 text-xs">
              {busy ? (runMode === "direct" ? "streaming…" : "working…") : "send"}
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
