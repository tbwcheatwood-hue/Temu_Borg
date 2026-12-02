// Temu Borg IDE shell.
// Layout: header | [activity sidebar | editor+terminal | assistant dock] | status bar.
// Panes are resizable and backed by real daemon endpoints (fs, terminal, gateway).
import { useCallback, useEffect, useRef, useState } from "react";
import { useWorkspace } from "./lib/store";
import {
  getAdminKey,
  getApiKey,
  health,
  listModels,
  orchestratorStatus,
  setAdminKey,
  setApiKey,
  setSchedulingProfile,
  getScheduling,
  telemetryUrl,
  type Health,
  type ModelInfo,
  type OrchestratorStatus,
  type SchedulingView,
  type TelemetrySample,
  type Thermal,
} from "./lib/api";
import { FileExplorer } from "./components/FileExplorer";
import { NodeManagement } from "./components/NodeManagement";
import { EditorArea } from "./components/EditorArea";
import { TerminalPanel } from "./components/TerminalPanel";
import { AssistantPanel, formatGb, formatTemp, formatFan, vramPercent } from "./components/AssistantPanel";

const SIDEBAR_MIN = 15;
const SIDEBAR_MAX = 50;
const TERMINAL_MIN = 15;
const TERMINAL_MAX = 60;
const ASSISTANT_MIN = 15;
const ASSISTANT_MAX = 50;

type Rect = { width: number; height: number };

function useResizable(
  ref: React.RefObject<HTMLDivElement>,
  axis: "x" | "y",
  getSize: () => number,
  setSize: (v: number) => void,
  min: number,
  max: number,
  getContainer: () => Rect | null,
) {
  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    let active = false;
    let onMove: ((e: MouseEvent) => void) | null = null;
    let onUp: (() => void) | null = null;
    let container: Rect | null = null;
    const start = (e: MouseEvent) => {
      e.preventDefault();
      active = true;
      const page0 = axis === "x" ? e.clientX : e.clientY;
      const size0 = getSize();
      container = getContainer();
      onMove = (ev: MouseEvent) => {
        if (!active) return;
        const c = getContainer();
        if (c) container = c;
        if (!container) return;
        const delta = (axis === "x" ? ev.clientX : ev.clientY) - page0;
        const span = axis === "x" ? container.width : container.height;
        const deltaPct = span > 0 ? (delta / span) * 100 : 0;
        setSize(Math.max(min, Math.min(max, size0 + deltaPct)));
      };
      onUp = () => {
        active = false;
        if (onMove) window.removeEventListener("mousemove", onMove);
        if (onUp) window.removeEventListener("mouseup", onUp);
        document.body.style.cursor = "";
        onMove = null;
        onUp = null;
      };
      window.addEventListener("mousemove", onMove);
      window.addEventListener("mouseup", onUp);
      document.body.style.cursor = axis === "x" ? "ew-resize" : "ns-resize";
    };
    el.addEventListener("mousedown", start);
    return () => {
      el.removeEventListener("mousedown", start);
      if (onMove) window.removeEventListener("mousemove", onMove);
      if (onUp) window.removeEventListener("mouseup", onUp);
      document.body.style.cursor = "";
    };
  }, [ref, axis, getSize, setSize, min, max, getContainer]);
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

