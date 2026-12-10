// End-to-end W3C trace waterfall. One Gantt row per stored span, indented by
// parent depth, fed by GET /api/traces/:trace_id.
import { useEffect, useMemo, useRef, useState } from "react";
import { getTrace, type TraceSpan } from "../lib/api";
import { useCommandPalette, useWorkspace } from "../lib/store";
import { formatSpanMs, traceStatusTone, waterfallRows } from "../lib/topologyHelpers";

const TONE_CLASS: Record<string, string> = {
  ok: "border-success/60 text-success",
  warn: "border-warning/60 text-warning",
  error: "border-destructive/60 text-destructive",
  muted: "border-border text-muted",
};

const BAR_COLOR: Record<string, string> = {
  ok: "rgb(var(--accent-rgb))",
  warn: "rgb(var(--warning-rgb))",
  error: "rgb(var(--destructive-rgb))",
  muted: "rgb(var(--muted-rgb))",
};

function shortId(id: string | null | undefined): string {
  if (!id) return "—";
  return id.length > 12 ? `${id.slice(0, 12)}…` : id;
}

function spanTooltip(span: TraceSpan): string {
  const lines = [
    `${span.name} · ${formatSpanMs(span.duration_ms)}`,
    `span ${span.span_id}`,
  ];
  if (span.parent_span_id) lines.push(`parent ${span.parent_span_id}`);
  if (span.node_id) lines.push(`node ${span.node_id}`);
  if (span.caller_identity) lines.push(`caller ${span.caller_identity}`);
  if (span.attributes != null) {
    try {
      lines.push(JSON.stringify(span.attributes));
    } catch {
      // unprintable attributes are skipped, the rest of the tooltip stays useful
    }
  }
  return lines.join("\n");
}

export function TraceWaterfallDrawer() {
  const { traceDrawer, closeTrace, pushToast } = useWorkspace();
  const { commandPaletteOpen } = useCommandPalette();
  const { open, traceId } = traceDrawer;

  const [spans, setSpans] = useState<TraceSpan[]>([]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState("");
  const containerRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!open || !traceId) return;
    let active = true;
    setLoading(true);
    setError("");
    getTrace(traceId)
      .then((res) => {
        if (!active) return;
        setSpans(res.spans ?? []);
      })
      .catch((e: unknown) => {
        if (!active) return;
        const message = e instanceof Error ? e.message : String(e);
        setError(message);
        setSpans([]);
        pushToast({ tone: "danger", title: "Trace load failed", detail: message });
      })
      .finally(() => {
        if (active) setLoading(false);
      });
    return () => {
      active = false;
    };
  }, [open, traceId, pushToast]);

  useEffect(() => {
    if (!open || commandPaletteOpen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        closeTrace();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [open, commandPaletteOpen, closeTrace]);

  const rows = useMemo(() => waterfallRows(spans), [spans]);
  const totalMs = useMemo(
    () =>
      spans.reduce(
        (max, span) => Math.max(max, (span.start_ms || 0) + (span.duration_ms || 0)),
        0,
      ),
    [spans],
  );
  const root = spans.find((span) => !span.parent_span_id) ?? spans[0] ?? null;

  if (!open) return null;

  const tone = traceStatusTone(root?.status);

  return (
    <aside
      ref={containerRef}
      className="absolute top-12 right-3 z-30 w-[30rem] max-w-[calc(100%-1.5rem)] max-h-[calc(100%-4rem)] flex flex-col rounded-lg border border-border-strong bg-panel/95 backdrop-blur shadow-2xl text-xs"
      aria-label="Trace waterfall"
    >
      <div className="flex items-start justify-between gap-2 px-3 py-2 border-b border-border">
        <div className="min-w-0">
          <div className="flex items-center gap-1.5">
            <span className="font-semibold text-foreground">Trace Waterfall</span>
            <span className={`pill px-1.5 py-0 text-[9px] ${TONE_CLASS[tone]}`}>
              {root?.status ?? "unknown"}
            </span>
          </div>
          <div className="text-[10px] text-muted metric-num truncate">
            {shortId(traceId)} · {root?.name ?? "trace"} · {formatSpanMs(totalMs)} ·{" "}
            {spans.length} span{spans.length === 1 ? "" : "s"}
          </div>
        </div>
        <button
          type="button"
          onClick={closeTrace}
          className="btn px-1.5 py-0.5 text-[10px] text-muted hover:text-foreground"
          aria-label="Close trace waterfall"
          title="Close (Esc)"
        >
          ×
        </button>
      </div>

      <div className="flex-1 min-h-0 overflow-y-auto px-2 py-2">
        {loading && <p className="px-1 py-2 text-[10px] text-muted">Loading spans…</p>}
        {!loading && error && (
          <p className="px-1 py-2 text-[10px] text-destructive break-words">{error}</p>
        )}
        {!loading && !error && rows.length === 0 && (
          <p className="px-1 py-2 text-[10px] text-muted">
            No spans were stored for this trace. Slow requests keep their spans for 24 hours.
          </p>
        )}
        {!loading && !error && rows.length > 0 && (
          <ul className="space-y-1">
            {rows.map(({ span, leftPercent, widthPercent, depth }) => {
              const spanTone = traceStatusTone(span.status);
              return (
                <li
                  key={span.span_id}
                  className="rounded border border-border/60 bg-recessed/50 px-1.5 py-1"
                  title={spanTooltip(span)}
                >
                  <div className="flex items-center justify-between gap-2 text-[10px] metric-num">
                    <span
                      className="truncate text-foreground"
                      style={{ paddingLeft: `${Math.min(depth, 12) * 8}px` }}
                    >
                      {depth > 0 ? "└ " : ""}
                      {span.name}
                    </span>
                    <span className="shrink-0 text-muted">
                      {formatSpanMs(span.duration_ms)}
                      {span.node_id ? ` · ${span.node_id.slice(0, 8)}` : ""}
                    </span>
                  </div>
                  <div className="mt-0.5 relative h-1.5 w-full rounded bg-panel/80 overflow-hidden">
                    <span
                      className="absolute top-0 bottom-0 rounded"
                      style={{
                        left: `${leftPercent}%`,
                        width: `${widthPercent}%`,
                        background: BAR_COLOR[spanTone],
                      }}
                    />
                  </div>
                </li>
              );
            })}
          </ul>
        )}
      </div>

      <div className="px-3 py-1.5 border-t border-border text-[10px] text-muted flex items-center justify-between">
        <span>Alt+T toggles this drawer</span>
        <span className="metric-num">{shortId(root?.node_id)}</span>
      </div>
    </aside>
  );
}
