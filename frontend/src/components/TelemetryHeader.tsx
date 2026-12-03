import { useCallback, useEffect, useRef, useState } from "react";
import {
  getAdminKey,
  getApiKey,
  getScheduling,
  health,
  orchestratorStatus,
  setAdminKey,
  setApiKey,
  setSchedulingProfile,
  telemetryUrl,
  type OrchestratorStatus,
  type SchedulingView,
  type TelemetrySample,
  type Thermal,
} from "../lib/api";
import { formatFan, formatGb, formatTemp } from "./AssistantPanel";

function SensorChip({
  label,
  temp,
  fan,
  detail,
}: {
  label: string;
  temp: string;
  fan: string;
  detail?: string;
}) {
  return (
    <span
      className="inline-flex items-center gap-1 px-2 py-0.5 text-xs border rounded whitespace-nowrap"
      title={detail}
    >
      <span className="uppercase tracking-wider">{label}</span>
      <span className="text-foreground">{temp}</span>
      <span>{fan}</span>
      {detail ? <span className="text-muted">{detail}</span> : null}
    </span>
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

interface TelemetryHeaderProps {
  onKeysChange?: (hasApiKey: boolean, hasAdminKey: boolean) => void;
}

export function TelemetryHeader({ onKeysChange }: TelemetryHeaderProps) {
  const [apiKey, setApiKeyState] = useState(getApiKey);
  const [adminKey, setAdminKeyState] = useState(getAdminKey);
  const [status, setStatus] = useState("checking...");
  const [thermal, setThermal] = useState<Thermal | null>(null);
  const [swarm, setSwarm] = useState<OrchestratorStatus | null>(null);
  const [scheduling, setSchedulingState] = useState<SchedulingView | null>(null);
  const [schedulingError, setSchedulingError] = useState("");
  const [settingsOpen, setSettingsOpen] = useState(false);
  const localId = useRef("");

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
    let ws: WebSocket | null = null;
    let reconnectTimer: number | null = null;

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

    const connectWs = () => {
      if (cancelled) return;
      ws = new WebSocket(telemetryUrl());
      ws.onopen = () => {
        const key = getApiKey();
        if (key) ws?.send(JSON.stringify({ api_key: key }));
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
      ws.onclose = () => {
        if (!cancelled) {
          reconnectTimer = window.setTimeout(connectWs, 2_000);
        }
      };
    };

    void poll();
    const healthTimer = window.setInterval(() => void poll(), 2_000);
    connectWs();

    return () => {
      cancelled = true;
      window.clearInterval(healthTimer);
      if (reconnectTimer !== null) window.clearTimeout(reconnectTimer);
      ws?.close();
    };
  }, [apiKey]);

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
            <SensorChip
              label="CPU"
              temp={formatTemp(thermal.cpu_temperature_c)}
              fan={formatFan(thermal.cpu_fan_rpm, null)}
            />
            {thermal.gpus.map((gpu) => (
              <SensorChip
                key={gpu.index}
                label={`GPU${gpu.index}`}
                temp={formatTemp(gpu.temperature_c)}
                fan={formatFan(null, gpu.fan_speed_percent)}
                detail={`${gpu.utilization_percent == null ? "-" : `${Math.round(gpu.utilization_percent)}%`} · ${formatGb(gpu.vram_used_bytes)}/${formatGb(gpu.vram_total_bytes)}`}
              />
            ))}
          </>
        )}
        {swarm?.memory?.ram_total != null && (
          <span
            className={`pill shrink-0 text-xs px-2 py-0.5 whitespace-nowrap ${swarm.memory.pressure ? "pill-alert" : ""}`}
          >
            RAM {formatGb(swarm.memory.ram_available)} free / {formatGb(swarm.memory.ram_total)}
          </span>
        )}
        {swarm && (
          <span
            className={`pill shrink-0 text-xs px-2 py-0.5 whitespace-nowrap ${swarm.circuit_breakers.length ? "pill-alert" : ""}`}
          >
            {swarm.active_workflows} active
            {swarm.agents.length ? ` · ${swarm.agents.join(", ")}` : ""}
            {swarm.circuit_breakers.length
              ? ` · breaker ${swarm.circuit_breakers.map((i) => i.state).join(", ")}`
              : ""}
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
            endpoint{" "}
            <code className="text-foreground">
              {typeof location !== "undefined" ? new URL("/v1", location.origin).href : "/v1"}
            </code>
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
              onKeysChange?.(Boolean(v), Boolean(adminKey));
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
              onKeysChange?.(Boolean(apiKey), Boolean(v));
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
  );
}