export default function App() {
  const {
    sidebarWidth,
    setSidebarWidth,
    terminalHeight,
    setTerminalHeight,
    assistantWidth,
    setAssistantWidth,
    assistantVisible,
    setAssistantVisible,
    activeActivity,
    setActiveActivity,
  } = useWorkspace();
  const sidebarRef = useRef<HTMLDivElement>(null);
  const terminalRef = useRef<HTMLDivElement>(null);
  const assistantRef = useRef<HTMLDivElement>(null);
  const mainRef = useRef<HTMLDivElement>(null);
  const centerRef = useRef<HTMLDivElement>(null);

  const mainRect = useCallback(() => {
    const el = mainRef.current;
    return el ? { width: el.clientWidth, height: el.clientHeight } : null;
  }, []);
  const centerRect = useCallback(() => {
    const el = centerRef.current;
    return el ? { width: el.clientWidth, height: el.clientHeight } : null;
  }, []);

  useResizable(sidebarRef, "x", () => sidebarWidth, setSidebarWidth, SIDEBAR_MIN, SIDEBAR_MAX, mainRect);
  useResizable(terminalRef, "y", () => terminalHeight, setTerminalHeight, TERMINAL_MIN, TERMINAL_MAX, centerRect);
  useResizable(assistantRef, "x", () => assistantWidth, setAssistantWidth, ASSISTANT_MIN, ASSISTANT_MAX, mainRect);

  const [apiKey, setApiKeyState] = useState(getApiKey);
  const [adminKey, setAdminKeyState] = useState(getAdminKey);
  const [status, setStatus] = useState("checking…");
  const [thermal, setThermal] = useState<Thermal | null>(null);
  const [swarm, setSwarm] = useState<OrchestratorStatus | null>(null);
  const [scheduling, setSchedulingState] = useState<SchedulingView | null>(null);
  const [schedulingError, setSchedulingError] = useState("");
  const [models, setModels] = useState<ModelInfo[]>([]);
  const [settingsOpen, setSettingsOpen] = useState(false);
  const localId = useRef("");

  const refreshModels = useCallback(async () => {
    try {
      setModels(await listModels());
    } catch {
      // header status handles the message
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
        const frame = JSON.parse(event.data) as TelemetrySample;
        if (localId.current && frame.node_id === localId.current) {
          const next = thermalFromSample(frame);
          if (next) setThermal(next);
        }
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
  }, [refreshModels, apiKey]);

  const refreshScheduling = useCallback(async () => {
    if (!getAdminKey()) {
      setSchedulingState(null);
      setSchedulingError("Admin key. VRAM conservation and hardware weights load with it.");
      return;
    }
    try {
      setSchedulingState(await getScheduling());
      setSchedulingError("");
    } catch (e) {
      setSchedulingState(null);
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

  return (
    <div className="min-h-screen flex flex-col text-sm bg-bg">
        <header className="border-b border-border">
          <div className="flex flex-wrap items-center gap-2 px-3 py-2">
            <h1 className="shrink-0 font-semibold tracking-wide">Temu Borg</h1>
            <span
              className={`pill shrink-0 text-xs px-2 py-0.5 whitespace-nowrap ${status.startsWith("ok") ? "" : "pill-alert"}`}
            >
              {status.split(" · ")[0]}
            </span>
            {thermal && (
              <>
                <SensorChip label="CPU" temp={formatTemp(thermal.cpu_temperature_c)} fan={formatFan(thermal.cpu_fan_rpm, null)} />
                {thermal.gpus.map((gpu) => (
                  <SensorChip
                    key={gpu.index}
                    label={`GPU${gpu.index}`}
                    temp={formatTemp(gpu.temperature_c)}
                    fan={formatFan(null, gpu.fan_speed_percent)}
                    detail={`GPU ${gpu.utilization_percent == null ? "—" : `${Math.round(gpu.utilization_percent)}%`} · VRAM ${vramPercent(gpu.vram_used_bytes, gpu.vram_total_bytes)} (${formatGb(gpu.vram_used_bytes)}/${formatGb(gpu.vram_total_bytes)})`}
                  />
                ))}
              </>
            )}
            {swarm?.memory?.ram_total != null && (
              <span className={`pill shrink-0 text-xs px-2 py-0.5 whitespace-nowrap ${swarm.memory.pressure ? "pill-alert" : ""}`}>
                RAM {formatGb(swarm.memory.ram_available)} free / {formatGb(swarm.memory.ram_total)}
              </span>
            )}
            {swarm && (
              <span className={`pill shrink-0 text-xs px-2 py-0.5 whitespace-nowrap ${swarm.circuit_breakers.length ? "pill-alert" : ""}`}>
                {swarm.active_workflows} active
                {swarm.agents.length ? ` · ${swarm.agents.join(", ")}` : ""}
                {swarm.circuit_breakers.length ? ` · breaker ${swarm.circuit_breakers.map((i) => i.state).join(", ")}` : ""}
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
                endpoint <code className="text-foreground">${typeof location !== "undefined" ? new URL("/v1", location.origin).href : "/v1"}</code>
              </span>
              <span className="shrink-0 text-xs text-muted whitespace-nowrap">{status}</span>
              <input
                type="password"
                placeholder="gateway key"
                aria-label="gateway key"
                value={apiKey}
                onChange={(e) => {
                  const v = e.target.value.trim();
                  setApiKeyState(v);
                  setApiKey(v);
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
                  const v = e.target.value.trim();
                  setAdminKeyState(v);
                  setAdminKey(v);
                  void refreshScheduling();
                }}
                className="field w-44 shrink-0 px-2 py-1 text-xs"
              />
              {schedulingError && <span className="text-xs text-accent">{schedulingError}</span>}
              {scheduling && (
                <div className="flex flex-wrap gap-1 ml-2">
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
              )}
            </div>
          )}
        </header>

        <div ref={mainRef} className="flex-1 flex overflow-hidden min-h-0">
          {/* Activity sidebar */}
          <aside
            className="flex flex-col min-w-0 border-r border-border bg-surface"
            style={{ width: `${sidebarWidth}%` }}
          >
            <div className="flex items-center gap-1 px-2 py-2 border-b border-border bg-raised/50">
              <button
                onClick={() => setActiveActivity("explorer")}
                className={`px-2 py-1 text-xs ${activeActivity === "explorer" ? "bg-accent text-accent-ink" : "text-muted hover:text-foreground hover:bg-raised/30"}`}
              >
                explorer
              </button>
              <button
                onClick={() => setActiveActivity("nodes")}
                className={`px-2 py-1 text-xs ${activeActivity === "nodes" ? "bg-accent text-accent-ink" : "text-muted hover:text-foreground hover:bg-raised/30"}`}
              >
                nodes
              </button>
            </div>
            <div className="flex-1 overflow-hidden min-h-0">
              {activeActivity === "explorer" ? <FileExplorer /> : <NodeManagement />}
            </div>
          </aside>
          <div className="divider-x cursor-ew-resize select-none" ref={sidebarRef} />

          {/* Center: editor + terminal */}
          <div ref={centerRef} className="flex-1 flex flex-col min-w-0 overflow-hidden">
            <div className="flex-1 min-h-0 border-b border-border bg-surface overflow-hidden relative">
              <EditorArea />
            </div>
            <div className="divider-y cursor-ns-resize select-none" ref={terminalRef} />
            <div style={{ height: `${terminalHeight}%` }} className="border-t border-border bg-surface overflow-hidden min-h-0">
              <TerminalPanel />
            </div>
          </div>

          <div className="divider-x cursor-ew-resize select-none" ref={assistantRef} />

          {/* Assistant dock */}
          <aside
            className="flex flex-col border-l border-border bg-surface overflow-hidden"
            style={{ width: `${assistantVisible ? assistantWidth : 0}%`, transition: "width 0.2s ease" }}
          >
            <AssistantPanel />
          </aside>
        </div>

        <footer className="border-t border-border bg-surface/60 px-3 py-1 text-[10px] text-muted flex items-center justify-between">
          <span>Temu Borg IDE</span>
          <span>{apiKey ? "gateway key set" : "no gateway key"} · {adminKey ? "admin key set" : "no admin key"}</span>
        </footer>
      </div>
  );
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
