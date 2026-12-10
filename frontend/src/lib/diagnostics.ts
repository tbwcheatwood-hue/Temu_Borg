// Swarm diagnosis: deterministic backend report plus a shared run store.
// The backend performs all checks; this module never invents a measurement.
import { useSyncExternalStore } from "react";
import { ApiError, request } from "./api";

export type StepStatus = "passed" | "failed" | "unknown" | "not_checked";

export interface DiagnoseRouteStep {
  id: string;
  label: string;
  status: StepStatus;
  detail: string;
}

export interface DiagnoseLink {
  label: string;
  kind: "node" | "node_settings" | "trace" | "pipeline" | "settings" | "job";
  target: string;
}

export interface DiagnoseFinding {
  id: string;
  title: string;
  severity: "blocker" | "warning" | "info";
  step: string;
  what_checked: string;
  found: string;
  next: string;
  evidence: "measured" | "hypothesis";
  stale: boolean;
  links?: DiagnoseLink[];
}

export interface DiagnoseReport {
  run_id: string;
  checked_at_ms: number;
  target: { node_id?: string; name?: string; job_id?: string | null };
  conclusion: string;
  route: DiagnoseRouteStep[];
  findings: DiagnoseFinding[];
  facts: Record<string, unknown>;
  partial: boolean;
  cancelled: boolean;
  failed_checks: string[];
}

export interface DiagnoseTarget {
  nodeId?: string;
  nodeName?: string;
  jobId?: string;
  traceId?: string;
  model?: string;
  stage?: string;
}

interface State {
  runs: DiagnoseReport[];
  selected: string | null;
  busy: boolean;
  error: string;
  target: DiagnoseTarget | null;
  cancelled: boolean;
}

const EMPTY: State = { runs: [], selected: null, busy: false, error: "", target: null, cancelled: false };
const RUNS_KEY = "lm-swarm.diagnostics.runs.v1";

function loadState(): State {
  if (typeof sessionStorage === "undefined") return EMPTY;
  try {
    const raw = sessionStorage.getItem(RUNS_KEY);
    if (!raw) return EMPTY;
    const saved = JSON.parse(raw) as { runs?: DiagnoseReport[]; selected?: string | null };
    const runs = Array.isArray(saved.runs) ? saved.runs.slice(0, 20) : [];
    return { ...EMPTY, runs, selected: saved.selected ?? runs[0]?.run_id ?? null };
  } catch {
    return EMPTY;
  }
}

let state: State = loadState();
let generation = 0;
const listeners = new Set<() => void>();

function emit(next: State) {
  state = next;
  try {
    if (typeof sessionStorage !== "undefined") {
      sessionStorage.setItem(RUNS_KEY, JSON.stringify({ runs: next.runs, selected: next.selected }));
    }
  } catch {
    // storage may be unavailable; the in-memory run still works
  }
  for (const listener of listeners) listener();
}

export function diagnoseState(): State {
  return state;
}

export function subscribeDiagnose(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

export function useDiagnostics(): State {
  return useSyncExternalStore(subscribeDiagnose, diagnoseState, () => EMPTY);
}

export function selectDiagnosis(runId: string | null) {
  emit({ ...state, selected: runId });
}

export function cancelDiagnosis() {
  generation += 1;
  emit({ ...state, busy: false, error: "", cancelled: true });
}

export async function runDiagnosis(target: DiagnoseTarget): Promise<DiagnoseReport | null> {
  const ticket = ++generation;
  emit({ ...state, busy: true, error: "", target, cancelled: false });
  try {
    const body = await (
      await request(
        "/api/diagnose",
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            node_id: target.nodeId,
            job_id: target.jobId,
            trace_id: target.traceId,
            model: target.model,
            stage: target.stage,
          }),
        },
        "admin",
      )
    ).json();
    const report = body as DiagnoseReport;
    if (ticket !== generation) return null;
    emit({
      runs: [report, ...state.runs.filter((r) => r.run_id !== report.run_id)].slice(0, 20),
      selected: report.run_id,
      busy: false,
      error: "",
      target,
      cancelled: false,
    });
    return report;
  } catch (error) {
    if (ticket !== generation) return null;
    const message =
      error instanceof ApiError && error.status === 401
        ? "Admin key required to run checks."
        : error instanceof Error
          ? error.message
          : String(error);
    emit({ ...state, busy: false, error: message, cancelled: false });
    return null;
  }
}

export function retryDiagnosis(): Promise<DiagnoseReport | null> {
  if (!state.target) return Promise.resolve(null);
  return runDiagnosis(state.target);
}

export function selectedReport(s: State = state): DiagnoseReport | null {
  return s.runs.find((run) => run.run_id === s.selected) ?? s.runs[0] ?? null;
}

export {
  statusLabel,
  statusTone,
  redactFacts,
  copyText,
  diagnosisMarkdown,
  resolveDiagnoseNode,
  isDiagnosticPrompt,
  diagnosticTargetName,
} from "./diagnoseHelpers";
