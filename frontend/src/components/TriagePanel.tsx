// Center-panel diagnosis. Measured facts come from /api/diagnose; this view
// keeps the raw evidence behind expanders and never claims a check passed.
import { useMemo, useState } from "react";
import { useWorkspace } from "../lib/store";
import {
  cancelDiagnosis,
  copyText,
  retryDiagnosis,
  selectedReport,
  statusLabel,
  statusTone,
  useDiagnostics,
  type DiagnoseFinding,
  type DiagnoseReport,
} from "../lib/diagnostics";

function toneClass(tone: "ok" | "bad" | "warn" | "muted"): string {
  if (tone === "ok") return "border-emerald-500/40 text-emerald-300";
  if (tone === "bad") return "border-destructive/50 text-destructive";
  if (tone === "warn") return "border-amber-500/40 text-amber-300";
  return "border-border text-muted";
}

function FindingCard({ finding }: { finding: DiagnoseFinding }) {
  const { focusNodeSettings, openTrace, openPipeline, pushToast } = useWorkspace();
  const [open, setOpen] = useState(finding.severity === "blocker");
  const severityTone =
    finding.severity === "blocker"
      ? "border-destructive/50 bg-destructive/5"
      : finding.severity === "warning"
        ? "border-amber-500/40 bg-amber-500/5"
        : "border-border bg-panel/50";

  const follow = (kind: string, target: string) => {
    if (kind === "node" || kind === "node_settings") {
      focusNodeSettings(target);
      return;
    }
    if (kind === "trace") {
      openTrace(target);
      return;
    }
    if (kind === "pipeline") {
      openPipeline(target);
      return;
    }
    pushToast({ tone: "info", title: "Evidence", detail: target });
  };

  return (
    <article className={`rounded-md border px-3 py-2 ${severityTone}`}>
      <button
        type="button"
        onClick={() => setOpen((v) => !v)}
        aria-expanded={open}
        className="w-full flex items-start gap-2 text-left"
      >
        <span className="text-[10px] text-muted pt-0.5" aria-hidden="true">
          {open ? "▾" : "▸"}
        </span>
        <span className="flex-1 min-w-0">
          <span className="block text-xs font-semibold text-foreground">{finding.title}</span>
          <span className="block text-[10px] text-muted">
            {finding.severity} · {finding.evidence}
            {finding.stale ? " · stale" : ""}
          </span>
        </span>
      </button>
      {open && (
        <dl className="mt-2 space-y-1.5 text-[11px] pl-4">
          <div>
            <dt className="text-muted uppercase tracking-wide text-[9px]">What I checked</dt>
            <dd className="text-foreground">{finding.what_checked}</dd>
          </div>
          <div>
            <dt className="text-muted uppercase tracking-wide text-[9px]">What I found</dt>
            <dd className="text-foreground whitespace-pre-wrap">{finding.found}</dd>
          </div>
          <div>
            <dt className="text-muted uppercase tracking-wide text-[9px]">What to do next</dt>
            <dd className="text-foreground">{finding.next}</dd>
          </div>
          {finding.links && finding.links.length > 0 && (
            <div className="flex flex-wrap gap-1 pt-1">
              {finding.links.map((link) => (
                <button
                  key={`${link.kind}-${link.target}`}
                  type="button"
                  onClick={() => follow(link.kind, link.target)}
                  className="btn px-2 py-0.5 text-[10px] text-muted hover:text-accent"
                >
                  {link.label}
                </button>
              ))}
            </div>
          )}
        </dl>
      )}
    </article>
  );
}

