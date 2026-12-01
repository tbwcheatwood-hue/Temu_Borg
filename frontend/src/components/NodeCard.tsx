import { useState } from "react";
import { Play, StopCircle, Loader2, Wifi, AlertCircle, CheckCircle2 } from "lucide-react";
import type { NodeInfo } from "../lib/types";

interface NodeCardProps {
  node: NodeInfo;
  x: number;
  y: number;
  selected: boolean;
  onSelect: () => void;
  onCommand: ((cmd: object) => void) | undefined;
}

const VENDOR_COLOR: Record<string, string> = {
  nvidia: "#76b900",
  amd: "#ed4c3c",
  intel: "#0071c5",
  apple: "#000000",
  unknown: "#8A8F98",
};

export function NodeCard({
  node,
  x,
  y,
  selected,
  onSelect,
  onCommand,
}: NodeCardProps) {
  const gpu = node.hardware?.gpus?.[0];
  const vramPct =
    gpu?.vramTotalBytes && gpu?.vramUsedBytes != null
      ? Math.round((gpu.vramUsedBytes / gpu.vramTotalBytes) * 100)
      : 0;
  const [loadingModel, setLoadingModel] = useState("");
  const [newRole, setNewRole] = useState("");

  const vendorColor = VENDOR_COLOR[gpu?.vendor ?? "unknown"] ?? "#8A8F98";
  const healthColor =
    node.healthScore > 0.7 ? "#6B8E6B" : node.healthScore > 0.3 ? "#D97736" : "#ef4444";

  return (
    <div
      className={`absolute transform translate-x-1/2 translate-y-1/2 w-80 rounded-lg border border-border bg-surface/90 backdrop-blur shadow-2xl p-4 transition-all duration-200 hover:border-copper/50`}
      style={{
        left: `calc(50% + ${x}px)`,
        top: `calc(50% + ${y}px)`,
        borderColor: selected ? "#A78BFA" : "inherit",
      }}
      onClick={onSelect}
    >
      <div className="flex items-center gap-2 mb-2">
        <h3 className="text-sm font-medium truncate">{node.name}</h3>
        <span
          className={`px-2 py-0.5 rounded text-[10px] font-mono border border-current`}
          style={{ color: node.trust === "trusted" ? "#6B8E6B" : "#D97736" }}
        >
          {node.trust}
        </span>
      </div>
      <div className="text-[11px] text-muted mb-2">{node.os} · {node.arch}</div>

      {/* GPU chip + VRAM bar */}
      <div className="mb-3">
        <div className="flex items-center justify-between mb-1">
          <span className="text-xs font-mono text-muted">
            {gpu?.name ?? "no GPU"}
          </span>
          <span className="text-xs font-mono" style={{ color: vendorColor }}>
            {gpu?.vendor}
          </span>
        </div>
        <div className="w-full h-2 bg-charcoal rounded overflow-hidden">
          <div
            className="h-full"
            style={{
              width: `${Math.min(vramPct, 100)}%`,
              background: vramPct > 90 ? "#ef4444" : vendorColor,
              transition: "width 0.3s",
            }}
          />
        </div>
        <div className="flex justify-between text-[10px] text-muted mt-1">
          <span>{gpu?.vramUsedBytes != null ? (gpu.vramUsedBytes / 1024 / 1024 / 1024).toFixed(1) + "G" : "–"}</span>
          <span>{gpu?.vramTotalBytes != null ? (gpu.vramTotalBytes / 1024 / 1024 / 1024).toFixed(1) + "G" : "–"}</span>
        </div>
      </div>

      {/* Tokens/sec */}
      <div className="flex items-center gap-2 mb-3">
        <span className="text-2xl font-mono text-lavender font-bold">
          {node.tokensPerSec.toFixed(1)}
        </span>
        <span className="text-xs text-muted">tok/s</span>
        <span className="ml-auto text-[10px] uppercase tracking-wider text-muted">
          {node.healthScore > 0.7 ? "healthy" : "degraded"}
        </span>
      </div>

      {/* Model pill */}
      <div className="mb-3">
        <div className="flex items-center justify-between mb-1">
          <span className="text-xs font-semibold text-muted uppercase tracking-wider">
            loaded model
          </span>
          {node.loadState === "loading" && (
            <Loader2 className="w-3 h-3 animate-spin text-copper" />
          )}
        </div>
        <div className={`flex items-center gap-2 px-3 py-1.5 rounded-lg border text-xs font-mono`}>
          {node.model ? (
            <>
              <span style={{ background: "#272A30", padding: "0 6px", borderRadius: 4 }}>{node.model}</span>
              <span className={`w-2 h-2 rounded-full ${node.loadState === "loaded" ? "bg-sage" : "bg-copper"}`} />
            </>
          ) : (
            <span className="text-muted">none</span>
          )}
        </div>
      </div>

      {/* Roles */}
      <div className="mb-3">
        <div className="flex flex-wrap gap-1 mb-1">
          {node.roles.map((r) => (
            <span key={r} className="px-2 py-0.5 rounded text-[10px] border border-current bg-surface/50">
              {r}
            </span>
          ))}
          {node.roles.length === 0 && <span className="text-[10px] text-muted">no roles</span>}
        </div>
        <div className="flex items-center gap-2">
          <input
            className="flex-1 px-2 py-1 bg-charcoal border border-border rounded text-xs text-slate-100 focus:border-copper outline-none"
            placeholder="add role (swarm/...)"
            value={newRole}
            onChange={(e) => setNewRole(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter" && newRole.trim() && onCommand) {
                onCommand({ type: "add_role", nodeId: node.id, role: newRole.trim() });
                setNewRole("");
              }
            }}
          />
        </div>
      </div>

      {/* Metrics row */}
      <div className="grid grid-cols-2 gap-2 mb-3">
        <MetStat label="GPU" val={gpu?.utilizationPercent != null ? Math.round(gpu.utilizationPercent) + "%" : "–"} />
        <MetStat label="CPU" val={node.hardware?.cpuUtilizationPercent != null ? Math.round(node.hardware.cpuUtilizationPercent) + "%" : "–"} />
        <MetStat label="Q" val={node.queueDepth} />
        <MetStat label="T" val={node.link?.latencyMs != null ? Math.round(node.link.latencyMs) + "ms" : "–"} />
      </div>

      {/* Actions */}
      <div className="grid grid-cols-2 gap-2">
        <button
          onClick={() => {
            if (onCommand) onCommand({ type: "ping", nodeId: node.id });
          }}
          className="px-2 py-1.5 text-xs border border-border rounded hover:bg-charcoal transition"
        >
          <Wifi className="w-3 h-3 mr-1" /> ping
        </button>
        <button
          onClick={() => {
            setLoadingModel("llama-3.1-8b");
            setTimeout(() => setLoadingModel(""), 1500);
          }}
          className="px-2 py-1.5 text-xs border border-border rounded hover:bg-charcoal transition"
        >
          <Play className="w-3 h-3 mr-1" /> load
        </button>
      </div>

      <div className={`mt-2 flex items-center justify-between text-[10px]`}>
        <span style={{ color: healthColor }} className="font-medium">
          {node.online ? "online" : "offline"}
        </span>
        <span className="text-muted">{node.link?.class ?? "–"} · {node.link?.bandwidthMbps != null ? Math.round(node.link.bandwidthMbps) + "Mbps" : "–"}</span>
      </div>
    </div>
  );
}

function MetStat({ label, val }: { label: string; val: string | number }) {
  return (
    <div className="flex flex-col">
      <span className="text-[10px] text-muted uppercase tracking-wider">{label}</span>
      <span className="text-xs font-mono text-slate-100">{val}</span>
    </div>
  );
}
