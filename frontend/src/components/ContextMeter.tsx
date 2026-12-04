import { useState } from "react";
import type { ContextBudgetResponse } from "../lib/api";

interface ContextMeterProps {
  historyTokens: number;
  attachmentTokens: number;
  draftTokens: number;
  modelLimit: number | null;
  budget: ContextBudgetResponse | null;
  compactedCount: number;
  messageCount: number;
  compacting: boolean;
  disabled: boolean;
  onCompact: () => Promise<void>;
}

function formatTok(n: number): string {
  if (n >= 1000) return `${(n / 1000).toFixed(1)}k`;
  return String(n);
}

function formatGib(bytes: number | null | undefined): string {
  if (bytes == null) return "—";
  return `${(bytes / 1024 ** 3).toFixed(1)} GiB`;
}

export function ContextMeter({
  historyTokens,
  attachmentTokens,
  draftTokens,
  modelLimit,
  budget,
  compactedCount,
  messageCount,
  compacting,
  disabled,
  onCompact,
}: ContextMeterProps) {
  const [expanded, setExpanded] = useState(false);
  const [compactErr, setCompactErr] = useState("");

  const totalEst = historyTokens + attachmentTokens + draftTokens;
  const effectiveLimit = modelLimit ?? budget?.model_context_limit ?? null;
  const adaptiveBudget = budget?.adaptive_context_budget ?? null;
  const displayCeiling =
    effectiveLimit != null && adaptiveBudget != null
      ? Math.min(effectiveLimit, adaptiveBudget)
      : effectiveLimit ?? adaptiveBudget;

  const ratio = displayCeiling && displayCeiling > 0 ? totalEst / displayCeiling : null;
  const remaining = displayCeiling != null ? Math.max(0, displayCeiling - totalEst) : null;

  // Combine token fill pressure with GPU/RAM pressure (conservative for 6 GB GPUs)
  let pressure: "normal" | "warning" | "high" | "critical" = budget?.pressure_level ?? "normal";
  const escalate = (next: "warning" | "high" | "critical") => {
    const rank = { normal: 0, warning: 1, high: 2, critical: 3 };
    if (rank[next] > rank[pressure]) pressure = next;
  };
  if (ratio != null) {
    if (ratio >= 0.92) escalate("critical");
    else if (ratio >= 0.8) escalate("high");
    else if (ratio >= 0.65) escalate("warning");
  }

  const barColor =
    pressure === "critical"
      ? "bg-red-500"
      : pressure === "high"
        ? "bg-orange-400"
        : pressure === "warning"
          ? "bg-amber-400"
          : "bg-accent";

  const badgeClass =
    pressure === "critical"
      ? "text-red-300 border-red-500/40"
      : pressure === "high"
        ? "text-orange-300 border-orange-500/40"
        : pressure === "warning"
          ? "text-amber-300 border-amber-500/40"
          : "text-muted border-border";

  const pct = ratio != null ? Math.min(100, Math.round(ratio * 100)) : 0;
  const canCompact = !disabled && !compacting && messageCount > 6;

  const handleCompact = async () => {
    setCompactErr("");
    try {
      await onCompact();
    } catch (e) {
      setCompactErr(e instanceof Error ? e.message : String(e));
    }
  };

  return (
    <div className="rounded border border-border/80 bg-raised/40 px-2 py-1.5 text-[10px] space-y-1">
      <div className="flex items-center gap-1.5">
        <button
          type="button"
          onClick={() => setExpanded((v) => !v)}
          className="inline-flex items-center gap-1.5 text-left min-w-0 flex-1 hover:text-foreground"
          title="Toggle context window & GPU budget details"
        >
          <span className="font-mono text-foreground">
            ~{formatTok(totalEst)}
            {effectiveLimit != null ? ` / ${formatTok(effectiveLimit)}` : " tok (est.)"}
          </span>
          {remaining != null && (
            <span className="text-muted truncate">{formatTok(remaining)} left</span>
          )}
          {effectiveLimit == null && (
            <span className="text-muted truncate">limit unknown</span>
          )}
          <span className={`pill px-1 py-0 text-[9px] uppercase ${badgeClass}`}>
            {pressure}
          </span>
          {compactedCount > 0 && (
            <span className="pill px-1 py-0 text-[9px] text-accent border-accent/40">
              compacted ({compactedCount})
            </span>
          )}
        </button>

        <button
          type="button"
          onClick={() => void handleCompact()}
          disabled={!canCompact}
          className="btn px-1.5 py-0.5 text-[10px] shrink-0"
          title={
            messageCount <= 6
              ? "Need more than 6 messages before compacting"
              : "Summarize older turns while keeping recent messages"
          }
        >
          {compacting ? "Compacting…" : "Compact"}
        </button>
      </div>

      {displayCeiling != null && (
        <div className="h-1 w-full rounded-full bg-bg overflow-hidden">
          <div className={`h-full transition-all ${barColor}`} style={{ width: `${pct}%` }} />
        </div>
      )}

      {compactErr && <div className="text-[10px] text-red-300 break-words">{compactErr}</div>}

      {expanded && (
        <div className="pt-1 border-t border-border/60 grid grid-cols-2 gap-x-2 gap-y-0.5 text-[10px] text-muted">
          <span>History (est.): ~{historyTokens} tok</span>
          <span>Attachments (est.): ~{attachmentTokens} tok</span>
          <span>Draft (est.): ~{draftTokens} tok</span>
          <span>
            GPU-safe budget:{" "}
            {adaptiveBudget != null ? `~${formatTok(adaptiveBudget)} tok` : "unknown"}
          </span>
          {budget?.vram_total_bytes != null && (
            <span>
              VRAM free: {formatGib(budget.vram_free_bytes)} / {formatGib(budget.vram_total_bytes)}
            </span>
          )}
          {budget?.ram_available_bytes != null && (
            <span>
              RAM free: {formatGib(budget.ram_available_bytes)} / {formatGib(budget.ram_total_bytes)}
            </span>
          )}
          {budget && (
            <span>
              KV/tok: {budget.kv_bytes_per_token}B · active: {Math.max(budget.active_requests, budget.active_workflows)}
            </span>
          )}
          {budget?.note && <span className="col-span-2 text-amber-300">{budget.note}</span>}
        </div>
      )}
    </div>
  );
}
