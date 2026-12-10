// Pure formatting helpers for diagnosis reports. No browser or network imports,
// so `npm test` can check them with plain Node.
import type { DiagnoseReport, StepStatus } from "./diagnostics";

export function statusLabel(status: StepStatus): string {
  switch (status) {
    case "passed":
      return "Passed";
    case "failed":
      return "Failed";
    case "unknown":
      return "Unknown";
    default:
      return "Not checked";
  }
}

export function statusTone(status: StepStatus): "ok" | "bad" | "warn" | "muted" {
  if (status === "passed") return "ok";
  if (status === "failed") return "bad";
  if (status === "unknown") return "warn";
  return "muted";
}

/** Remove credential-shaped fields before anything is copied or shared. */
export function redactFacts(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(redactFacts);
  if (!value || typeof value !== "object") return value;
  const out: Record<string, unknown> = {};
  for (const [key, item] of Object.entries(value as Record<string, unknown>)) {
    if (/key|token|secret|password|auth|cookie/i.test(key)) continue;
    out[key] = redactFacts(item);
  }
  return out;
}

/** Remove credential-shaped values from free-form text. */
export function redactText(text: string): string {
  let out = text;
  const markers = ["api_key=", "apikey=", "api-key=", "access_token=", "token=", "secret=", "password=", "passwd=", "authorization="];
  for (const marker of markers) {
    let from = 0;
    for (;;) {
      const at = out.toLowerCase().indexOf(marker, from);
      if (at < 0) break;
      let stop = at + marker.length;
      while (stop < out.length && !",; &".includes(out[stop]) && out[stop] !== "\n" && out[stop] !== "\t") stop += 1;
      out = out.slice(0, at + marker.length) + "[redacted]" + out.slice(stop);
      from = at + marker.length + 10;
    }
  }
  for (const prefix of ["Bearer ", "bearer "]) {
    let from = 0;
    for (;;) {
      const at = out.indexOf(prefix, from);
      if (at < 0) break;
      let stop = at + prefix.length;
      while (stop < out.length && !",; ".includes(out[stop]) && out[stop] !== "\n" && out[stop] !== "\t") stop += 1;
      out = out.slice(0, at + prefix.length) + "[redacted]" + out.slice(stop);
      from = at + prefix.length + 10;
    }
  }
  let scheme = out.indexOf("://");
  while (scheme >= 0) {
    const start = scheme + 3;
    const at = out.indexOf("@", start);
    const slash = out.indexOf("/", start);
    if (at > start && (slash < 0 || at < slash) && !out.slice(start, at).includes(" ")) {
      out = out.slice(0, start) + "[redacted]" + out.slice(at);
    }
    scheme = out.indexOf("://", start);
  }
  return out;
}

export function copyText(report: DiagnoseReport): string {
  const lines = [
    `Diagnosis ${report.run_id}`,
    `Target: ${report.target.name ?? report.target.node_id ?? "node"}${
      report.target.job_id ? ` · job ${report.target.job_id}` : ""
    }`,
    `Checked: ${new Date(report.checked_at_ms).toISOString()}`,
    `Conclusion: ${report.conclusion}`,
    "",
    "Route:",
    ...report.route.map((step) => `- ${step.label}: ${statusLabel(step.status)} — ${redactText(step.detail)}`),
    "",
    "Findings:",
    ...report.findings.flatMap((f) => [
      `- [${f.severity}] ${redactText(f.title)} (${f.evidence}${f.stale ? ", stale" : ""})`,
      `  Checked: ${redactText(f.what_checked)}`,
      `  Found: ${redactText(f.found)}`,
      `  Next: ${redactText(f.next)}`,
    ]),
    "",
    "Facts:",
    JSON.stringify(redactFacts(report.facts), null, 2),
  ];
  return lines.join("\n");
}

/** Conversational explanation for Chat Output. Evidence stays in Triage. */
export function diagnosisMarkdown(report: DiagnoseReport): string {
  const route = report.route
    .map((step) => `${step.label}: ${statusLabel(step.status)}`)
    .join(" → ");
  const firstBlocker = report.findings.find((f) => f.severity === "blocker");
  const firstWarning = report.findings.find((f) => f.severity === "warning");
  const parts = [`**${report.target.name ?? "This node"}** — ${report.conclusion}`];
  parts.push(`**Route:** ${route}.`);
  if (firstBlocker) {
    parts.push(`**What to do next:** ${firstBlocker.next}`);
  } else if (firstWarning) {
    parts.push(`**Note:** ${firstWarning.found}`);
  }
  if (report.partial) {
    parts.push(
      `Some checks could not run (${report.failed_checks.join(", ")}). Unknown is not the same as healthy.`,
    );
  }
  parts.push("The measured facts and every check are in the Triage tab.");
  return parts.join("\n\n");
}

/** Pick the most specific node from current IDE state without guessing. */
export function resolveDiagnoseNode(input: {
  explicitId?: string | null;
  focusedId?: string | null;
  selfId?: string | null;
}): { nodeId: string; ambiguous: boolean } {
  if (input.explicitId) return { nodeId: input.explicitId, ambiguous: false };
  if (input.focusedId) return { nodeId: input.focusedId, ambiguous: false };
  return { nodeId: input.selfId ?? "", ambiguous: false };
}

/**
 * Does this prompt ask for an explanation of current app state? Only explicit
 * diagnostic phrasings match; a general "why is Rust safe?" stays in chat.
 */
export function isDiagnosticPrompt(text: string): boolean {
  const clean = text.trim().toLowerCase();
  if (!clean) return false;
  if (/\b(diagnose|diagnosis|triage)\b/.test(clean)) return true;
  const why = /\bwhy\b/.test(clean);
  const state =
    /\b(not taking|isn'?t taking|refus(e|ed|al)|unreachable|not reach|can'?t reach|stop(ped)?|failed|failing|waiting for approval|not eligible|no jobs?)\b/.test(
      clean,
    );
  const target = /\b(node|worker|coordinator|pipeline|job|rig|peer|model|backend|gateway|swarm)\b/.test(clean);
  return why && (state || target);
}

/** Short target name from a free-form prompt ("Why is Rig 2 not taking jobs?"). */
export function diagnosticTargetName(text: string): string | undefined {
  const match = text.match(/\b(?:is|on|for|from)\s+([A-Z][\w .-]{1,40}?)\s+(?:not|refusing|unreachable|down|taking|eligible|stopped)/);
  return match?.[1]?.trim();
}