function ReportView({ report, busy }: { report: DiagnoseReport; busy: boolean }) {
  const { pushToast, setCenterTab } = useWorkspace();
  const [copied, setCopied] = useState("");
  const firstBlocker = report.findings.find((f) => f.severity === "blocker");
  const checked = useMemo(() => new Date(report.checked_at_ms).toLocaleTimeString(), [report.checked_at_ms]);

  const copy = async () => {
    try {
      await navigator.clipboard.writeText(copyText(report));
      setCopied("copied");
    } catch {
      setCopied("copy failed");
    }
    window.setTimeout(() => setCopied(""), 2000);
  };

  return (
    <div className="max-w-4xl mx-auto p-4 space-y-3">
      <header className="space-y-1">
        <div className="flex flex-wrap items-center gap-2">
          <h2 className="text-sm font-semibold text-foreground">
            {report.target.name ?? report.target.node_id ?? "Node"}
          </h2>
          {report.target.job_id && (
            <span className="pill px-1.5 py-0 text-[10px]">job {report.target.job_id}</span>
          )}
          {report.partial && (
            <span className="pill px-1.5 py-0 text-[10px] border-amber-500/40 text-amber-300">partial</span>
          )}
          {report.cancelled && (
            <span className="pill px-1.5 py-0 text-[10px] border-border text-muted">cancelled</span>
          )}
          <span className="ml-auto text-[10px] text-muted">Last checked {checked}</span>
        </div>
        <p className="text-xs text-foreground" aria-live="polite">{report.conclusion}</p>
      </header>

      <ol className="flex flex-wrap gap-1.5" aria-label="Diagnostic route">
        {report.route.map((step) => (
          <li
            key={step.id}
            title={step.detail}
            className={`rounded border px-2 py-1 text-[10px] ${toneClass(statusTone(step.status))}`}
          >
            <span className="font-semibold">{step.label}</span>
            <span className="mx-1" aria-hidden="true">·</span>
            <span>{statusLabel(step.status)}</span>
          </li>
        ))}
      </ol>

      {firstBlocker && (
        <div className="rounded-md border border-destructive/50 bg-destructive/10 px-3 py-2">
          <div className="text-[10px] uppercase tracking-wide text-destructive">First confirmed blocker</div>
          <div className="text-xs font-semibold text-foreground">{firstBlocker.title}</div>
          <p className="text-[11px] text-foreground">{firstBlocker.found}</p>
          <p className="text-[11px] text-muted mt-1">{firstBlocker.next}</p>
        </div>
      )}

      <div className="flex flex-wrap gap-1.5">
        <button
          type="button"
          onClick={() => void retryDiagnosis()}
          disabled={busy}
          className="btn px-2 py-0.5 text-[11px]"
        >
          Retry checks
        </button>
        <button type="button" onClick={() => void copy()} className="btn px-2 py-0.5 text-[11px]">
          {copied || "Copy diagnostic summary"}
        </button>
        <button
          type="button"
          onClick={() => setCenterTab({ kind: "chat" })}
          className="btn px-2 py-0.5 text-[11px] text-muted hover:text-foreground"
        >
          Open Chat Output
        </button>
        <span className="ml-auto text-[10px] text-muted">Read-only. No command runs from this tab.</span>
      </div>

      <section className="space-y-2" aria-label="Findings">
        {report.findings.length === 0 && (
          <p className="text-xs text-muted">No findings. The checks that ran found no blocker.</p>
        )}
        {report.findings.map((finding) => (
          <FindingCard key={finding.id} finding={finding} />
        ))}
      </section>

      <details className="rounded border border-border bg-panel/40 px-3 py-2">
        <summary className="text-[11px] text-muted cursor-pointer">Measured facts (redacted)</summary>
        <pre className="mt-2 text-[10px] overflow-x-auto text-foreground">
          {JSON.stringify(
            report.facts,
            (key, value) => (/key|token|secret|password|auth|cookie/i.test(key) ? undefined : value),
            2,
          )}
        </pre>
      </details>

      <button
        type="button"
        onClick={() => pushToast({ tone: "info", title: "Diagnosis is read-only", detail: "Use the node card for repair actions." })}
        className="text-[10px] text-muted underline"
      >
        Why no repair button?
      </button>
    </div>
  );
}

export function TriagePanel() {
  const { runs, busy, error, selected } = useDiagnostics();
  const report = selectedReport({ runs, selected, busy, error, target: null, cancelled: false });

  return (
    <section className="h-full min-h-0 overflow-y-auto bg-canvas" aria-label="Triage">
      <div className="sticky top-0 z-10 border-b border-border bg-elevated/80 px-3 py-2 flex items-center gap-2">
        <h1 className="text-xs font-semibold text-foreground">Triage</h1>
        <span className="text-[10px] text-muted">deterministic checks · read-only</span>
        {busy && (
          <span className="ml-auto flex items-center gap-2 text-[10px] text-accent" aria-live="polite">
            running checks…
            <button type="button" onClick={cancelDiagnosis} className="btn px-2 py-0.5 text-[10px]">
              Cancel
            </button>
          </span>
        )}
      </div>
      {!report ? (
        <div className="max-w-lg mx-auto mt-10 px-4 text-center space-y-2">
          <h2 className="text-sm font-semibold text-foreground">No diagnosis yet</h2>
          <p className="text-xs text-muted">
            Select a node in Topology and choose Diagnose this node, or ask in chat. The checks and their
            measured facts appear here.
          </p>
          {error && <p className="text-xs text-destructive">{error}</p>}
        </div>
      ) : (
        <ReportView report={report} busy={busy} />
      )}
    </section>
  );
}
