import { useEffect, useState } from "react";
import type { ToolCardItem } from "../lib/api";

interface ToolCardProps {
  item: ToolCardItem;
  onResolveApproval?: (approvalId: string, approved: boolean) => Promise<void>;
}

function stateBadgeClass(state: ToolCardItem["state"]): string {
  switch (state) {
    case "completed":
    case "approved":
      return "border-emerald-500/40 text-emerald-300 bg-emerald-500/10";
    case "approval_required":
      return "border-amber-400/60 text-amber-200 bg-amber-500/15";
    case "denied":
    case "timed_out":
    case "error":
      return "border-red-500/40 text-red-300 bg-red-500/10";
    case "running":
    case "assembling":
      return "border-accent/50 text-accent bg-accent/10";
    default:
      return "border-border text-muted";
  }
}

function stateLabel(state: ToolCardItem["state"]): string {
  switch (state) {
    case "approval_required":
      return "approval required";
    case "timed_out":
      return "timed out";
    default:
      return state;
  }
}

function formatDuration(ms: number | undefined): string | null {
  if (ms == null || Number.isNaN(ms)) return null;
  return ms >= 1000 ? `${(ms / 1000).toFixed(2)}s` : `${Math.round(ms)}ms`;
}

export function ToolCard({ item, onResolveApproval }: ToolCardProps) {
  const needsApproval = item.state === "approval_required" && Boolean(item.approvalId);
  const [expanded, setExpanded] = useState(needsApproval);
  const [submitting, setSubmitting] = useState(false);
  const [decisionError, setDecisionError] = useState("");
  const [remainingSecs, setRemainingSecs] = useState<number | null>(() =>
    item.expiresAtMs ? Math.max(0, Math.ceil((item.expiresAtMs - Date.now()) / 1000)) : null,
  );

  useEffect(() => {
    if (needsApproval) {
      setExpanded(true);
    }
  }, [needsApproval]);

  useEffect(() => {
    if (!needsApproval || !item.expiresAtMs) {
      setRemainingSecs(null);
      return;
    }
    const update = () => {
      const left = Math.max(0, Math.ceil((item.expiresAtMs! - Date.now()) / 1000));
      setRemainingSecs(left);
    };
    update();
    const timer = window.setInterval(update, 1000);
    return () => window.clearInterval(timer);
  }, [needsApproval, item.expiresAtMs]);

  const handleDecision = async (approved: boolean) => {
    if (!item.approvalId || !onResolveApproval || submitting) return;
    setSubmitting(true);
    setDecisionError("");
    try {
      await onResolveApproval(item.approvalId, approved);
    } catch (e) {
      setDecisionError(e instanceof Error ? e.message : String(e));
    } finally {
      setSubmitting(false);
    }
  };

  const durationText = formatDuration(item.durationMs);
  const argsFormatted =
    item.arguments !== undefined
      ? JSON.stringify(item.arguments, null, 2)
      : item.argumentsPreview || "";

  return (
    <div className="rounded-md border border-border bg-raised/40 text-xs overflow-hidden">
      <div className="flex flex-wrap items-center gap-1.5 px-2.5 py-1.5">
        <button
          type="button"
          onClick={() => setExpanded((v) => !v)}
          aria-expanded={expanded}
          className="inline-flex items-center gap-1.5 text-left min-w-0 flex-1"
        >
          <span className={`text-[10px] text-muted transition-transform ${expanded ? "rotate-90" : ""}`}>
            ▸
          </span>
          <span className="font-mono text-[11px] text-foreground truncate">{item.name}</span>
          <span className={`pill px-1.5 py-0 text-[10px] shrink-0 ${stateBadgeClass(item.state)}`}>
            {stateLabel(item.state)}
          </span>
          {item.permissionTier && item.permissionTier !== "read_only" && (
            <span className="pill px-1.5 py-0 text-[10px] text-muted shrink-0">
              {item.permissionTier}
            </span>
          )}
          {durationText && (
            <span className="ml-auto text-[10px] text-muted font-mono shrink-0">{durationText}</span>
          )}
        </button>
      </div>

      {needsApproval && onResolveApproval && (
        <div className="px-2.5 py-2 border-t border-amber-500/30 bg-amber-500/10 flex flex-wrap items-center gap-2 text-[11px]">
          <span className="text-amber-200 flex-1 min-w-[10rem]">
            {item.reason || `Approve execution of ${item.name}?`}
            {remainingSecs !== null ? ` (${remainingSecs}s)` : ""}
          </span>
          <div className="flex items-center gap-1.5 shrink-0">
            <button
              type="button"
              disabled={submitting || remainingSecs === 0}
              onClick={() => void handleDecision(true)}
              className="btn btn-primary px-2.5 py-0.5 text-[11px]"
            >
              {submitting ? "Sending…" : "Approve"}
            </button>
            <button
              type="button"
              disabled={submitting || remainingSecs === 0}
              onClick={() => void handleDecision(false)}
              className="btn px-2.5 py-0.5 text-[11px] border-red-500/40 text-red-300 hover:bg-red-500/10"
            >
              Deny
            </button>
          </div>
          {decisionError && (
            <div className="w-full text-[10px] text-red-300">{decisionError}</div>
          )}
        </div>
      )}

      {expanded && (
        <div className="border-t border-border/70 px-2.5 py-2 space-y-2 text-[11px] bg-bg/40">
          {item.approvalState && item.approvalState !== "not_required" && (
            <div className="text-[10px] text-muted">
              approval: <span className="text-foreground">{item.approvalState}</span>
            </div>
          )}
          {argsFormatted && (
            <div>
              <div className="text-[10px] uppercase tracking-wider text-muted mb-0.5">Arguments</div>
              <pre className="rounded border border-border/60 bg-bg/60 p-1.5 overflow-x-auto font-mono text-[10px] text-foreground/90 whitespace-pre-wrap">
                {argsFormatted}
              </pre>
            </div>
          )}
          {item.stdout && (
            <div>
              <div className="text-[10px] uppercase tracking-wider text-muted mb-0.5">stdout</div>
              <pre className="rounded border border-border/60 bg-bg/60 p-1.5 overflow-auto max-h-40 font-mono text-[10px] text-emerald-200/90 whitespace-pre-wrap">
                {item.stdout}
              </pre>
            </div>
          )}
          {item.stderr && (
            <div>
              <div className="text-[10px] uppercase tracking-wider text-red-300 mb-0.5">stderr</div>
              <pre className="rounded border border-red-500/30 bg-red-500/5 p-1.5 overflow-auto max-h-40 font-mono text-[10px] text-red-300 whitespace-pre-wrap">
                {item.stderr}
              </pre>
            </div>
          )}
          {item.output && !item.stdout && !item.stderr && (
            <div>
              <div className="text-[10px] uppercase tracking-wider text-muted mb-0.5">Result</div>
              <pre className="rounded border border-border/60 bg-bg/60 p-1.5 overflow-auto max-h-40 font-mono text-[10px] text-foreground/90 whitespace-pre-wrap">
                {item.output}
              </pre>
            </div>
          )}
          {item.error && item.error !== item.stderr && (
            <div className="text-[10px] text-red-300 break-words">error: {item.error}</div>
          )}
        </div>
      )}
    </div>
  );
}
