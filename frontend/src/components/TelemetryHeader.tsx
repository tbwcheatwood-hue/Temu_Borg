import { memo, useCallback, useEffect, useRef, useState } from "react";
import {
  ApiError,
  getAdminKey,
  getApiKey,
  getMcpLockdown,
  getNodeRole,
  getScheduling,
  health,
  orchestratorStatus,
  setAdminKey,
  setApiKey,
  setMcpLockdown,
  setNodeRole,
  setSchedulingProfile,
  streamSwarmTail,
  type McpLockdownState,
  type NodeMode,
  type NodeRoleConflict,
  type NodeRoleState,
  type OrchestratorStatus,
  type SchedulingView,
  type TelemetrySample,
  type Thermal,
} from "../lib/api";
import { describeRoleConflict, parseRoleConflict, roleLabel, workerPausedHint } from "../lib/roleHelpers";
import { useWorkspace } from "../lib/store";
import { useTelemetrySocket } from "../lib/telemetrySocket";
import { RoleModeSwitch } from "./RoleModeSwitch";
import { RoleSwitchDialog } from "./RoleSwitchDialog";
import { TactileSwitch } from "./TactileSwitch";
import { formatFan, formatGb, formatTemp } from "./AssistantPanel";

const SensorChip = memo(function SensorChip({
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
      className="inline-flex items-center gap-1.5 px-2 py-0.5 text-[11px] border border-border rounded bg-recessed/70 whitespace-nowrap metric-num"
      title={detail}
    >
      <span className="uppercase tracking-wider text-muted text-[10px]">{label}</span>
      <span className="text-foreground font-medium min-w-[2.75rem] text-right">{temp}</span>
      <span className="text-muted min-w-[3rem] text-right">{fan}</span>
      {detail ? <span className="text-muted">{detail}</span> : null}
    </span>
  );
});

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

