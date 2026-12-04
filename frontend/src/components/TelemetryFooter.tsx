import type { ResponseTelemetry } from "../lib/api";

interface TelemetryFooterProps {
  telemetry: ResponseTelemetry | null | undefined;
}

function formatMs(ms: number | null | undefined): string | null {
  if (ms == null || Number.isNaN(ms)) return null;
  return ms >= 1000 ? `${(ms / 1000).toFixed(2)}s` : `${Math.round(ms)}ms`;
}

export function TelemetryFooter({ telemetry }: TelemetryFooterProps) {
  if (!telemetry) return null;

  const nodeLabel = telemetry.nodeName
    ? telemetry.nodeName
    : telemetry.nodeId
      ? telemetry.nodeId.slice(0, 12)
      : null;
  const totalText = formatMs(telemetry.totalDurationMs);
  const ttftText = formatMs(telemetry.ttftMs);
  const toolText = formatMs(telemetry.toolDurationMs && telemetry.toolDurationMs > 0 ? telemetry.toolDurationMs : null);

  const items: string[] = [];
  if (telemetry.scope === "swarm") {
    items.push(
      telemetry.agentCount != null && telemetry.agentCount > 0
        ? `swarm (${telemetry.agentCount} agents)`
        : "swarm",
    );
  } else if (telemetry.scope === "agent") {
    items.push("agent");
  } else {
    items.push("direct");
  }

  if (nodeLabel) items.push(`node ${nodeLabel}`);
  if (telemetry.model) items.push(telemetry.model);
  if (telemetry.tokensGenerated != null) items.push(`${telemetry.tokensGenerated} tok`);
  if (telemetry.tokensPerSec != null && Number.isFinite(telemetry.tokensPerSec)) {
    items.push(`${telemetry.tokensPerSec.toFixed(1)} tok/s`);
  }
  if (ttftText) items.push(`TTFT ${ttftText}`);
  if (totalText) items.push(`total ${totalText}`);
  if (toolText) items.push(`tools ${toolText}`);

  if (items.length <= 1 && !telemetry.model && !totalText) return null;

  return (
    <div className="mt-1.5 pt-1.5 border-t border-border/50 flex flex-wrap items-center gap-x-2 gap-y-0.5 text-[10px] font-mono text-muted">
      {items.map((part, idx) => (
        <span key={`${part}-${idx}`} className={idx === 0 ? "text-accent/90" : ""}>
          {idx > 0 ? `· ${part}` : part}
        </span>
      ))}
    </div>
  );
}
