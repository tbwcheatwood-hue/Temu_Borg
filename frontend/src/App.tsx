import { useCallback, useEffect, useRef, useState } from "react";
import { ConversationPane } from "./components/ConversationPane";
import { useConversations, type ConversationMeta } from "./lib/conversations";
import {
  ApiError,
  agentCompletion,
  assignRole,
  chatCompletion,
  type ChatMessage,
  clearRole,
  endpointUrl,
  getAdminKey,
  getApiKey,
  getScheduling,
  health,
  listModels,
  listNodes,
  listOllamaModels,
  orchestratorStatus,
  submitTask,
  cancelTask,
  workspacePng,
  type OrchestratorStatus,
  type RunMode,
  type WorkflowView,
  setAdminKey,
  setApiKey,
  setSchedulingProfile,
  setTrust,
  telemetryUrl,
  type AgentEvent,
  type HardwareWeights,
  type ModelInfo,
  type NodeInfo,
  type SchedulingProfileInfo,
  type SchedulingView,
  type TelemetrySample,
  type Thermal,
} from "./lib/api";

const HARDWARE_ROWS: { key: keyof HardwareWeights; label: string }[] = [
  { key: "free_vram", label: "free VRAM" },
  { key: "model_fits", label: "model fits" },
  { key: "gpu_utilization", label: "GPU use" },
  { key: "cpu_utilization", label: "CPU" },
  { key: "gpu_temperature", label: "GPU temp" },
];

function ProfileDetail({ title, profile }: { title: string; profile: SchedulingProfileInfo | undefined }) {
  if (!profile) return null;
  return (
    <div className="space-y-2">
      <h3 className="text-[11px] uppercase tracking-wider text-muted">{title}</h3>
      <p className="text-[11px] text-muted">{profile.summary}</p>
      <WeightBars hardware={profile.hardware} />
    </div>
  );
}

function WeightBars({ hardware }: { hardware: HardwareWeights }) {
  return (
    <div className="space-y-1.5">
      {HARDWARE_ROWS.map((row) => {
        const value = hardware[row.key];
        const width = Math.max(0, Math.min(100, (value / 10) * 100));
        return (
          <div key={row.key}>
            <div className="flex justify-between text-[11px] text-muted">
              <span>{row.label}</span>
              <span className="text-foreground">{value}</span>
            </div>
            <div className="mt-0.5 h-1 rounded-full bg-raised">
              <div className="h-1 rounded-full bg-accent" style={{ width: `${width}%` }} />
            </div>
          </div>
        );
      })}
    </div>
  );
}

const AUTO_MODEL = "(auto: first loaded)";

interface ToolTrace {
  id: string;
  name: string;
  status: string;
  detail: string;
}

function formatVram(used: number | null, total: number | null): string {
  if (total == null) return "VRAM unknown";
  const gib = (bytes: number) => `${(bytes / 1024 ** 3).toFixed(1)} GiB`;
  return used == null ? gib(total) : `${gib(used)} / ${gib(total)}`;
}

function formatTemp(celsius: number | null | undefined): string {
  if (celsius == null || Number.isNaN(celsius)) return "—";
  return `${Math.round(celsius)}°`;
}

function formatFan(rpm: number | null | undefined, percent: number | null | undefined): string {
  if (rpm != null && !Number.isNaN(rpm)) return `${Math.round(rpm)} rpm`;
  if (percent != null && !Number.isNaN(percent)) return `${Math.round(percent)}%`;
  return "—";
}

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

const QR_NAME = /qr-[0-9a-fA-F]+\.png/g;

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

function formatMiB(bytes: number | null | undefined): string {
  if (bytes == null || Number.isNaN(bytes)) return "—";
  return `${Math.round(bytes / (1024 * 1024))} MiB`;
}

function SensorChip({ label, temp, fan, detail, title }: { label: string; temp: string; fan: string; detail?: string; title?: string }) {
  return (
    <span className="pill shrink-0 inline-flex items-center gap-1.5 px-2 py-0.5 text-xs whitespace-nowrap" title={title ?? detail}>
      <span className="uppercase tracking-wider">{label}</span>
      <span className="text-foreground" title={`${label} temperature`}>{temp}</span>
      <span title={`${label} fan`}>{fan}</span>
      {detail ? <span className="text-muted">{detail}</span> : null}
    </span>
  );
}

