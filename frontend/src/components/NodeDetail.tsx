import { X, ChevronUp, ChevronDown, Play, StopCircle, Trash2, RefreshCw } from "lucide-react";
import type { NodeInfo } from "../lib/types";

interface NodeDetailProps {
  node: NodeInfo;
  onClose: () => void;
  onCommand: ((cmd: object) => void) | undefined;
}

export function NodeDetail({ node, onClose, onCommand }: NodeDetailProps) {
  const gpu = node.hardware?.gpus?.[0];
  return (
    <div className="fixed inset-0 z-50 flex" onClick={onClose}>
      <div className="absolute inset-0 bg-black/60 backdrop-blur-sm" onClick={(e) => e.stopPropagation()} />
      <div className="relative w-full max-w-2xl h-full flex flex-col bg-surface border-t border-border shadow-2xl">
        <div className="px-6 py-4 border-b border-border flex items-center justify-between">
          <div>
            <h2 className="text-lg font-bold">{node.name}</h2>
            <p className="text-xs text-muted">{node.id}</p>
          </div>
          <button onClick={onClose} className="text-muted hover:text-white">
            <X className="w-5 h-5" />
          </button>
        </div>
        <div className="flex-1 overflow-y-auto p-6 space-y-6">
          <div className="grid grid-cols-1 md:grid-cols-2 gap-6">
            <div>
              <h3 className="text-xs uppercase tracking-wider text-muted mb-3">identity</h3>
              <div className="space-y-2">
                <Row label="OS / arch">{`${node.os} / ${node.arch}`}</Row>
                <Row label="Trust">{node.trust}</Row>
                <Row label="Health">{Math.round(node.healthScore * 100)}%</Row>
                <Row label="Online">{node.online ? "yes" : "no"}</Row>
              </div>
            </div>
            <div>
              <h3 className="text-xs uppercase tracking-wider text-muted mb-3">hardware</h3>
              <div className="space-y-2">
                {gpu ? (
                  <>
                    <Row label="GPU">{gpu.name ?? "unknown"}</Row>
                    <Row label="Vendor">{gpu.vendor}</Row>
                    <Row label="VRAM">{(gpu.vramUsedBytes ?? 0) / 1024 / 1024 / 1024} GB / {(gpu.vramTotalBytes ?? 0) / 1024 / 1024 / 1024} GB</Row>
                    <Row label="Utilization">{gpu.utilizationPercent ?? "–"}%</Row>
                    <Row label="Temperature">{gpu.temperatureC ?? "–"} °C</Row>
                  </>
                ) : (
                  <span className="text-muted text-sm">no GPU telemetry</span>
                )}
                <Row label="CPU">{node.hardware?.cpuUtilizationPercent ?? "–"}%</Row>
                <Row label="RAM">{node.hardware?.ramUsedBytes != null ? (node.hardware.ramUsedBytes / 1024 / 1024 / 1024).toFixed(1) + " GB" : "–"}</Row>
              </div>
            </div>
          </div>

          <div className="bg-charcoal rounded-lg p-4 border border-border">
            <h3 className="text-xs uppercase tracking-wider text-muted mb-3">model</h3>
            <div className="space-y-3">
              <Row label="Loaded model">{node.model ?? "none"}</Row>
              <Row label="State">{node.loadState}</Row>
              <Row label="Queue depth">{node.queueDepth}</Row>
              <Row label="Tokens/sec">{node.tokensPerSec.toFixed(1)}</Row>
              <Row label="Link">{node.link?.class ?? "–"} · {node.link?.bandwidthMbps != null ? Math.round(node.link.bandwidthMbps) + " Mbps" : "–"} · {node.link?.latencyMs != null ? Math.round(node.link.latencyMs) + " ms" : "–"}</Row>
            </div>
          </div>

          <div className="grid grid-cols-2 gap-3">
            <button
              onClick={() => onCommand?.({ type: "prewarm", nodeId: node.id, model: "llama-3.1-8b" })}
              className="px-3 py-2 border border-copper text-copper text-xs rounded hover:bg-copper/10 transition"
            >
              <Play className="w-3 h-3 mr-1" /> pre-warm model
            </button>
            <button
              onClick={() => onCommand?.({ type: "refresh", nodeId: node.id })}
              className="px-3 py-2 border border-border text-xs rounded hover:bg-charcoal transition"
            >
              <RefreshCw className="w-3 h-3 mr-1" /> refresh
            </button>
            <button
              onClick={() => onCommand?.({ type: "exclude", nodeId: node.id, excluded: true })}
              className="px-3 py-2 border border-ef4444 text-ef4444 text-xs rounded hover:bg-ef4444/10 transition"
            >
              <StopCircle className="w-3 h-3 mr-1" /> exclude node
            </button>
            <button
              onClick={() => onCommand?.({ type: "revoke", nodeId: node.id })}
              className="px-3 py-2 border border-border text-xs rounded hover:bg-charcoal transition"
            >
              <Trash2 className="w-3 h-3 mr-1" /> revoke trust
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}

function Row({ label, children }: { label: string; children: React.ReactNode }) {
  return (
    <div className="flex justify-between">
      <span className="text-xs text-muted">{label}</span>
      <span className="text-xs font-mono">{children}</span>
    </div>
  );
}
