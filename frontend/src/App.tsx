import { useCallback, useEffect, useRef, useState } from "react";
import {
  ApiError,
  agentCompletion,
  assignRole,
  chatCompletion,
  clearRole,
  endpointUrl,
  getAdminKey,
  getApiKey,
  getScheduling,
  health,
  listModels,
  listNodes,
  listOllamaModels,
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
      temperature_c: gpu.temperature_c ?? null,
      fan_speed_percent: gpu.fan_speed_percent ?? null,
    })),
  };
}

function SensorChip({ label, temp, fan }: { label: string; temp: string; fan: string }) {
  return (
    <span className="pill shrink-0 inline-flex items-center gap-1.5 px-2 py-0.5 text-xs whitespace-nowrap">
      <span className="uppercase tracking-wider">{label}</span>
      <span className="text-foreground" title={`${label} temperature`}>{temp}</span>
      <span title={`${label} fan`}>{fan}</span>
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
  const [output, setOutput] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [role, setRole] = useState("coder");
  const [roleModel, setRoleModel] = useState("");
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [thermal, setThermal] = useState<Thermal | null>(null);
  const [useTools, setUseTools] = useState(false);
  const [protocol, setProtocol] = useState<"auto" | "native" | "assisted">("auto");
  const [backend, setBackend] = useState<"swarm" | "ollama" | "openai">("swarm");
  const [ollamaModels, setOllamaModels] = useState<string[]>([]);
  const [trace, setTrace] = useState<ToolTrace[]>([]);
  const localId = useRef("");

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

  const send = async () => {
    if (!prompt.trim() || busy) return;
    const pool = backend === "ollama" ? ollamaModels.map((id) => ({ id, loaded: true, local: true })) : models;
    const chosen =
      model === AUTO_MODEL ? (pool.find((m) => m.loaded && m.local) ?? pool.find((m) => m.local))?.id : model;
    if (!chosen) {
      setError(backend === "ollama" ? "No Ollama model is listed." : "No model available. Wait for the model list to load.");
      return;
    }
    setBusy(true);
    setOutput("");
    setTrace([]);
    setError("");
    const controller = new AbortController();
    const streamed = { yes: false };
    try {
      if (useTools) {
        await agentCompletion(
          {
            model: chosen,
            messages: [{ role: "user", content: prompt }],
            protocol,
            backend,
          },
          (event) => applyAgentEvent(event, streamed),
          controller.signal,
        );
      } else {
        await chatCompletion(
          { model: chosen, messages: [{ role: "user", content: prompt }] },
          (t) => setOutput((o) => o + t),
          controller.signal,
        );
      }
    } catch (e) {
      if (!(e instanceof DOMException && e.name === "AbortError")) {
        setError(e instanceof Error ? e.message : String(e));
      }
    } finally {
      setBusy(false);
    }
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
        <div className="flex flex-nowrap items-center gap-2 px-3 py-2 overflow-x-auto">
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
            />
          ))}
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

      <main className="flex-1 grid grid-cols-1 lg:grid-cols-[320px_1fr] gap-6 p-6">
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
            <label className="text-xs text-muted inline-flex items-center gap-1">
              <input type="checkbox" checked={useTools} onChange={(e) => setUseTools(e.target.checked)} />
              tools
            </label>
            {useTools && (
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
          <div className="flex-1 p-4 whitespace-pre-wrap overflow-y-auto min-h-[40vh]">
            {output ||
              (busy ? (
                <span className="text-muted">waiting for the first token…</span>
              ) : (
                <span className="text-muted">Ask the swarm something.</span>
              ))}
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
            <button onClick={send} disabled={busy || !prompt.trim()} className="btn btn-primary self-end px-4 py-2">
              {busy ? "streaming…" : "send"}
            </button>
          </div>
        </section>
      </main>
    </div>
  );
}