export default function App() {
  const [apiKey, setApiKeyState] = useState(getApiKey);
  const [adminKey, setAdminKeyState] = useState(getAdminKey);
  const [scheduling, setScheduling] = useState<SchedulingView | null>(null);
  const [schedulingError, setSchedulingError] = useState("");
  const [status, setStatus] = useState("checking…");
  const [models, setModels] = useState<ModelInfo[]>([]);
  const [nodes, setNodes] = useState<NodeInfo[] | null>(null);
  const [model, setModel] = useState(AUTO_MODEL);
  const [prompt, setPrompt] = useState("");
  const chats = useConversations();
  const messages = chats.active?.messages ?? [];
  const [output, setOutput] = useState("");
  const [chatsOpen, setChatsOpen] = useState(true);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [role, setRole] = useState("coder");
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
    // Restore the open chat's controls once. Later edits stay on this chat.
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
      setSchedulingError("Admin key. VRAM conservation and hardware weights load with it.");
      return;
    }
    try {
      setScheduling(await getScheduling());
      setSchedulingError("");
    } catch (e) {
      setScheduling(null);
      setSchedulingError(e instanceof Error ? e.message : String(e));
    }
  }, []);

  useEffect(() => {
    void refreshScheduling();
  }, [adminKey, refreshScheduling]);

  const chooseProfile = async (id: string) => {
    try {
      await setSchedulingProfile(id);
      await refreshScheduling();
    } catch (e) {
      setSchedulingError(e instanceof Error ? e.message : String(e));
    }
  };

  const refreshNodes = async () => {
    try {
      setNodes(await listNodes());
      setError("");
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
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
          item.id === id
            ? {
                ...item,
                name: event.name || item.name,
                detail: `${item.detail}${event.arguments_delta || ""}`.slice(-400),
              }
            : item,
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
        current.map((item) =>
          item.id === id
            ? { ...item, status: event.ok ? "ok" : "error", detail: (event.output || "").slice(0, 500) }
            : item,
        ),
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
    if (window.innerWidth < 1024) setChatsOpen(false);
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
    const user: ChatMessage = { role: "user", content: prompt.trim() };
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
          {
            id,
            prompt: user.content,
            mode: runMode,
            model: model === AUTO_MODEL ? undefined : model,
            tools: useTools,
          },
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
          {
            model: chosen,
            messages: outbound,
            protocol,
            backend,
          },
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
      setError("");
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
    <div className="min-h-screen flex flex-col text-sm">
      <header className="border-b border-border">
        <div className="flex flex-wrap items-center gap-2 px-3 py-2">
          <h1 className="shrink-0 font-semibold tracking-wide">Temu Borg</h1>
          <span className={`pill shrink-0 text-xs px-2 py-0.5 whitespace-nowrap ${status.startsWith("ok") ? "" : "pill-alert"}`}>
            {status.split(" · ")[0]}
          </span>
          <SensorChip label="CPU" temp={formatTemp(thermal?.cpu_temperature_c)} fan={formatFan(thermal?.cpu_fan_rpm, null)} />
          {(thermal?.gpus ?? []).map((gpu) => (
            <SensorChip
              key={gpu.index}
              label={`GPU${gpu.index}`}
              temp={formatTemp(gpu.temperature_c)}
              fan={formatFan(null, gpu.fan_speed_percent)}
              detail={`${gpu.utilization_percent == null ? "—" : `${Math.round(gpu.utilization_percent)}%`} · ${formatMiB(gpu.vram_used_bytes)}/${formatMiB(gpu.vram_total_bytes)}`}
              title={`${gpu.name ?? `GPU${gpu.index}`} · ${formatMiB(gpu.vram_used_bytes)} used of ${formatMiB(gpu.vram_total_bytes)}`}
            />
          ))}
          {swarm?.memory?.ram_total != null && (
            <span
              className={`pill shrink-0 text-xs px-2 py-0.5 whitespace-nowrap ${swarm.memory.pressure ? "pill-alert" : ""}`}
              title={swarm.memory.note || "Measured system RAM. This is not extra VRAM."}
            >
              RAM {formatMiB(swarm.memory.ram_available)} free / {formatMiB(swarm.memory.ram_total)}
              {swarm.memory.lm_studio_gpu_offload ? " · gpu ratio" : " · no gpu offload"}
            </span>
          )}
          {swarm && (
            <span className={`pill shrink-0 text-xs px-2 py-0.5 whitespace-nowrap ${swarm.circuit_breakers.length ? "pill-alert" : ""}`}>
              {swarm.active_workflows} active
              {swarm.agents.length ? ` · ${swarm.agents.join(", ")}` : ""}
              {swarm.consensus ? ` · ${swarm.consensus}` : ""}
              {swarm.circuit_breakers.length ? ` · breaker ${swarm.circuit_breakers.map((item) => item.state).join(", ")}` : ""}
            </span>
          )}
          <button
            type="button"
            aria-pressed={settingsOpen}
            onClick={() => setSettingsOpen((open) => !open)}
            className={`ml-auto shrink-0 px-2 py-0.5 text-xs whitespace-nowrap ${settingsOpen ? "btn btn-primary" : "btn"}`}
          >
            Settings
          </button>
        </div>
        {settingsOpen && (
          <div className="flex flex-nowrap items-center gap-2 px-3 py-2 border-t border-border overflow-x-auto">
            <span className="shrink-0 text-xs text-muted whitespace-nowrap">
              endpoint <code className="text-foreground">{endpointUrl()}</code>
            </span>
            <span className="shrink-0 text-xs text-muted whitespace-nowrap">{status}</span>
            <input
              type="password"
              placeholder="gateway key"
              aria-label="gateway key"
              value={apiKey}
              onChange={(e) => {
                setApiKeyState(e.target.value.trim());
                setApiKey(e.target.value.trim());
                void refreshModels();
              }}
              className="field w-44 shrink-0 px-2 py-1 text-xs"
            />
            <input
              type="password"
              placeholder="admin key"
              aria-label="admin key"
              value={adminKey}
              onChange={(e) => {
                setAdminKeyState(e.target.value.trim());
                setAdminKey(e.target.value.trim());
              }}
              className="field w-44 shrink-0 px-2 py-1 text-xs"
            />
          </div>
        )}
      </header>

      <main className={`flex-1 grid grid-cols-1 gap-6 p-6 ${chatsOpen ? "lg:grid-cols-[320px_minmax(0,1fr)_280px]" : "lg:grid-cols-[320px_minmax(0,1fr)]"}`}>
        <aside className="space-y-4">
          <section className="panel p-4">
            <h2 className="text-xs uppercase tracking-wider text-muted mb-2">Models ({models.length})</h2>
            <ul className="max-h-72 overflow-y-auto space-y-1 font-mono text-xs">
              {models.map((m) => (
                <li key={m.id} className="model-row flex items-center gap-2 px-1 py-0.5">
                  <span className={m.loaded ? "dot dot-on" : "dot"} title={m.loaded ? "loaded" : "not loaded"} />
                  <span className="truncate" title={m.id}>
                    {m.id}
                  </span>
                  {!m.local && <span className="ml-auto text-[10px] text-muted">peer</span>}
                </li>
              ))}
              {models.length === 0 && <li className="text-muted">none yet</li>}
            </ul>
          </section>

          <section className="panel p-4">
            <div className="flex items-center justify-between mb-2">
              <h2 className="text-xs uppercase tracking-wider text-muted">Nodes</h2>
              <button onClick={refreshNodes} className="btn text-xs px-2 py-0.5">
                load
              </button>
            </div>
            <p className="text-[11px] text-muted mb-2">Loading nodes needs the admin key. Chat uses the gateway key.</p>
            {nodes && (
              <ul className="space-y-2 text-xs">
                {nodes.map((n) => (
                  <li key={n.node_id} className="card">
                    <div className="flex items-center gap-2">
                      <span className={n.online ? "dot dot-on" : "dot"} />
                      <span className="truncate">{n.name || n.node_id.slice(0, 12)}</span>
                      <span className="ml-auto text-muted">{n.trust}</span>
                    </div>
                    <div className="mt-1 text-[11px] text-muted">
                      {formatVram(n.vram_used_bytes, n.vram_total_bytes)}
                      {n.link_class ? ` · ${n.link_class}` : ""}
                    </div>
                    {n.pending_address && (
                      <div className="mt-1 flex items-center gap-1 text-[11px]">
                        <span className="text-muted">
                          observed {n.pending_address}:{n.pending_api_port}
                        </span>
                        <button onClick={() => change(n.node_id, "trusted", true)} className="btn px-2 py-0.5">
                          use this address
                        </button>
                      </div>
                    )}
                    <div className="mt-1 flex gap-1">
                      <button onClick={() => change(n.node_id, "trusted")} className="btn px-2 py-0.5">
                        trust
                      </button>
                      <button onClick={() => change(n.node_id, "revoked")} className="btn px-2 py-0.5">
                        revoke
                      </button>
                    </div>
                  </li>
                ))}
              </ul>
            )}
          </section>

          <section className="panel p-4">
            <h2 className="text-xs uppercase tracking-wider text-muted mb-2">Role</h2>
            <p className="text-[11px] text-muted mb-2">Admin key. `swarm/coder` then routes to the chosen model.</p>
            <div className="flex flex-col gap-2">
              <input
                value={role}
                onChange={(e) => setRole(e.target.value)}
                className="field px-2 py-1 text-xs"
              />
              <select
                value={roleModel}
                onChange={(e) => setRoleModel(e.target.value)}
                className="field px-2 py-1 text-xs"
              >
                <option value="">model</option>
                {models.map((m) => (
                  <option key={m.id} value={m.id}>
                    {m.id}
                  </option>
                ))}
              </select>
              <div className="flex gap-1">
                <button onClick={saveRole} className="btn px-2 py-0.5">
                  assign
                </button>
                <button
                  onClick={() => clearRole(role.trim()).catch((e) => setError(e instanceof Error ? e.message : String(e)))}
                  className="btn px-2 py-0.5"
                >
                  clear
                </button>
              </div>
            </div>
          </section>

          <section className="panel p-4">
            <h2 className="text-xs uppercase tracking-wider text-muted mb-2">Scheduling</h2>
            <p className="text-[11px] text-muted mb-2">Admin key. The active profile is what the next chat uses.</p>
            {schedulingError && <p className="text-[11px] text-muted mb-2">{schedulingError}</p>}
            {scheduling && (
              <div className="space-y-3">
                <div className="flex flex-wrap gap-1">
                  {scheduling.profiles.map((profile) => (
                    <button
                      key={profile.id}
                      onClick={() => chooseProfile(profile.id)}
                      className={`px-2 py-0.5 text-xs ${profile.id === scheduling.active ? "btn btn-primary" : "btn"}`}
                    >
                      {profile.label}
                    </button>
                  ))}
                </div>
                <ProfileDetail title="VRAM conservation" profile={scheduling.profiles.find((p) => p.id === "vram-conservation")} />
                <ProfileDetail
                  title={`Hardware · ${scheduling.profiles.find((p) => p.id === scheduling.active)?.label ?? scheduling.active}`}
                  profile={scheduling.profiles.find((p) => p.id === scheduling.active)}
                />
              </div>
            )}
          </section>
        </aside>

        <section className="panel flex flex-col">
          <div className="px-4 py-2 border-b border-border flex flex-wrap items-center gap-2">
            <span className="text-muted text-xs">mode</span>
            <select
              value={runMode}
              onChange={(e) => setRunMode(e.target.value as RunMode)}
              className="field px-2 py-1 text-xs"
              aria-label="run mode"
            >
              <option value="automatic">automatic</option>
              <option value="direct">direct</option>
              <option value="swarm">swarm</option>
              <option value="consensus">consensus</option>
              <option value="resource-saver">resource-saver</option>
            </select>
            <span className="text-muted text-xs">model</span>
            <select
              value={model}
              onChange={(e) => setModel(e.target.value)}
              className="field px-2 py-1 text-xs max-w-md"
            >
              <option value={AUTO_MODEL}>{AUTO_MODEL}</option>
              {(backend === "ollama" ? ollamaModels : models.map((m) => m.id)).map((id) => (
                <option key={id} value={id}>
                  {id}
                </option>
              ))}
            </select>
            <label className="text-xs text-muted inline-flex items-center gap-1" title="Interactive tools run in Direct mode and in orchestrated modes.">
              <input type="checkbox" checked={useTools} onChange={(e) => setUseTools(e.target.checked)} />
              agent tools
            </label>
            <button
              type="button"
              aria-pressed={chatsOpen}
              onClick={() => setChatsOpen((open) => !open)}
              className={`ml-auto px-2 py-0.5 text-xs ${chatsOpen ? "btn btn-primary" : "btn"}`}
            >
              chats
            </button>
            {runMode === "direct" && useTools && (
              <>
                <select value={backend} onChange={(e) => setBackend(e.target.value as "swarm" | "ollama" | "openai")} className="field px-2 py-1 text-xs">
                  <option value="swarm">swarm</option>
                  <option value="ollama">ollama</option>
                  <option value="openai">openai</option>
                </select>
                <select value={protocol} onChange={(e) => setProtocol(e.target.value as "auto" | "native" | "assisted")} className="field px-2 py-1 text-xs">
                  <option value="auto">auto</option>
                  <option value="native">native</option>
                  <option value="assisted">assisted</option>
                </select>
              </>
            )}
          </div>
          {(stages.length > 0 || consensusLine) && (
            <div className="px-4 py-2 border-b border-border text-xs text-muted space-y-1">
              {consensusLine ? <div>consensus {consensusLine}</div> : null}
              {stages.map((stage) => (
                <div key={stage.id}>
                  <div>
                    {stage.role} · {stage.state}
                    {stage.model ? ` · ${stage.model}` : ""}
                    {stage.gpu_index != null ? ` · GPU${stage.gpu_index}` : ""}
                    {stage.verdict ? ` · ${stage.verdict}` : ""}
                    {stage.error ? ` · ${stage.error}` : ""}
                  </div>
                  {(stage.tools ?? []).map((tool) => (
                    <div key={`${stage.id}-${tool.id}`} className="mt-1 pl-2">
                      {tool.agent} · {tool.name} · {tool.status}
                      {tool.verified ? " · verified" : ""}
                      {tool.artifact_path ? ` · ${tool.artifact_path}` : ""}
                      {tool.output ? <pre className="whitespace-pre-wrap text-[11px]">{tool.output.slice(0, 400)}</pre> : null}
                      {tool.preview ? <img src={tool.preview} alt={tool.artifact_path || tool.name} className="mt-1 max-h-40" /> : null}
                    </div>
                  ))}
                </div>
              ))}
            </div>
          )}
          {trace.length > 0 && (
            <ul className="px-4 py-2 border-b border-border space-y-1 max-h-48 overflow-y-auto">
              {trace.map((item) => (
                <li key={item.id} className="card text-xs">
                  <div className="flex gap-2">
                    <span className="text-foreground">{item.name}</span>
                    <span className="text-muted">{item.status}</span>
                  </div>
                  {item.detail && <pre className="mt-1 whitespace-pre-wrap text-[11px] text-muted">{item.detail}</pre>}
                </li>
              ))}
            </ul>
          )}
          <div className="flex-1 p-4 whitespace-pre-wrap overflow-y-auto min-h-[40vh] space-y-3">
            {messages.map((message, index) => (
              <div key={`${message.role}-${index}`}>
                <div className="text-xs uppercase tracking-wide text-muted">{message.role}</div>
                <div>{message.content}</div>
                {qrNames(message.content).map((name) => (
                  <QrPicture key={name} name={name} />
                ))}
                {message.images?.map((src) => (
                  <img key={src.slice(0, 64)} src={src} alt="generated" className="mt-2 h-48 w-48 bg-white p-2" />
                ))}
              </div>
            ))}
            {output ? <div>{output}</div> : null}
            {!output && messages.length === 0 &&
              (busy ? (
                <span className="text-muted">waiting for the first token…</span>
              ) : (
                <span className="text-muted">Ask the swarm something.</span>
              ))}
            {busy && !output && <div className="text-muted">waiting for the first token…</div>}
          </div>
          {error && <div className="notice px-4 py-2 text-xs border-t border-border">error: {error}</div>}
          <div className="p-4 border-t border-border flex gap-2">
            <textarea
              value={prompt}
              onChange={(e) => setPrompt(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter" && !e.shiftKey) {
                  e.preventDefault();
                  void send();
                }
              }}
              placeholder="Prompt (Enter to send, Shift+Enter for a new line)"
              rows={3}
              disabled={busy}
              className="field flex-1 p-2 resize-none"
            />
            <div className="flex gap-2 self-end">
              <button onClick={send} disabled={busy || !prompt.trim()} className="btn btn-primary px-4 py-2">
                {busy ? (runMode === "direct" ? "streaming…" : "working…") : "send"}
              </button>
              <button type="button" onClick={stop} disabled={!busy} className="btn px-4 py-2">
                stop
              </button>
              <button type="button" onClick={newChat} disabled={!busy && messages.length === 0 && !output} className="btn px-4 py-2">
                new chat
              </button>
            </div>
          </div>
        </section>
        {chatsOpen && (
          <div
            className="max-lg:fixed max-lg:inset-0 max-lg:z-30 max-lg:bg-black/50"
            onClick={() => {
              if (window.innerWidth < 1024) setChatsOpen(false);
            }}
          >
            <div
              className="max-lg:ml-auto max-lg:h-full max-lg:w-80 max-lg:overflow-y-auto max-lg:bg-bg max-lg:p-4"
              onClick={(event) => event.stopPropagation()}
            >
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
                onClose={() => setChatsOpen(false)}
              />
            </div>
          </div>
        )}
      </main>
    </div>
  );
}
