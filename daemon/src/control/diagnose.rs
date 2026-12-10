//! Deterministic, read-only swarm diagnosis.
//!
//! The engine in this module consumes facts that the gateway has already
//! gathered from the existing node registry, model registry, VRAM broker,
//! upstream probe, pipeline runs and trace store. It performs no I/O itself,
//! so every rule is testable with controlled fixtures and no model is needed.
//!
//! Every finding carries what was checked and what was found. A hypothesis is
//! marked as such; missing data is `unknown`, never `passed`.

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::OnceLock;

pub const ROUTE_IDS: [&str; 5] = [
    "coordinator",
    "worker_gateway",
    "model_backend",
    "model_loaded",
    "eligible",
];

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct GpuFacts {
    #[serde(default)]
    pub index: u32,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub vram_total_mb: Option<u64>,
    #[serde(default)]
    pub vram_free_mb: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct NodeFacts {
    #[serde(default)]
    pub node_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub is_self: bool,
    /// False when the id is not in the peer registry or local identity.
    #[serde(default)]
    pub known: bool,
    /// `trusted`, `pending`, `revoked` or `unknown`.
    #[serde(default)]
    pub trust: String,
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub connection_state: String,
    /// True when the last heartbeat is older than the freshness window.
    #[serde(default)]
    pub stale_heartbeat: bool,
    #[serde(default)]
    pub heartbeat_age_s: Option<i64>,
    /// A fresh TCP probe result. `None` means no probe was attempted.
    #[serde(default)]
    pub reachable: Option<bool>,
    #[serde(default)]
    pub reachable_detail: Option<String>,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub draining: bool,
    #[serde(default)]
    pub accepting_workloads: bool,
    #[serde(default)]
    pub circuit_open: bool,
    #[serde(default)]
    pub in_flight: usize,
    #[serde(default)]
    pub max_concurrency: Option<usize>,
    #[serde(default)]
    pub loaded_models: Vec<String>,
    #[serde(default)]
    pub available_models: Vec<String>,
    #[serde(default)]
    pub requested_model: Option<String>,
    #[serde(default)]
    pub vram_total_mb: Option<u64>,
    #[serde(default)]
    pub vram_free_mb: Option<u64>,
    #[serde(default)]
    pub gpus: Vec<GpuFacts>,
    /// `online`, `offline` or `unknown` (not probed from here).
    #[serde(default)]
    pub backend_status: String,
    #[serde(default)]
    pub backend_url: Option<String>,
    #[serde(default)]
    pub pipelines_active: usize,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub tailscale_path: Option<String>,
    #[serde(default)]
    pub lan_address: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct JobFacts {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub stage: Option<String>,
    #[serde(default)]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub selected_node: Option<String>,
    #[serde(default)]
    pub trace_id: Option<String>,
    #[serde(default)]
    pub approval_pending: bool,
    #[serde(default)]
    pub approval_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AppFacts {
    #[serde(default = "default_true")]
    pub gateway_ok: bool,
    /// `live`, `stale` or `unknown`.
    #[serde(default)]
    pub telemetry_stream: String,
    /// `synced`, `pending`, `error` or `unknown`.
    #[serde(default)]
    pub memory_sync: String,
    #[serde(default)]
    pub workspace: Option<String>,
}

fn default_true() -> bool {
    true
}

impl Default for AppFacts {
    fn default() -> Self {
        Self {
            gateway_ok: true,
            telemetry_stream: "unknown".into(),
            memory_sync: "unknown".into(),
            workspace: None,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct DiagnoseInput {
    #[serde(default)]
    pub node: NodeFacts,
    #[serde(default)]
    pub job: Option<JobFacts>,
    #[serde(default)]
    pub app: AppFacts,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Passed,
    Failed,
    Unknown,
    NotChecked,
}

#[derive(Debug, Clone, Serialize)]
pub struct RouteStep {
    pub id: String,
    pub label: String,
    pub status: StepStatus,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FindingLink {
    pub label: String,
    /// `node`, `node_settings`, `trace`, `pipeline`, `settings` or `job`.
    pub kind: String,
    pub target: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Finding {
    pub id: String,
    pub title: String,
    /// `blocker`, `warning` or `info`.
    pub severity: String,
    pub step: String,
    pub what_checked: String,
    pub found: String,
    pub next: String,
    /// `measured` or `hypothesis`.
    pub evidence: String,
    pub stale: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<FindingLink>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiagnoseReport {
    pub run_id: String,
    pub checked_at_ms: i64,
    pub target: Value,
    pub conclusion: String,
    pub route: Vec<RouteStep>,
    pub findings: Vec<Finding>,
    pub facts: Value,
    pub partial: bool,
    pub cancelled: bool,
    pub failed_checks: Vec<String>,
}

fn step(id: &str, label: &str, status: StepStatus, detail: impl Into<String>) -> RouteStep {
    RouteStep {
        id: id.into(),
        label: label.into(),
        status,
        detail: detail.into(),
    }
}

fn finding(
    id: &str,
    title: &str,
    severity: &str,
    step_id: &str,
    what_checked: &str,
    found: impl Into<String>,
    next: &str,
) -> Finding {
    Finding {
        id: id.into(),
        title: title.into(),
        severity: severity.into(),
        step: step_id.into(),
        what_checked: what_checked.into(),
        found: found.into(),
        next: next.into(),
        evidence: "measured".into(),
        stale: false,
        links: Vec::new(),
    }
}

fn node_links(node: &NodeFacts) -> Vec<FindingLink> {
    let mut links = vec![
        FindingLink {
            label: "Open node settings".into(),
            kind: "node_settings".into(),
            target: node.node_id.clone(),
        },
        FindingLink {
            label: "Open node card".into(),
            kind: "node".into(),
            target: node.node_id.clone(),
        },
    ];
    if node.node_id.is_empty() {
        links.clear();
    }
    links
}

fn add(model: &mut Finding, extra: FindingLink) {
    model.links.push(extra);
}

/// Build a report from already-gathered facts. Deterministic and side-effect free.
/// Remove credential-shaped values from free-form error text before it enters
/// a report, the clipboard, or a model prompt.
pub fn redact_error_text(text: &str) -> String {
    static SECRET: OnceLock<Regex> = OnceLock::new();
    static BEARER: OnceLock<Regex> = OnceLock::new();
    static USERINFO: OnceLock<Regex> = OnceLock::new();
    let secret = SECRET.get_or_init(|| {
        Regex::new(r"(?i)\b(api[_-]?key|access[_-]?token|token|secret|password|passwd|authorization|bearer)\b\s*[=:]\s*[^\s,;]+").unwrap()
    });
    let bearer = BEARER.get_or_init(|| {
        Regex::new(r"(?i)\bbearer\s+[A-Za-z0-9._~+/=-]+").unwrap()
    });
    let userinfo = USERINFO.get_or_init(|| Regex::new(r"://[^/\s@]+@").unwrap());
    let mut out = secret.replace_all(text, "[redacted]").into_owned();
    out = bearer.replace_all(&out, "Bearer [redacted]").into_owned();
    out = userinfo.replace_all(&out, "://[redacted]@").into_owned();
    if out.chars().count() > 240 {
        out = out.chars().take(240).collect::<String>() + "…";
    }
    out
}

pub fn diagnose(run_id: impl Into<String>, checked_at_ms: i64, input: &DiagnoseInput) -> DiagnoseReport {
    let node = &input.node;
    let mut findings: Vec<Finding> = Vec::new();
    let mut failed_checks: Vec<String> = Vec::new();
    let mut partial = false;

    // -- Coordinator step ---------------------------------------------------
    let coordinator_step;
    if !input.app.gateway_ok {
        partial = true;
        failed_checks.push("gateway".into());
        coordinator_step = step(
            "coordinator",
            "Coordinator",
            StepStatus::Failed,
            "This node's gateway did not answer the diagnosis request.",
        );
        findings.push(finding(
            "gateway_down",
            "Gateway is not responding",
            "blocker",
            "coordinator",
            "Local gateway route",
            "The request reached the handler but the app health check reports a failure.",
            "Check the daemon process and its logs, then retry the checks.",
        ));
    } else if !node.is_self && node.role == "coordinator" && node.draining {
        coordinator_step = step(
            "coordinator",
            "Coordinator",
            StepStatus::Failed,
            "Target node is a draining coordinator.",
        );
    } else {
        coordinator_step = step(
            "coordinator",
            "Coordinator",
            StepStatus::Passed,
            if node.is_self {
                "This node answered the diagnosis request."
            } else {
                "This coordinator answered the diagnosis request."
            },
        );
    }

    // -- Worker gateway / trust / reachability ------------------------------
    let mut gateway_status = StepStatus::Passed;
    let mut gateway_detail: String;

    if !node.known {
        gateway_status = StepStatus::Unknown;
        gateway_detail = "Never discovered.".into();
        let mut f = finding(
            "never_discovered",
            "Worker has never been discovered",
            "blocker",
            "worker_gateway",
            "Peer registry for this node id",
            "No peer record exists. There is no heartbeat, address or trust record to check.",
            "Start the daemon on the worker, then discover it by LAN or Tailscale. Discovery alone does not grant trust.",
        );
        f.links = node_links(node);
        findings.push(f);
    } else if node.trust != "trusted" {
        gateway_status = StepStatus::Failed;
        gateway_detail = match node.trust.as_str() {
            "pending" => "Discovered, but not trusted.".into(),
            "revoked" => "Trust was revoked.".into(),
            _ => "Trust state is unknown.".into(),
        };
        let mut f = finding(
            "not_trusted",
            if node.trust == "pending" {
                "Peer is waiting for approval"
            } else {
                "Peer is not trusted"
            },
            "blocker",
            "worker_gateway",
            "Trust state in the peer registry",
            format!(
                "Peer {} is {:?}. Discovery never implies trust; signed requests are refused until approval.",
                node.name, node.trust
            ),
            "Open Nodes and approve this peer. Only approve a machine you control.",
        );
        f.links = node_links(node);
        findings.push(f);
    } else if node.reachable == Some(false) {
        gateway_status = StepStatus::Failed;
        gateway_detail = "Reachable check failed.".into();
        let detail = node
            .reachable_detail
            .clone()
            .unwrap_or_else(|| "TCP connection did not open within 1.5 s.".into());
        let mut f = finding(
            "unreachable",
            "Worker gateway is unreachable",
            "blocker",
            "worker_gateway",
            "Fresh TCP connection to the worker gateway",
            detail,
            "Check that the daemon runs on the worker and that its advertised address and port are correct.",
        );
        f.links = node_links(node);
        if let Some(last) = &node.last_error {
            f.found
                .push_str(&format!(" Last recorded error: {}", redact_error_text(last)));
        }
        findings.push(f);
    } else if node.reachable.is_none() && (node.stale_heartbeat || !node.online) {
        gateway_status = StepStatus::Unknown;
        gateway_detail = "No fresh check; heartbeat is stale.".into();
        let age = node
            .heartbeat_age_s
            .map(|s| format!("{s} s"))
            .unwrap_or_else(|| "unknown".into());
        let mut f = finding(
            "stale_heartbeat",
            "Worker state is from an old heartbeat",
            "warning",
            "worker_gateway",
            "Last heartbeat and fresh reachability",
            if node.online {
                format!("The last heartbeat was {age} ago. No fresh probe was recorded.")
            } else {
                format!("The peer is marked offline. The last heartbeat was {age} ago.")
            },
            "Run Retry checks to open a fresh connection to the worker gateway.",
        );
        f.evidence = "measured".into();
        f.stale = true;
        f.links = node_links(node);
        findings.push(f);
    } else if node.connection_state != "connected" && !node.is_self {
        gateway_status = StepStatus::Failed;
        gateway_detail = format!("Connection state is {}.", node.connection_state);
        let mut f = finding(
            "not_connected",
            "Worker is not connected",
            "blocker",
            "worker_gateway",
            "Heartbeat connection state",
            format!(
                "The peer registry reports '{}'. Reachability alone does not make the peer connected.",
                node.connection_state
            ),
            "Reconnect the peer from Nodes, or retry after the heartbeat monitor probes it.",
        );
        f.links = node_links(node);
        findings.push(f);
    } else {
        gateway_detail = if node.is_self {
            "This node.".into()
        } else if let Some(path) = &node.tailscale_path {
            format!("Connected over {path}.")
        } else {
            "Connected.".into()
        };
    }

    if node.circuit_open {
        gateway_status = StepStatus::Failed;
        gateway_detail = "Circuit breaker is open.".into();
        findings.push(finding(
            "circuit_open",
            "Peer circuit breaker is open",
            "blocker",
            "worker_gateway",
            "Per-node circuit breaker",
            "Consecutive request failures opened the breaker, so the router skips this node.",
            "Fix the reachability or backend fault first; the breaker closes after healthy probes.",
        ));
    }

    if node.draining {
        gateway_status = StepStatus::Failed;
        gateway_detail = "Draining for a coordinator handoff.".into();
        let mut f = finding(
            "draining",
            "Worker is draining",
            "blocker",
            "worker_gateway",
            "Drain and workload flags",
            "The node reports draining=true, so new dispatches are refused while old work settles.",
            "Wait for active work to settle and finish the handoff, or end drain if the handoff is complete.",
        );
        f.links = node_links(node);
        findings.push(f);
    } else if !node.accepting_workloads && node.known {
        gateway_status = StepStatus::Failed;
        gateway_detail = "Not accepting workloads.".into();
        findings.push(finding(
            "not_accepting",
            "Worker is not accepting workloads",
            "blocker",
            "worker_gateway",
            "accepting_workloads flag",
            "The peer record says accepting_workloads=false.",
            "Check drain state and node settings, then retry.",
        ));
    }

    // -- Model backend ------------------------------------------------------
    let backend_step = match node.backend_status.as_str() {
        "online" => step(
            "model_backend",
            "Model backend",
            StepStatus::Passed,
            node.backend_url
                .as_deref()
                .map(|u| format!("{u} answered."))
                .unwrap_or_else(|| "Local inference backend answered.".into()),
        ),
        "offline" => {
            let mut f = finding(
                "backend_down",
                "Model backend is not answering",
                "blocker",
                "model_backend",
                "LM Studio / Ollama health",
                node.backend_url
                    .as_deref()
                    .map(|u| format!("No installed backend answered at {u}."))
                    .unwrap_or_else(|| "No installed backend answered.".into()),
                "Start the backend and load a model, or correct inference.url. A TCP-open gateway does not prove the model backend is up.",
            );
            f.evidence = "measured".into();
            add(
                &mut f,
                FindingLink {
                    label: "Open app settings".into(),
                    kind: "settings".into(),
                    target: "inference".into(),
                },
            );
            findings.push(f);
            step(
                "model_backend",
                "Model backend",
                StepStatus::Failed,
                "Connection failed.",
            )
        }
        _ => {
            partial = true;
            failed_checks.push("model_backend".into());
            step(
                "model_backend",
                "Model backend",
                StepStatus::Unknown,
                "Not checked from this node; the peer did not report its backend state.",
            )
        }
    };

    // -- Model loaded -------------------------------------------------------
    let model_id = node
        .requested_model
        .clone()
        .or_else(|| node.loaded_models.first().cloned());
    let model_step = match model_id {
        Some(ref id) if node.loaded_models.iter().any(|m| m == id) => step(
            "model_loaded",
            "Model loaded",
            StepStatus::Passed,
            format!("{id} is loaded."),
        ),
        Some(ref id) if !node.loaded_models.is_empty() => {
            let mut f = finding(
                "model_not_loaded",
                "Requested model is not loaded",
                "blocker",
                "model_loaded",
                "Loaded models on the worker",
                format!(
                    "{id} is not loaded. Loaded now: {}.",
                    node.loaded_models.join(", ")
                ),
                "Load the requested model on this node, or choose a loaded model.",
            );
            if node.available_models.iter().any(|m| m == id) {
                f.next = "The model is installed but not loaded. Load it, or let the router swap models.".into();
            }
            findings.push(f);
            step(
                "model_loaded",
                "Model loaded",
                StepStatus::Failed,
                format!("{id} is not loaded."),
            )
        }
        Some(ref id) if node.available_models.iter().any(|m| m == id) => {
            findings.push(finding(
                "model_not_loaded",
                "Model is installed but not loaded",
                "blocker",
                "model_loaded",
                "Model registry",
                format!("{id} is in the inventory but no model is loaded."),
                "Load the model on this node.",
            ));
            step(
                "model_loaded",
                "Model loaded",
                StepStatus::Failed,
                format!("{id} is installed, not loaded."),
            )
        }
        Some(ref id) => {
            findings.push(finding(
                "model_missing",
                "Requested model is not known",
                "blocker",
                "model_loaded",
                "Model inventory across the swarm",
                format!("No node advertises {id}."),
                "Check the model id, or install and load it on the worker.",
            ));
            step(
                "model_loaded",
                "Model loaded",
                StepStatus::Failed,
                format!("{id} is not known."),
            )
        }
        None => {
            partial = true;
            failed_checks.push("model_loaded".into());
            step(
                "model_loaded",
                "Model loaded",
                StepStatus::NotChecked,
                "No model was named for this diagnosis.",
            )
        }
    };

    // -- Capacity -----------------------------------------------------------
    let mut vram_unknown = false;
    if let (Some(free), Some(total)) = (node.vram_free_mb, node.vram_total_mb) {
        if total > 0 && free == 0 {
            findings.push(finding(
                "vram_full",
                "VRAM is full",
                "blocker",
                "eligible",
                "Per-GPU VRAM",
                format!("Free VRAM is 0 MB of {total} MB."),
                "Unload a model or lower the context size. Two cards are separate pools; a model must fit on one card.",
            ));
        }
        if node.gpus.len() > 1 {
            let per_gpu = node
                .gpus
                .iter()
                .map(|g| {
                    format!(
                        "GPU {} free {} MB of {} MB",
                        g.index,
                        g.vram_free_mb.unwrap_or(0),
                        g.vram_total_mb.unwrap_or(0)
                    )
                })
                .collect::<Vec<_>>()
                .join("; ");
            findings.push(finding(
                "vram_per_gpu",
                "VRAM is measured per GPU",
                "info",
                "eligible",
                "Per-GPU VRAM and the admission floor",
                per_gpu,
                "Do not add the two cards together. A load must fit one card unless a split mode is explicitly supported.",
            ));
        }
    } else {
        partial = true;
        vram_unknown = true;
        failed_checks.push("vram".into());
        findings.push(finding(
            "vram_unknown",
            "VRAM could not be measured",
            "warning",
            "eligible",
            "GPU telemetry",
            "No VRAM total/free reading is available for this node.",
            "Check GPU drivers and telemetry, then retry. Unknown is not treated as enough capacity.",
        ));
    }

    if let Some(max) = node.max_concurrency
        && node.in_flight >= max
        && max > 0
    {

            findings.push(finding(
                "capacity_full",
                "Worker is at its concurrency limit",
                "blocker",
                "eligible",
                "Active work and concurrency limit",
                format!("{} in flight, limit {max}.", node.in_flight),
            "Wait for a request to finish or raise the per-node limit.",
        ));
    }

    // -- Job / pipeline / approval -----------------------------------------
    let mut job_waiting_approval = false;
    if let Some(job) = &input.job {
        job_waiting_approval = job.approval_pending;
        if job.approval_pending {
            let mut f = finding(
                "approval_waiting",
                "Job is waiting for tool approval",
                "info",
                "eligible",
                "Tool approval gate",
                format!(
                    "{} '{}' is paused at {} and has not failed.",
                    if job.kind.is_empty() { "Job" } else { &job.kind },
                    job.id,
                    job.stage.clone().unwrap_or_else(|| "a tool step".into())
                ),
                "Approve or deny the tool call in the chat panel. The job continues after the decision.",
            );
            if let Some(approval) = &job.approval_id {
                add(
                    &mut f,
                    FindingLink {
                        label: "Open approval".into(),
                        kind: "job".into(),
                        target: approval.clone(),
                    },
                );
            }
            if let Some(trace) = &job.trace_id {
                add(
                    &mut f,
                    FindingLink {
                        label: "Open trace".into(),
                        kind: "trace".into(),
                        target: trace.clone(),
                    },
                );
            }
            findings.push(f);
        } else if matches!(job.status.as_str(), "failed" | "cancelled" | "stopped") {
            let mut f = finding(
                "job_stopped",
                if job.status == "cancelled" { "Job was cancelled" } else { "Job stopped" },
                "blocker",
                "eligible",
                "Last pipeline stage and stop reason",
                format!(
                    "{} '{}' status {} at stage {}{}",
                    if job.kind.is_empty() { "Job" } else { &job.kind },
                    job.id,
                    job.status,
                    job.stage.clone().unwrap_or_else(|| "unknown".into()),
                    job.stop_reason
                        .as_ref()
                        .map(|r| format!(": {r}"))
                        .unwrap_or_default()
                ),
                "Open the pipeline and trace, fix the reported stage error, then retry the job.",
            );
            if let Some(trace) = &job.trace_id {
                add(
                    &mut f,
                    FindingLink {
                        label: "Open trace".into(),
                        kind: "trace".into(),
                        target: trace.clone(),
                    },
                );
            }
            add(
                &mut f,
                FindingLink {
                    label: "Open pipeline".into(),
                    kind: "pipeline".into(),
                    target: job.id.clone(),
                },
            );
            findings.push(f);
        } else if job.status == "running" {
            findings.push(finding(
                "job_running",
                "Job is still running",
                "info",
                "eligible",
                "Pipeline run status",
                format!("{} is at stage {}.", job.id, job.stage.clone().unwrap_or_else(|| "unknown".into())),
                "Wait for it to finish, or open the trace to see the active stage.",
            ));
        }
        if let Some(selected) = &job.selected_node
            && !selected.is_empty()
            && !node.node_id.is_empty()
            && *selected != node.node_id
        {
                findings.push(finding(
                    "job_other_node",
                    "Job was assigned to a different node",
                    "warning",
                    "eligible",
                    "Selected node for the job",
                    format!("The job selected {selected}, not {}.", node.name),
                "Diagnose the selected node instead if you want that assignment explained.",
            ));
        }
    }

    // -- App health --------------------------------------------------------
    match input.app.telemetry_stream.as_str() {
        "live" => {}
        "stale" => {
            partial = true;
            failed_checks.push("telemetry".into());
            findings.push(finding(
                "telemetry_stale",
                "Telemetry stream is stale",
                "warning",
                "coordinator",
                "Telemetry WebSocket freshness",
                "The UI has not received a telemetry sample recently, so hardware readings may be old.",
                "Check the browser connection and the daemon telemetry loop, then retry.",
            ));
        }
        _ => {}
    }
    match input.app.memory_sync.as_str() {
        "synced" => {}
        "pending" | "conflict" | "error" => {
            findings.push(finding(
                "memory_sync",
                "Workspace memory is not synced",
                "warning",
                "coordinator",
                "Repo-memory ledger status",
                format!("Memory sync state is '{}'.", input.app.memory_sync),
                "Open the memory inspector, review pending entries, and sync when the ledger is safe to export.",
            ));
        }
        _ => {}
    }

    // -- Eligibility -------------------------------------------------------
    let blocking = findings.iter().filter(|f| f.severity == "blocker").count();
    let eligibility = if blocking > 0 {
        step(
            "eligible",
            "Eligible for job",
            StepStatus::Failed,
            format!("{blocking} blocker(s) found."),
        )
    } else if job_waiting_approval {
        step(
            "eligible",
            "Eligible for job",
            StepStatus::Passed,
            "Eligible, but the job waits for approval.",
        )
    } else if gateway_status == StepStatus::Unknown
        || backend_step.status == StepStatus::Unknown
        || model_step.status == StepStatus::Unknown
        || vram_unknown
    {
        step(
            "eligible",
            "Eligible for job",
            StepStatus::Unknown,
            "Eligibility cannot be confirmed while checks are unknown.",
        )
    } else {
        step(
            "eligible",
            "Eligible for job",
            StepStatus::Passed,
            "No blocker found in the checks that ran.",
        )
    };

    let route = vec![
        coordinator_step,
        step(
            "worker_gateway",
            "Worker gateway",
            gateway_status,
            if !gateway_detail.is_empty() {
                gateway_detail
            } else if node.is_self {
                "This node.".into()
            } else {
                "Reachable and trusted.".into()
            },
        ),
        backend_step,
        model_step,
        eligibility,
    ];

    // Put the first confirmed blocker above raw evidence.
    findings.sort_by_key(|f| match f.severity.as_str() {
        "blocker" => 0,
        "warning" => 1,
        _ => 2,
    });
    let first_blocker = findings.iter().find(|f| f.severity == "blocker");
    let conclusion = if let Some(f) = first_blocker {
        format!("{}: {}", f.title, f.found)
    } else if job_waiting_approval {
        "No node blocker found. The job is waiting for tool approval, not failed.".into()
    } else if findings.iter().any(|f| f.severity == "warning") {
        format!(
            "No confirmed blocker. {}",
            findings
                .iter()
                .find(|f| f.severity == "warning")
                .map(|f| f.found.clone())
                .unwrap_or_default()
        )
    } else if route.iter().any(|s| s.status == StepStatus::Unknown || s.status == StepStatus::NotChecked) {
        "No confirmed blocker, but some checks could not run. Unknown is not healthy.".into()
    } else {
        "No blocker found in the checks that ran. This node looks able to accept this job.".into()
    };

    let facts = json!({
        "node": {
            "node_id": node.node_id,
            "name": node.name,
            "self": node.is_self,
            "known": node.known,
            "trust": node.trust,
            "online": node.online,
            "connection_state": node.connection_state,
            "heartbeat_age_s": node.heartbeat_age_s,
            "reachable": node.reachable,
            "role": node.role,
            "draining": node.draining,
            "accepting_workloads": node.accepting_workloads,
            "circuit_open": node.circuit_open,
            "in_flight": node.in_flight,
            "max_concurrency": node.max_concurrency,
            "loaded_models": node.loaded_models,
            "requested_model": node.requested_model,
            "vram_total_mb": node.vram_total_mb,
            "vram_free_mb": node.vram_free_mb,
            "gpus": node.gpus,
            "backend_status": node.backend_status,
            "backend_url": node.backend_url,
            "tailscale_path": node.tailscale_path,
            "lan_address": node.lan_address,
            "active_pipelines": node.pipelines_active,
        },
        "job": input.job,
        "app": input.app,
    });

    DiagnoseReport {
        run_id: run_id.into(),
        checked_at_ms,
        target: json!({
            "node_id": node.node_id,
            "name": node.name,
            "job_id": input.job.as_ref().map(|j| j.id.clone()),
        }),
        conclusion,
        route,
        findings,
        facts,
        partial,
        cancelled: false,
        failed_checks,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> DiagnoseInput {
        DiagnoseInput {
            node: NodeFacts {
                node_id: "a".repeat(64),
                name: "Rig 2".into(),
                known: true,
                trust: "trusted".into(),
                online: true,
                connection_state: "connected".into(),
                stale_heartbeat: false,
                heartbeat_age_s: Some(2),
                reachable: Some(true),
                role: "worker".into(),
                accepting_workloads: true,
                in_flight: 0,
                max_concurrency: Some(2),
                loaded_models: vec!["qwen3.5-9b".into()],
                available_models: vec!["qwen3.5-9b".into()],
                requested_model: Some("qwen3.5-9b".into()),
                vram_total_mb: Some(24_576),
                vram_free_mb: Some(12_288),
                gpus: vec![GpuFacts {
                    index: 0,
                    name: Some("RTX 4090".into()),
                    vram_total_mb: Some(24_576),
                    vram_free_mb: Some(12_288),
                }],
                backend_status: "online".into(),
                backend_url: Some("http://127.0.0.1:1234/v1".into()),
                ..Default::default()
            },
            job: None,
            app: AppFacts {
                gateway_ok: true,
                telemetry_stream: "live".into(),
                memory_sync: "synced".into(),
                workspace: None,
            },
        }
    }

    fn statuses(report: &DiagnoseReport) -> Vec<&str> {
        report
            .route
            .iter()
            .map(|s| match s.status {
                StepStatus::Passed => "passed",
                StepStatus::Failed => "failed",
                StepStatus::Unknown => "unknown",
                StepStatus::NotChecked => "not_checked",
            })
            .collect()
    }

    #[test]
    fn healthy_worker_passes_every_step() {
        let report = diagnose("r1", 1000, &base());
        assert_eq!(statuses(&report), ["passed", "passed", "passed", "passed", "passed"]);
        assert!(report.findings.iter().all(|f| f.severity != "blocker"));
        assert!(report.conclusion.contains("No blocker"));
    }

    #[test]
    fn never_discovered_is_not_a_trust_failure() {
        let mut input = base();
        input.node.known = false;
        input.node.trust = "unknown".into();
        let report = diagnose("r2", 1000, &input);
        assert_eq!(report.route[1].status, StepStatus::Unknown);
        let f = report.findings.iter().find(|f| f.id == "never_discovered").unwrap();
        assert_eq!(f.evidence, "measured");
        assert!(report.conclusion.starts_with("Worker has never been discovered"));
        assert!(!report.conclusion.contains("waiting for approval"));
    }

    #[test]
    fn discovered_but_pending_requires_approval() {
        let mut input = base();
        input.node.trust = "pending".into();
        let report = diagnose("r3", 1000, &input);
        assert_eq!(report.route[1].status, StepStatus::Failed);
        let f = report.findings.iter().find(|f| f.id == "not_trusted").unwrap();
        assert!(f.title.contains("waiting"));
        assert_eq!(report.conclusion.split(':').next().unwrap(), "Peer is waiting for approval");
    }

    #[test]
    fn revoked_peer_is_not_reported_as_pending() {
        let mut input = base();
        input.node.trust = "revoked".into();
        let report = diagnose("r4", 1000, &input);
        let f = report.findings.iter().find(|f| f.id == "not_trusted").unwrap();
        assert!(f.title.contains("not trusted"));
        assert!(!f.title.contains("waiting"));
    }

    #[test]
    fn unreachable_worker_shows_fresh_probe_error() {
        let mut input = base();
        input.node.reachable = Some(false);
        input.node.reachable_detail = Some("connection refused after 12 ms".into());
        let report = diagnose("r5", 1000, &input);
        assert_eq!(report.route[1].status, StepStatus::Failed);
        assert!(report.conclusion.contains("unreachable"));
        assert!(report.findings[0].found.contains("connection refused"));
    }

    #[test]
    fn stale_heartbeat_is_labelled_not_healthy() {
        let mut input = base();
        input.node.reachable = None;
        input.node.stale_heartbeat = true;
        input.node.heartbeat_age_s = Some(600);
        let report = diagnose("r6", 1000, &input);
        assert_eq!(report.route[1].status, StepStatus::Unknown);
        let f = report.findings.iter().find(|f| f.id == "stale_heartbeat").unwrap();
        assert!(f.stale);
        assert!(f.next.contains("Retry"));
    }

    #[test]
    fn stopped_backend_fails_the_backend_step_and_keeps_route_separate() {
        let mut input = base();
        input.node.backend_status = "offline".into();
        let report = diagnose("r7", 1000, &input);
        assert_eq!(statuses(&report)[2], "failed");
        assert!(report.findings.iter().any(|f| f.id == "backend_down"));
        assert!(report.conclusion.contains("Model backend"));
    }

    #[test]
    fn missing_model_is_distinct_from_stopped_backend() {
        let mut input = base();
        input.node.loaded_models.clear();
        input.node.available_models = vec!["other-model".into()];
        let report = diagnose("r8", 1000, &input);
        assert_eq!(report.route[2].status, StepStatus::Passed);
        assert_eq!(report.route[3].status, StepStatus::Failed);
        assert!(
            report.findings.iter().any(|f| f.id == "model_not_loaded" || f.id == "model_missing")
        );
    }

    #[test]
    fn draining_worker_is_refused_with_a_handoff_reason() {
        let mut input = base();
        input.node.draining = true;
        input.node.accepting_workloads = false;
        let report = diagnose("r9", 1000, &input);
        assert_eq!(report.route[1].status, StepStatus::Failed);
        assert!(report.findings.iter().any(|f| f.id == "draining"));
        assert_eq!(report.route[4].status, StepStatus::Failed);
    }

    #[test]
    fn vram_is_never_summed_across_cards() {
        let mut input = base();
        input.node.vram_total_mb = Some(49_152);
        input.node.vram_free_mb = Some(24_000);
        input.node.gpus = vec![
            GpuFacts { index: 0, name: Some("GPU0".into()), vram_total_mb: Some(24_576), vram_free_mb: Some(24_000) },
            GpuFacts { index: 1, name: Some("GPU1".into()), vram_total_mb: Some(24_576), vram_free_mb: Some(0) },
        ];
        let report = diagnose("r10", 1000, &input);
        let f = report.findings.iter().find(|f| f.id == "vram_per_gpu").unwrap();
        assert!(f.found.contains("GPU 0 free 24000 MB"));
        assert!(f.found.contains("GPU 1 free 0 MB"));
        assert!(f.next.contains("Do not add"));
    }

    #[test]
    fn full_vram_is_a_blocker_with_a_per_card_rule() {
        let mut input = base();
        input.node.vram_free_mb = Some(0);
        let report = diagnose("r11", 1000, &input);
        assert!(report.findings.iter().any(|f| f.id == "vram_full" && f.severity == "blocker"));
        assert_eq!(report.route[4].status, StepStatus::Failed);
    }

    #[test]
    fn approval_waiting_is_not_failed() {
        let mut input = base();
        input.job = Some(JobFacts {
            id: "run-1".into(),
            kind: "pipeline".into(),
            status: "running".into(),
            stage: Some("coder".into()),
            approval_pending: true,
            approval_id: Some("ap-1".into()),
            trace_id: Some("abc".into()),
            ..Default::default()
        });
        let report = diagnose("r12", 1000, &input);
        assert_eq!(report.route[4].status, StepStatus::Passed);
        assert!(report.conclusion.contains("waiting for tool approval"));
        let f = report.findings.iter().find(|f| f.id == "approval_waiting").unwrap();
        assert_eq!(f.severity, "info");
        assert!(f.links.iter().any(|l| l.kind == "trace"));
    }

    #[test]
    fn failed_job_reports_the_stop_reason_above_other_evidence() {
        let mut input = base();
        input.job = Some(JobFacts {
            id: "run-2".into(),
            kind: "pipeline".into(),
            status: "failed".into(),
            stage: Some("critic".into()),
            stop_reason: Some("worker disconnected during streaming".into()),
            trace_id: Some("trace-2".into()),
            ..Default::default()
        });
        let report = diagnose("r13", 1000, &input);
        assert_eq!(report.findings[0].id, "job_stopped");
        assert!(report.findings[0].found.contains("worker disconnected during streaming"));
        assert!(report.findings[0].links.iter().any(|l| l.kind == "pipeline"));
    }

    #[test]
    fn unknown_backend_is_unknown_not_passed() {
        let mut input = base();
        input.node.backend_status = "unknown".into();
        let report = diagnose("r14", 1000, &input);
        assert_eq!(report.route[2].status, StepStatus::Unknown);
        assert!(report.partial);
        assert!(report.failed_checks.contains(&"model_backend".to_string()));
    }

    #[test]
    fn missing_vram_is_unknown_and_never_enough() {
        let mut input = base();
        input.node.vram_total_mb = None;
        input.node.vram_free_mb = None;
        input.node.gpus.clear();
        let report = diagnose("r15", 1000, &input);
        assert!(report.findings.iter().any(|f| f.id == "vram_unknown"));
        assert_eq!(report.route[4].status, StepStatus::Unknown);
    }

    #[test]
    fn report_never_contains_credentials() {
        let mut input = base();
        input.node.backend_url = Some("http://127.0.0.1:1234/v1".into());
        input.node.reachable = Some(false);
        input.node.last_error = Some("401 from http://user:pass@x?api_key=secret&token=abc".into());
        let text = serde_json::to_string(&diagnose("r16", 1000, &input)).unwrap();
        // The raw error is scrubbed before it enters a finding. Facts only
        // serialize the allow-listed fields.
        assert!(!text.contains("api_key"));
        assert!(!text.contains("secret"));
        assert!(!text.contains("token=abc"));
        assert!(!text.contains("user:pass"));
    }
}