export const TelemetryHeader = memo(function TelemetryHeader({ onKeysChange }: TelemetryHeaderProps) {
  const {
    theme,
    setTheme,
    sidebarCollapsed,
    setSidebarCollapsed,
    terminalCollapsed,
    setTerminalCollapsed,
    zenMode,
    toggleZenMode,
    centerView,
    setCenterView,
    setCommandPaletteOpen,
    pushToast,
  } = useWorkspace();

  const [apiKey, setApiKeyState] = useState(getApiKey);
  const [adminKey, setAdminKeyState] = useState(getAdminKey);
  const [status, setStatus] = useState("checking...");
  const [thermal, setThermal] = useState<Thermal | null>(null);
  const [swarm, setSwarm] = useState<OrchestratorStatus | null>(null);
  const [scheduling, setSchedulingState] = useState<SchedulingView | null>(null);
  const [schedulingError, setSchedulingError] = useState("");
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [lockdown, setLockdownState] = useState<McpLockdownState | null>(null);
  const [lockdownBusy, setLockdownBusy] = useState(false);
  const [role, setRole] = useState<NodeRoleState | null>(null);
  const [roleBusy, setRoleBusy] = useState(false);
  const [roleConflict, setRoleConflict] = useState<NodeRoleConflict | null>(null);
  const [pendingRole, setPendingRole] = useState<NodeMode | null>(null);
  const localId = useRef("");
  const knownBreakersRef = useRef<Set<string>>(new Set());

  useEffect(() => {
    let cancelled = false;
    const pull = async () => {
      try {
        const next = await orchestratorStatus();
        if (cancelled) return;
        setSwarm(next);
        const activeKeys = new Set(
          (next.circuit_breakers ?? [])
            .filter((b) => b.state.toLowerCase() !== "closed")
            .map((b) => b.key),
        );
        for (const cb of next.circuit_breakers ?? []) {
          if (cb.state.toLowerCase() !== "closed" && !knownBreakersRef.current.has(cb.key)) {
            pushToast({
              tone: "warning",
              title: `Circuit breaker ${cb.state}: ${cb.key}`,
              detail: cb.reason ?? undefined,
            });
          }
        }
        knownBreakersRef.current = activeKeys;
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
  }, [pushToast]);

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
    const healthTimer = window.setInterval(() => void poll(), 2_000);

    return () => {
      cancelled = true;
      window.clearInterval(healthTimer);
    };
  }, [apiKey]);

  useTelemetrySocket((data) => {
    try {
      const frame = JSON.parse(data) as TelemetrySample;
      if (localId.current && frame.node_id === localId.current) {
        const next = thermalFromSample(frame);
        if (next) setThermal(next);
      }
    } catch {
      // ignore a malformed sample
    }
  }, apiKey);

  const refreshScheduling = useCallback(async () => {
    if (!getAdminKey()) {
      setSchedulingState(null);
      setSchedulingError("Admin key required for VRAM conservation and scheduling profiles.");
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

  // Swarm-wide MCP read-only kill switch, shared by every node.
  useEffect(() => {
    if (!adminKey) {
      setLockdownState(null);
      return;
    }
    let cancelled = false;
    const pull = async () => {
      try {
        const next = await getMcpLockdown();
        if (!cancelled) setLockdownState(next);
      } catch {
        if (!cancelled) setLockdownState(null);
      }
    };
    void pull();
    const timer = window.setInterval(() => void pull(), 10_000);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, [adminKey]);

  const refreshRole = useCallback(async () => {
    if (!getAdminKey()) {
      setRole(null);
      return;
    }
    try {
      setRole(await getNodeRole());
    } catch {
      // Keep the last known mode; the heartbeat poll will retry.
    }
  }, []);

  // Live role: initial read plus a 10 s fallback poll.
  useEffect(() => {
    if (!adminKey) {
      setRole(null);
      return;
    }
    void refreshRole();
    const timer = window.setInterval(() => void refreshRole(), 10_000);
    return () => window.clearInterval(timer);
  }, [adminKey, refreshRole]);

  // A peer or another tab changed a role: follow the tail event at once.
  useEffect(() => {
    if (!adminKey) return;
    let active = true;
    let controller: AbortController | null = null;
    let retryTimer: number | null = null;
    let backoffMs = 1_000;
    const connect = async () => {
      if (!active) return;
      controller = new AbortController();
      try {
        await streamSwarmTail((event) => {
          if (event.kind === "node_role_changed") void refreshRole();
        }, controller.signal);
        backoffMs = 1_000;
      } catch {
        // reconnect with backoff
      }
      if (!active) return;
      retryTimer = window.setTimeout(() => void connect(), backoffMs);
      backoffMs = Math.min(10_000, backoffMs * 1.6);
    };
    void connect();
    return () => {
      active = false;
      controller?.abort();
      if (retryTimer !== null) window.clearTimeout(retryTimer);
    };
  }, [adminKey, refreshRole]);

  const applyRole = async (mode: NodeMode, force = false) => {
    setRoleBusy(true);
    try {
      const next = await setNodeRole(mode, force);
      setRole(next);
      setRoleConflict(null);
      setPendingRole(null);
      pushToast({
        tone: "success",
        title: `Node mode: ${roleLabel(next.mode)}`,
        detail: next.persisted ? undefined : "Runtime only; the config file was not updated.",
      });
    } catch (e) {
      if (e instanceof ApiError && e.status === 409) {
        const conflict = parseRoleConflict(e.body);
        if (conflict) {
          setPendingRole(mode);
          setRoleConflict(conflict);
          if (force) {
            pushToast({
              tone: "danger",
              title: "Role change still blocked",
              detail: describeRoleConflict(e.body),
            });
          }
          return;
        }
      }
      pushToast({
        tone: "danger",
        title: "Role change failed",
        detail: e instanceof Error ? e.message : String(e),
      });
    } finally {
      setRoleBusy(false);
    }
  };

  const toggleLockdown = async () => {
    const previous = lockdown;
    const next = !(previous?.engaged ?? false);
    setLockdownBusy(true);
    setLockdownState((current) => {
      if (current) return { ...current, engaged: next };
      return {
        engaged: next,
        read_only_allowed: true,
        inference_allowed: true,
        blocked_tiers: ["mutating", "restricted"],
      };
    });
    try {
      const state = await setMcpLockdown(next);
      setLockdownState(state);
      pushToast({
        tone: next ? "warning" : "success",
        title: next ? "MCP read-only lockdown engaged" : "MCP lockdown disarmed",
        detail: next
          ? "Mutating and restricted MCP tools are blocked swarm-wide; read-only tools and LLM inference keep running."
          : "MCP tool tiers returned to normal.",
      });
    } catch (e) {
      setLockdownState(previous);
      pushToast({
        tone: "danger",
        title: "MCP lockdown change failed",
        detail: e instanceof Error ? e.message : String(e),
      });
    } finally {
      setLockdownBusy(false);
    }
  };

  const chooseProfile = async (id: string) => {
    try {
      await setSchedulingProfile(id);
      await refreshScheduling();
      pushToast({ tone: "success", title: `Scheduling profile set to ${id}` });
    } catch (e) {
      setSchedulingError(e instanceof Error ? e.message : String(e));
    }
  };

  const endpointHref =
    typeof location !== "undefined" ? new URL("/v1", location.origin).href : "/v1";

  const copyEndpoint = async () => {
    try {
      await navigator.clipboard.writeText(endpointHref);
      pushToast({ tone: "success", title: "Copied OpenAI endpoint", detail: endpointHref });
    } catch {
      pushToast({ tone: "warning", title: "Clipboard unavailable", detail: endpointHref });
    }
  };

  const healthy = status.startsWith("ok");

  return (
    <header className="border-b border-border bg-panel/95 shrink-0 z-20">
      <div className="flex flex-wrap items-center gap-2 px-3 py-1.5">
        <div className="flex items-center gap-2 shrink-0">
          <span className={`led-dot ${healthy ? "led-dot-success" : "led-dot-danger"}`} />
          <h1 className="font-semibold tracking-wide text-foreground">Temu Borg</h1>
          <span
            className={`pill text-[10px] px-2 py-0.5 whitespace-nowrap metric-num ${
              healthy ? "text-success border-success/40" : "pill-alert"
            }`}
          >
            {status.split(" · ")[0]}
          </span>
        </div>

        {thermal && (
          <div className="flex flex-wrap items-center gap-1.5">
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
          </div>
        )}

        {swarm?.memory?.ram_total != null && (
          <span
            className={`pill shrink-0 text-[11px] px-2 py-0.5 whitespace-nowrap metric-num ${
              swarm.memory.pressure ? "border-warning/60 text-warning" : ""
            }`}
          >
            RAM {formatGb(swarm.memory.ram_available)} free / {formatGb(swarm.memory.ram_total)}
          </span>
        )}

        {swarm && (
          <span
            className={`pill shrink-0 text-[11px] px-2 py-0.5 whitespace-nowrap metric-num ${
              swarm.circuit_breakers.length ? "border-warning/60 text-warning" : ""
            }`}
          >
            {swarm.active_workflows} active
            {swarm.agents.length ? ` · ${swarm.agents.join(", ")}` : ""}
            {swarm.circuit_breakers.length
              ? ` · breaker ${swarm.circuit_breakers.map((i) => i.state).join(", ")}`
              : ""}
          </span>
        )}

        <div className="flex flex-col items-start gap-0.5 shrink-0">
          <RoleModeSwitch
            mode={role?.mode ?? "coordinator"}
            busy={roleBusy}
            disabled={!adminKey || !role}
            onChange={(next) => void applyRole(next)}
          />
          {role && workerPausedHint(role.mode) && (
            <span className="pill px-1.5 py-0 text-[9px] border-warning/50 text-warning whitespace-nowrap">
              {workerPausedHint(role.mode)}
            </span>
          )}
        </div>

        <div className="ml-auto flex items-center gap-1.5 flex-wrap">
          {/* Center View Switcher: Editor | Topology */}
          <div className="inline-flex items-center rounded border border-border bg-recessed/70 p-0.5 gap-0.5">
            <button
              type="button"
              onClick={() => setCenterView("editor")}
              className={`px-2 py-0.5 rounded text-[10px] font-medium transition-colors ${
                centerView === "editor"
                  ? "bg-elevated text-foreground border border-accent/50"
                  : "text-muted hover:text-foreground"
              }`}
              title="Code Editor View"
            >
              Editor
            </button>
            <button
              type="button"
              onClick={() => setCenterView("topology")}
              className={`px-2 py-0.5 rounded text-[10px] font-medium transition-colors ${
                centerView === "topology"
                  ? "bg-accent text-accent-ink font-semibold"
                  : "text-muted hover:text-foreground"
              }`}
              title="Live Swarm Topology Graph"
            >
              Topology
            </button>
          </div>

          {/* Theme Switcher */}
          <div className="inline-flex items-center rounded border border-border bg-recessed/70 p-0.5 gap-0.5">
            <button
              type="button"
              onClick={() => setTheme("copper-slate")}
              className={`px-1.5 py-0.5 rounded text-[10px] inline-flex items-center gap-1 ${
                theme === "copper-slate"
                  ? "bg-elevated text-foreground border border-accent/50"
                  : "text-muted hover:text-foreground"
              }`}
              title="Copper-Slate dark theme"
            >
              <span className="w-2 h-2 rounded-full bg-[#d98252]" aria-hidden="true" />
              Copper
            </button>
            <button
              type="button"
              onClick={() => setTheme("lavender-olive")}
              className={`px-1.5 py-0.5 rounded text-[10px] inline-flex items-center gap-1 ${
                theme === "lavender-olive"
                  ? "bg-elevated text-foreground border border-accent/50"
                  : "text-muted hover:text-foreground"
              }`}
              title="Lavender-Olive dark theme"
            >
              <span className="w-2 h-2 rounded-full bg-[#b8a8f5]" aria-hidden="true" />
              Lavender
            </button>
          </div>

          <TactileSwitch
            pressed={lockdown?.engaged ?? false}
            onClick={() => void toggleLockdown()}
            disabled={!adminKey || lockdownBusy || !lockdown}
            variant="danger"
            label={lockdown?.engaged ? "Read-only ON" : "Read-only"}
            title={
              !adminKey
                ? "Admin key required for the MCP lockdown switch"
                : "Block all mutating and restricted MCP tools swarm-wide. Read-only tools and LLM inference keep running."
            }
          />
          <TactileSwitch
            pressed={!sidebarCollapsed}
            onClick={() => setSidebarCollapsed(!sidebarCollapsed)}
            label="Sidebar"
            shortcut="Ctrl+B"
            title="Toggle left sidebar (Ctrl+B)"
          />
          <TactileSwitch
            pressed={!terminalCollapsed}
            onClick={() => setTerminalCollapsed(!terminalCollapsed)}
            label="Terminal"
            shortcut="Ctrl+`"
            title="Toggle terminal drawer (Ctrl+`)"
          />
          <TactileSwitch
            pressed={zenMode}
            onClick={toggleZenMode}
            variant="accent"
            label="Zen"
            shortcut="Ctrl+Shift+Z"
            title="Toggle Zen Focus (Ctrl+Shift+Z)"
          />

          <button
            type="button"
            onClick={() => setCommandPaletteOpen(true)}
            className="btn px-2 py-0.5 text-[11px] inline-flex items-center gap-1.5"
            title="Open Swarm Command Palette (Ctrl+Shift+P or Alt+K)"
          >
            <span>Palette</span>
            <kbd className="kbd-cap">Ctrl+Shift+P</kbd>
          </button>

          <TactileSwitch
            pressed={settingsOpen}
            onClick={() => setSettingsOpen((open) => !open)}
            label="Settings"
            size="sm"
            title="API keys & VRAM scheduling profiles"
          />
        </div>
      </div>

      {settingsOpen && (
        <div className="flex flex-wrap items-center gap-2 px-3 py-2 border-t border-border bg-recessed/50">
          <div className="flex items-center gap-1.5 shrink-0 text-xs text-muted">
            <span>endpoint</span>
            <code className="text-foreground font-mono text-[11px] bg-panel px-1.5 py-0.5 rounded border border-border">
              {endpointHref}
            </code>
            <button
              type="button"
              onClick={() => void copyEndpoint()}
              className="btn px-1.5 py-0.5 text-[10px]"
              title="Copy /v1 endpoint URL"
            >
              Copy
            </button>
          </div>
          <span className="shrink-0 text-[11px] text-muted metric-num">{status}</span>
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
            className="field w-40 shrink-0 px-2 py-1 text-xs"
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
            className="field w-40 shrink-0 px-2 py-1 text-xs"
          />
          {schedulingError && <span className="text-xs text-accent">{schedulingError}</span>}
          {scheduling && (
            <div className="flex flex-wrap gap-1 ml-1">
              {scheduling.profiles.map((profile) => (
                <TactileSwitch
                  key={profile.id}
                  pressed={profile.id === scheduling.active}
                  onClick={() => void chooseProfile(profile.id)}
                  label={profile.label}
                  title={profile.summary}
                />
              ))}
            </div>
          )}
        </div>
      )}

      {roleConflict && (
        <RoleSwitchDialog
          conflict={roleConflict}
          busy={roleBusy}
          onCancel={() => {
            if (roleBusy) return;
            setRoleConflict(null);
            setPendingRole(null);
          }}
          onForce={() => {
            const target = pendingRole;
            if (target) void applyRole(target, true);
          }}
        />
      )}
    </header>
  );
});
