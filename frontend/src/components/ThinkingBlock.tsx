import { useEffect, useState } from "react";

interface ThinkingBlockProps {
  content: string;
  closed: boolean;
  streaming?: boolean;
  durationMs?: number;
  startedAt?: number;
}

function formatSeconds(ms: number): string {
  const secs = Math.max(0, ms) / 1000;
  return `${secs.toFixed(1)}s`;
}

export function ThinkingBlock({
  content,
  closed,
  streaming = false,
  durationMs,
  startedAt,
}: ThinkingBlockProps) {
  const isActivelyThinking = streaming && !closed;
  const [expanded, setExpanded] = useState<boolean>(isActivelyThinking);
  const [liveElapsedMs, setLiveElapsedMs] = useState<number>(() =>
    startedAt != null ? Math.max(0, Date.now() - startedAt) : 0,
  );

  // Collapse by default once thinking finishes; keep open while actively streaming.
  useEffect(() => {
    if (isActivelyThinking) {
      setExpanded(true);
    } else if (closed) {
      setExpanded(false);
    }
  }, [isActivelyThinking, closed]);

  useEffect(() => {
    if (!isActivelyThinking || startedAt == null) return;
    setLiveElapsedMs(Math.max(0, Date.now() - startedAt));
    const timer = window.setInterval(() => {
      setLiveElapsedMs(Math.max(0, Date.now() - startedAt));
    }, 100);
    return () => window.clearInterval(timer);
  }, [isActivelyThinking, startedAt]);

  const trimmed = content.trim();
  if (!trimmed && !isActivelyThinking) return null;

  const label = isActivelyThinking
    ? startedAt != null
      ? `Thinking… ${formatSeconds(liveElapsedMs)}`
      : "Thinking…"
    : durationMs != null && durationMs >= 0
      ? `Thought for ${formatSeconds(durationMs)}`
      : "Reasoning";

  return (
    <div className="my-1.5 rounded border border-border bg-raised/50 text-xs overflow-hidden">
      <button
        type="button"
        onClick={() => setExpanded((v) => !v)}
        aria-expanded={expanded}
        className="w-full flex items-center gap-2 px-2.5 py-1.5 text-left text-[11px] text-muted hover:text-foreground hover:bg-raised/80 transition-colors"
      >
        <span className={`inline-block text-[10px] transition-transform ${expanded ? "rotate-90" : ""}`}>
          ▸
        </span>
        {isActivelyThinking && (
          <span className="inline-block h-1.5 w-1.5 rounded-full bg-accent animate-pulse" />
        )}
        <span className="font-medium text-muted">{label}</span>
        {!expanded && trimmed && (
          <span className="ml-auto truncate max-w-[12rem] text-[10px] opacity-60">
            {trimmed.split("\n")[0]}
          </span>
        )}
      </button>
      {expanded && (
        <div className="border-t border-border px-2.5 py-2 text-[11px] leading-relaxed text-muted whitespace-pre-wrap font-mono max-h-60 overflow-y-auto bg-bg/40">
          {trimmed || "…"}
        </div>
      )}
    </div>
  );
}
