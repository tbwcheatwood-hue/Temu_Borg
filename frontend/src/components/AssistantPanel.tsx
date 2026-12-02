// AI assistant panel: the existing chat interface, preserved and docked into
// the IDE. Conversation history, model routing, tool execution, and swarm
// orchestration all go through the same backend APIs as before.
import { useCallback, useEffect, useRef, useState } from "react";
import { ConversationPane } from "./ConversationPane";
import { useConversations, type ConversationMeta } from "../lib/conversations";
import {
  ApiError,
  agentCompletion,
  assignRole,
  chatCompletion,
  clearRole,
  endpointUrl,
  getAdminKey,
  getApiKey,
  health,
  listModels,
  listNodes,
  listOllamaModels,
  orchestratorStatus,
  submitTask,
  cancelTask,
  setAdminKey,
  setApiKey,
  setSchedulingProfile,
  setTrust,
  telemetryUrl,
  type AgentEvent,
  type ModelInfo,
  type NodeInfo,
  type OrchestratorStatus,
  type RunMode,
  type TelemetrySample,
  type Thermal,
  type SchedulingView,
  type WorkflowView,
  workspacePng,
  setRole,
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
  return used == null ? (total == null ? "VRAM unknown" : gib(total)) : `${gib(used)} / ${gib(total)}`;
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
function thermalFromSample(frame: TelemetrySample): Thermal | null {
  const hw = frame.hardware;
  if (!hw) return null;
  return {
    cpu_temperature_c: hw.cpu_temperature_c ?? null,
    cpu_fan_rpm: hw.cpu_fan_rpm ?? null,
    gpus: (hw.gpus ?? []).map((gpu, index) => ({
      index: gpu.index ?? index,
      name: gpu.name ?? null,
      temperature_c: gpu.temperature_c ?? null,
      fan_speed_percent: gpu.fan_speed_percent ?? null,
      utilization_percent: gpu.utilization_percent ?? null,
      vram_total_bytes: gpu.vram_total_bytes ?? null,
      vram_used_bytes: gpu.vram_used_bytes ?? null,
    })),
  };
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

function SensorChip({ label, temp, fan, detail }: { label: string; temp: string; fan: string; detail?: string }) {
  return (
    <span className="inline-flex items-center gap-1 px-2 py-0.5 text-xs border rounded whitespace-nowrap" title={detail}>
      <span className="uppercase tracking-wider">{label}</span>
      <span className="text-foreground">{temp}</span>
      <span>{fan}</span>
      {detail ? <span className="text-muted">{detail}</span> : null}
    </span>
  );
}

export function AssistantPanel() {
  const [apiKey, setApiKeyState] = useState(getApiKey);
  const [adminKey, setAdminKeyState] = useState(getAdminKey);
  const [scheduling, setScheduling] = useState<SchedulingView | null>(null);
  const [status, setStatus] = useState("checking…");
  const [models, setModels] = useState<ModelInfo[]>([]);
  const [nodes, setNodes] = useState<NodeInfo[] | null>(null);
  const [model, setModel] = useState(AUTO_MODEL);
  const [prompt, setPrompt] = useState("");
  const chats = useConversations();
  const messages = chats.active?.messages ?? [];
  const [output, setOutput] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [role, setRoleState] = useState("coder");
  const [roleModel, setRoleModel] = useState("");
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [thermal, setThermal] = useState<Thermal | null>(null);
  const [useTools, setUseTools] = useState(true);
  const [runMode, setRunMode] = useState<RunMode>("automatic");
  const [swarm, setSwarm] = useState<OrchestratorStatus | null>(null);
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

  const applyTelemetry = useCallback((frame: TelemetrySample) => {
    if (!frame.node_id) return;
    if (localId.current && frame.node_id === localId.current) {
      const next = thermalFromSample(frame);
      if (next) setThermal(next);
    }
    const gpu = frame.hardware?.gpus?.[0];
    setNodes((current) => {
      if (!current) return current;
      return current.map((node) =>
        node.node_id === frame.node_id
          ? {
              ...node,
              vram_total_bytes: gpu?.vram_total_bytes ?? node.vram_total_bytes,
              vram_used_bytes: gpu?.vram_used_bytes ?? node.vram_used_bytes,
              link_class: frame.link?.class ?? node.link_class,
            }
          : node,
      );
    });
  }, []);

  const refreshModels = useCallback(async () => {
    try {
      setModels(await listModels());
    } catch (e) {
      setStatus(e instanceof ApiError && e.status === 401 ? "API key required" : "gateway unreachable");
    }
  }, []);

  useEffect(() => {
    let cancelled = false;
    const pull = async () => {
      try {
        const next = await orchestratorStatus();
        if (!cancelled) setSwarm(next);
      } catch {
        if (!cancelled) setSwarm(null);
      }
    };
    void pull();
    const timer = window.setInterval(() => void pull(), 5000);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, []);

  useEffect(() => {
    let cancelled = false;
    const poll = async () => {
      try {
        const h = await health();
        if (cancelled) return;
        localId.current = h.node_id;
        setStatus(`${h.status} · node ${h.node_id.slice(0, 12)}`);
        if (h.thermal) setThermal(h.thermal);
      } catch {
        if (!cancelled) setStatus("gateway offline");
      }
    };
    void poll();
    void refreshModels();
    const healthTimer = setInterval(poll, 2_000);
    const modelTimer = setInterval(refreshModels, 5_000);
    const ws = new WebSocket(telemetryUrl());
    ws.onopen = () => {
      const key = getApiKey();
      if (key) ws.send(JSON.stringify({ api_key: key }));
    };
    ws.onmessage = (event) => {
      try {
        applyTelemetry(JSON.parse(event.data));
      } catch {
        // ignore a malformed sample
      }
    };
    return () => {
      cancelled = true;
      clearInterval(healthTimer);
      clearInterval(modelTimer);
      ws.close();
    };
  }, [refreshModels, apiKey, applyTelemetry]);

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

  const refreshScheduling = useCallback(async () => {
    if (!getAdminKey()) {
      setScheduling(null);
      return;
    }
    try {
      setScheduling(await (await fetch("/api/scheduling", { headers: { Authorization: `Bearer ${getAdminKey()}` } })).json());
    } catch {}
  }, []);

  const chooseProfile = async (id: string) => {
    try {
      await setSchedulingProfile(id);
      await refreshScheduling();
    } catch {}
  };

  const refreshNodes = async () => {
    try {
      setNodes(await listNodes());
    } catch {}
  };

  const applyAgentEvent = (event: AgentEvent, streamed: { yes: boolean }) => {
    if (event.type === "text" && event.delta) {
      streamed.yes = true;
      setOutput((current) => current + event.delta);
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
      setOutput((current) => (current.includes(event.content || "") ? current : `${current}${current ? "\n" : ""}${event.content}`));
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
            if (event.type === "text" && event.delta) assistant += event.delta;
            if (event.type === "done" && event.content) assistant = event.content;
          },
          controller.signal,
        );
      } else {
        await chatCompletion(
          { model: chosen, messages: outbound },
          (t) => {
            assistant += t;
            setOutput((o) => o + t);
          },
          controller.signal,
        );
      }
      const notes = toolNotes.length ? `\n\nTool results:\n${toolNotes.join("\n")}` : "";
      const content = `${assistant.trim()}${notes}`.trim();
      if (generation.current !== turn) return;
      chats.writeMessages(conversationId, [...outbound, { role: "assistant", content: content || "(no reply)", images }], meta);
      setOutput("");
    } catch (e) {
      if (generation.current !== turn) return;
      if (e instanceof DOMException && e.name === "AbortError") {
        if (assistant.trim()) {
          chats.writeMessages(conversationId, [...outbound, { role: "assistant", content: `${assistant.trim()}\n\nStopped.` }], meta);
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

  const saveRole = async () => {
    try {
      await assignRole(role.trim(), roleModel.trim());
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  const change = async (nodeId: string, trust: "trusted" | "revoked", acceptMove = false) => {
    try {
      await setTrust(nodeId, trust, acceptMove);
      await refreshNodes();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  return (
    <div className="flex flex-col h-full border-l border-border bg-surface">
      <div className="flex items-center justify-between px-3 py-2 border-b border-border bg-raised">
        <h2 className="text-xs uppercase tracking-wider text-muted">Assistant</h2>
        <button type="button" className="text-[10px] text-muted hover:text-foreground" title="Collapse assistant">
          〈
        </button>
      </div>
      <div className="overflow-y-auto p-3 min-h-0 flex-1">
        <div className="text-xs uppercase tracking-wide text-muted mb-1">Conversations</div>
        <ConversationPane
          conversations={chats.conversations}
          activeId={chats.active?.id ?? ""}
          onNew={newChat}
          onSelect={openChat}
          onRename={chats.rename}
          onTogglePin={chats.togglePin}
          onDelete={chats.remove}
          onClearAll={() => { abandonTurn(); chats.clearAll(); }}
          onClose={() => {}}
        />
      </div>
      <div className="border-t border-border bg-surface p-3 flex-shrink-0 min-h-[160px]">
        <div className="flex flex-wrap items-center gap-2 mb-2 text-xs">
          <span className="text-muted">mode</span>
          <select value={runMode} onChange={(e) => setRunMode(e.target.value as RunMode)} className="field px-2 py-1 text-xs">
            <option value="automatic">automatic</option>
            <option value="direct">direct</option>
            <option value="swarm">swarm</option>
            <option value="consensus">consensus</option>
            <option value="resource-saver">resource-saver</option>
          </select>
          <span className="text-muted">model</span>
          <select value={model} onChange={(e) => setModel(e.target.value)} className="field px-2 py-1 text-xs max-w-xs">
            <option value={AUTO_MODEL}>{AUTO_MODEL}</option>
            {(backend === "ollama" ? ollamaModels : models.map((m) => m.id)).map((id) => (
              <option key={id} value={id}>{id}</option>
            ))}
          </select>
          <label className="text-xs text-muted inline-flex items-center gap-1 cursor-pointer select-none">
            <input type="checkbox" checked={useTools} onChange={(e) => setUseTools(e.target.checked)} />
            agent tools
          </label>
        </div>
        <div className="whitespace-pre-wrap overflow-y-auto min-h-[6rem] space-y-2">
          {messages.map((message, index) => (
            <div key={`${message.role}-${index}`}>
              <div className="text-[10px] uppercase tracking-wide text-muted">{message.role}</div>
              <div className="whitespace-pre-wrap">{message.content}</div>
              {qrNames(message.content).map((name) => (
                <QrPicture key={name} name={name} />
              ))}
              {message.images?.map((src) => (
                <img key={src.slice(0, 64)} src={src} alt="generated" className="mt-2 h-40 w-40 bg-white p-2" />
              ))}
            </div>
          ))}
          {output ? <div className="whitespace-pre-wrap">{output}</div> : null}
          {!output && messages.length === 0 && (
            <span className="text-muted">Ask the swarm something.</span>
          )}
          {busy && !output && <div className="text-muted">waiting for the first token…</div>}
        </div>
        {error && <div className="text-xs text-accent mt-1">error: {error}</div>}
        <div className="mt-2 flex gap-2">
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
          <button onClick={send} disabled={busy || !prompt.trim()} className="btn btn-primary px-3 py-2 text-xs">
            {busy ? (runMode === "direct" ? "streaming…" : "working…") : "send"}
          </button>
          <button type="button" onClick={stop} disabled={!busy} className="btn px-3 py-2 text-xs">stop</button>
          <button type="button" onClick={newChat} disabled={!busy && messages.length === 0 && !output} className="btn px-3 py-2 text-xs">
            new chat
          </button>
        </div>
      </div>
    </div>
  );
}
