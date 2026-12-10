// Gateway API client.
//
// Requests are same-origin by default, so the Vite proxy (dev and preview)
// routes them to the daemon. Set VITE_API_BASE to point somewhere else.
// The API key is kept in localStorage and sent as a bearer token.

import {
  buildNodeTerminalWsUrl,
  extractShellCommand,
  type TerminalNodeTarget,
} from "./terminalHelpers";

const API_BASE = (import.meta.env.VITE_API_BASE as string | undefined) ?? "";
const KEY_STORAGE = "lm-swarm.api-key";
const ADMIN_STORAGE = "lm-swarm.admin-key";

export function getApiKey(): string {
  try {
    return localStorage.getItem(KEY_STORAGE) ?? "";
  } catch {
    return "";
  }
}

export function setApiKey(key: string) {
  try {
    if (key) localStorage.setItem(KEY_STORAGE, key);
    else localStorage.removeItem(KEY_STORAGE);
  } catch {
    // ignore storage errors
  }
}

export function getAdminKey(): string {
  try {
    return localStorage.getItem(ADMIN_STORAGE) ?? "";
  } catch {
    return "";
  }
}

export function setAdminKey(key: string) {
  try {
    if (key) localStorage.setItem(ADMIN_STORAGE, key);
    else localStorage.removeItem(ADMIN_STORAGE);
  } catch {
    // ignore storage errors
  }
}

/** URL clients should use as their OpenAI `base_url`. */
export function endpointUrl(): string {
  return `${API_BASE || location.origin}/v1`;
}

export class ApiError extends Error {
  status: number;
  category?: string;
  /** Parsed JSON error body, for typed conflict payloads (`409`). */
  body?: unknown;
  constructor(status: number, message: string, category?: string, body?: unknown) {
    super(message);
    this.status = status;
    this.category = category;
    this.body = body;
  }
}

type AuthKind = "gateway" | "admin" | "none";

function withAuth(kind: AuthKind, headers: Record<string, string>): Record<string, string> {
  const key = kind === "admin" ? getAdminKey() : kind === "gateway" ? getApiKey() : "";
  return key ? { ...headers, Authorization: `Bearer ${key}` } : headers;
}

async function requestAt(
  baseUrl: string,
  path: string,
  init: RequestInit = {},
  auth: AuthKind = "gateway",
): Promise<Response> {
  const base = baseUrl.replace(/\/+$/, "");
  const res = await fetch(`${base}${path}`, {
    ...init,
    headers: withAuth(auth, { ...(init.headers as Record<string, string> | undefined) }),
  });
  if (!res.ok) {
    const text = await res.text().catch(() => "");
    let message = text;
    let category: string | undefined;
    let body: unknown;
    try {
      const parsed = JSON.parse(text);
      body = parsed;
      message = parsed?.error?.message ?? parsed?.message ?? text;
      category = parsed?.error?.category;
    } catch {
      // plain-text error body
    }
    throw new ApiError(res.status, message || `HTTP ${res.status}`, category, body);
  }
  return res;
}

export async function request(
  path: string,
  init: RequestInit = {},
  auth: AuthKind = "gateway",
): Promise<Response> {
  return requestAt(API_BASE, path, init, auth);
}

export interface ThermalGpu {
  index: number;
  name?: string | null;
  temperature_c: number | null;
  fan_speed_percent: number | null;
  utilization_percent?: number | null;
  vram_total_bytes?: number | null;
  vram_used_bytes?: number | null;
  power_watts?: number | null;
  power_limit_watts?: number | null;
  thermally_throttled?: boolean;
  power_capped?: boolean;
  throttle_reasons?: string[];
  thermal_source?: string | null;
}

export interface Thermal {
  cpu_temperature_c: number | null;
  cpu_fan_rpm: number | null;
  gpus: ThermalGpu[];
}

export interface Health {
  status: string;
  service: string;
  node_id: string;
  hostname?: string;
  thermal?: Thermal;
  /** Present on current daemons: live local inference backend probe. */
  inference_backend?: {
    status?: string;
    url?: string;
    loaded_models?: string[];
  } | null;
}

export interface TelemetrySample {
  node_id?: string;
  hardware?: {
    cpu_temperature_c?: number | null;
    cpu_fan_rpm?: number | null;
    gpus?: {
      index?: number;
      name?: string | null;
      temperature_c?: number | null;
      fan_speed_percent?: number | null;
      utilization_percent?: number | null;
      vram_total_bytes?: number | null;
      vram_used_bytes?: number | null;
    }[];
  };
  link?: { class?: string } | null;
  nic?: NicTelemetry | null;
}

/** Per-interval NIC throughput reported by the node's hardware loop. */
export interface NicTelemetry {
  rx_bps: number;
  tx_bps: number;
  link_speed_mbps?: number | null;
  saturation_percent?: number | null;
}

export async function health(): Promise<Health> {
  return (await request("/health", {}, "none")).json();
}

export interface ModelInfo {
  id: string;
  loaded: boolean;
  local: boolean;
  node: string;
  context_window?: number | null;
  memory_requirement_bytes?: number | null;
  quantization?: string;
}

export async function listModels(): Promise<ModelInfo[]> {
  const body = await (await request("/v1/models")).json();
  return (body.data ?? []) as ModelInfo[];
}

export interface NodeModel {
  id: string;
  loaded: boolean;
  memory_bytes: number | null;
}

export interface NodeGpu {
  index: number;
  name?: string | null;
  vendor?: string;
  vram_total_bytes?: number | null;
  vram_used_bytes?: number | null;
  utilization_percent?: number | null;
  temperature_c?: number | null;
  power_watts?: number | null;
  power_limit_watts?: number | null;
  thermally_throttled?: boolean;
  power_capped?: boolean;
  throttle_reasons?: string[];
  thermal_source?: string | null;
}

export interface McpToolInfo {
  name: string;
  server: string;
  description: string;
  input_schema?: unknown;
  permission_tier: "read_only" | "mutating" | "restricted";
  node_id: string;
  node_name: string;
  os: string;
  roles?: string[];
  /** External MCP upstream that serves this tool, when one does. */
  upstream?: string | null;
}

/** Health of one configured external MCP upstream. */
export type McpUpstreamState = "healthy" | "degraded" | "unavailable" | "half_open";

export interface McpUpstreamStatus {
  name: string;
  prefix: string;
  transport: "auto" | "streamable_http" | "sse" | string;
  active_transport: string | null;
  url: string;
  enabled: boolean;
  state: McpUpstreamState;
  tool_count: number;
  default_tier: "read_only" | "mutating" | "restricted" | string;
  last_error: string | null;
  last_success_at: number | null;
  last_probe_at: number | null;
  consecutive_failures: number;
}

export interface NodeInfo {
  node_id: string;
  name: string;
  hostname?: string;
  self?: boolean;
  address: string;
  bind_addr?: string | null;
  lan_ips?: string[];
  tailscale_ips?: string[];
  tailscale_ip?: string | null;
  api_port: number;
  os?: string;
  arch?: string;
  trust: string;
  connection_state: string;
  state?: "online" | "draining" | "degraded" | string;
  availability?: string;
  accepting_workloads?: boolean;
  draining?: boolean;
  lock_loaded_model?: boolean;
  pinned_models?: string[];
  roles?: string[];
  mcp_allowlist?: string[];
  mcp_denylist?: string[];
  mcp_tools?: McpToolInfo[];
  in_flight_requests?: number;
  max_concurrency?: number;
  /** Live mean time to first SSE delta on this node, from the daemon EWMA tracker. */
  ewma_ttft_ms?: number | null;
  /** Live mean inter-token decode latency on this node. */
  ewma_tpot_ms?: number | null;
  circuit_open?: boolean;
  consecutive_failures?: number;
  active_endpoint?: string | null;
  suspended?: boolean;
  /** Runtime coordinator/worker mode advertised by the node's heartbeat. */
  is_coordinator?: boolean;
  mode?: NodeMode;
  online: boolean;
  healthy: boolean;
  execution_ready?: boolean;
  cpu_cores?: number | null;
  cpu_utilization_percent?: number | null;
  ram_total_bytes?: number | null;
  ram_available_bytes?: number | null;
  vram_total_bytes: number | null;
  vram_used_bytes: number | null;
  vram_total_mb?: number;
  vram_used_mb?: number;
  vram_free_mb?: number;
  gpus?: NodeGpu[];
  models?: NodeModel[];
  capabilities?: string[];
  inference_url?: string | null;
  link_class: string | null;
  nic?: NicTelemetry | null;
  tailscale_path?: "direct" | "relay" | "unknown" | string | null;
  rtt_ms?: number | null;
  link_quality?: {
    rtt_ms?: number | null;
    jitter_ms?: number | null;
    packet_loss_ratio?: number;
    throughput_mbps?: number | null;
    quality_score?: number;
    quality_tier?: string;
    availability_ratio?: number;
  } | null;
  endpoints?: {
    address: string;
    api_port: number;
    interface?: string | null;
    host?: string | null;
    network_type?: string;
    source?: string;
    trust?: string;
    active?: boolean;
  }[];
  last_seen?: number;
  last_heartbeat?: number;
  last_error?: string;
  pending_address: string | null;
  pending_api_port: number | null;
}

/** Needs the admin API key; fails with 401 otherwise. */
export async function listNodes(): Promise<NodeInfo[]> {
  const body = await (await request("/api/nodes", {}, "admin")).json();
  return (body.nodes ?? []) as NodeInfo[];
}

/** Strip accidental http(s):// prefixes, trailing slashes, and whitespace. */
export function normalizePeerAddress(address: string): string {
  return address
    .trim()
    .replace(/^https?:\/\//i, "")
    .replace(/\/+$/, "")
    .trim();
}

/** Manually add a peer by `host:port` or `ip:port` (e.g. MagicDNS). Needs the admin API key. */
export async function addNode(address: string): Promise<void> {
  await request(
    "/api/nodes/add",
    {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ address: normalizePeerAddress(address) }),
    },
    "admin",
  );
}

/** Remove a known peer. Needs the admin API key. */
export async function removeNode(nodeId: string): Promise<void> {
  await request(`/api/nodes/${encodeURIComponent(nodeId)}`, { method: "DELETE" }, "admin");
}

async function nodeAction(nodeId: string, action: "connect" | "disconnect" | "reconnect"): Promise<void> {
  await request(`/api/nodes/${encodeURIComponent(nodeId)}/${action}`, { method: "POST" }, "admin");
}

/** Trust the peer if it is not already approved, then probe it through the gateway. */
export async function connectNode(nodeId: string): Promise<void> {
  await nodeAction(nodeId, "connect");
}

/** Keep the registration and stop routing work to the peer. */
export async function disconnectNode(nodeId: string): Promise<void> {
  await nodeAction(nodeId, "disconnect");
}

/** Clear an operator disconnect, adopt a verified address change, and probe again. */
export async function reconnectNode(nodeId: string): Promise<void> {
  await nodeAction(nodeId, "reconnect");
}

export async function setTrust(
  nodeId: string,
  trust: "trusted" | "revoked",
  acceptMove = false,
): Promise<void> {
  await request(
    `/api/nodes/${encodeURIComponent(nodeId)}/trust`,
    {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ trust, accept_move: acceptMove }),
    },
    "admin",
  );
}

export async function assignRole(role: string, model: string): Promise<void> {
  await request(
    "/api/roles",
    {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ role, model }),
    },
    "admin",
  );
}

export async function clearRole(role: string): Promise<void> {
  await request(`/api/roles/${encodeURIComponent(role)}`, { method: "DELETE" }, "admin");
}

export interface HardwareWeights {
  free_vram: number;
  model_fits: number;
  gpu_utilization: number;
  cpu_utilization: number;
  gpu_temperature: number;
}

export interface SchedulingProfileInfo {
  id: string;
  label: string;
  summary: string;
  hardware: HardwareWeights;
}

export interface SchedulingView {
  active: string;
  profiles: SchedulingProfileInfo[];
}

export async function getScheduling(): Promise<SchedulingView> {
  return (await request("/api/scheduling", {}, "admin")).json();
}

export async function setSchedulingProfile(profile: string): Promise<void> {
  await request(
    "/api/scheduling",
    {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ profile }),
    },
    "admin",
  );
}

export function telemetryUrl(): string {
  const proto = location.protocol === "https:" ? "wss" : "ws";
  const host = API_BASE ? new URL(API_BASE, location.origin).host : location.host;
  return `${proto}://${host}/telemetry`;
}

export interface ContextAttachmentSummary {
  kind: "file" | "active" | "selection" | "terminal" | "folder";
  label: string;
  path?: string;
  lineRange?: string;
  truncated?: boolean;
  dirty?: boolean;
  error?: string;
  charCount: number;
}

export interface DiffDecisionRecord {
  status: "proposed" | "applied" | "rejected" | "reverted" | "conflict" | "failed";
  snapshotId?: string;
  error?: string;
}

export interface ToolCardItem {
  id: string;
  name: string;
  executionId?: string;
  sessionId?: string;
  state:
    | "assembling"
    | "running"
    | "approval_required"
    | "approved"
    | "denied"
    | "timed_out"
    | "completed"
    | "error";
  approvalId?: string;
  approvalState?: string;
  permissionTier?: string;
  reason?: string;
  expiresAtMs?: number;
  arguments?: unknown;
  argumentsPreview?: string;
  stdout?: string;
  stderr?: string;
  output?: string;
  error?: string;
  preview?: string;
  durationMs?: number;
  timestampMs?: number;
}

export interface ResponseTelemetry {
  scope: "agent" | "swarm" | "direct";
  nodeId?: string | null;
  nodeName?: string | null;
  model?: string | null;
  tokensGenerated?: number | null;
  tokensPerSec?: number | null;
  ttftMs?: number | null;
  totalDurationMs?: number | null;
  toolDurationMs?: number | null;
  agentCount?: number | null;
  final?: boolean;
  /** W3C trace id of the request that produced this turn, when the daemon returned one. */
  traceId?: string | null;
}

export interface ChatMessage {
  role: string;
  content: string;
  images?: string[];
  thinkingDurationMs?: number;
  attachments?: ContextAttachmentSummary[];
  diffDecisions?: Record<string, DiffDecisionRecord>;
  telemetry?: ResponseTelemetry;
  toolCards?: ToolCardItem[];
  isCompactionSummary?: boolean;
  /** Triage run created by a Diagnose action for this reply. */
  diagnosisRunId?: string;
}

export interface ChatRequest {
  model: string;
  messages: ChatMessage[];
  session_id?: string;
  temperature?: number;
  max_tokens?: number;
}

export type IdeMode = "ask" | "plan" | "agent";

export interface AgentRequest {
  model: string;
  messages: ChatMessage[];
  protocol?: "auto" | "native" | "assisted";
  backend?: "swarm" | "ollama" | "openai";
  workspace?: string;
  session_id?: string;
  temperature?: number;
  max_tokens?: number;
  mode?: IdeMode | "legacy";
  max_steps?: number;
  diff_review?: boolean;
}

export interface AgentEvent {
  type: string;
  delta?: string;
  index?: number;
  id?: string;
  name?: string;
  arguments?: unknown;
  arguments_delta?: string;
  status?: string;
  ok?: boolean;
  output?: string;
  preview?: string;
  message?: string;
  content?: string;
  protocol?: string;
  backend?: string;
  model?: string;
  execution_id?: string;
  session_id?: string;
  approval_id?: string;
  permission_tier?: string;
  reason?: string;
  expires_at_ms?: number;
  timestamp_ms?: number;
  approval_state?: string;
  stdout?: string;
  stderr?: string;
  duration_ms?: number;
  error?: string;
  scope?: string;
  node_id?: string | null;
  node_name?: string | null;
  tokens_generated?: number | null;
  tokens_per_sec?: number | null;
  ttft_ms?: number | null;
  total_duration_ms?: number;
  tool_duration_ms?: number;
  final_sample?: boolean;
  phase?: string;
  plan?: unknown;
  path?: string;
  turn_id?: string;
  command?: string;
  exit_code?: number;
}

export interface CheckpointFileDiff {
  path: string;
  added: number;
  removed: number;
  diff: string;
}

export interface CheckpointDiff {
  turn_id: string;
  files: CheckpointFileDiff[];
  added: number;
  removed: number;
  tree?: string | null;
}

export async function checkpointDiff(turnId: string): Promise<CheckpointDiff> {
  const body = await (
    await request(`/api/ide/checkpoints/${encodeURIComponent(turnId)}/diff`, {}, "admin")
  ).json();
  return body as CheckpointDiff;
}

export async function checkpointRevert(turnId: string): Promise<void> {
  await request(
    `/api/ide/checkpoints/${encodeURIComponent(turnId)}/revert`,
    { method: "POST" },
    "admin",
  );
}

export async function resolveAgentApproval(
  approvalId: string,
  sessionId: string,
  approved: boolean,
): Promise<void> {
  await request(
    `/api/agent/approvals/${encodeURIComponent(approvalId)}`,
    {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ session_id: sessionId, approved }),
    },
    pipelineAuthKind(),
  );
}

/** Stream an agent run. Events are the daemon's tool-loop SSE records. */
export async function agentCompletion(
  req: AgentRequest,
  onEvent: (event: AgentEvent) => void,
  signal?: AbortSignal,
): Promise<void> {
  const res = await request("/v1/agent/completions", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ ...req, stream: true }),
    signal,
  });
  if (!res.body) throw new ApiError(res.status, "no response body");
  const reader = res.body.getReader();
  const decoder = new TextDecoder();
  let buffer = "";
  const handle = (line: string) => {
    const match = line.match(/^data:\s*(.*)$/);
    if (!match || match[1] === "[DONE]") return;
    try {
      onEvent(JSON.parse(match[1]) as AgentEvent);
    } catch {
      // ignore a partial event
    }
  };
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      buffer += decoder.decode(value, { stream: true });
      const lines = buffer.split("\n");
      buffer = lines.pop() ?? "";
      lines.forEach(handle);
    }
    buffer += decoder.decode();
    if (buffer) handle(buffer);
  } finally {
    reader.cancel().catch(() => {});
  }
}

export type RunMode = "automatic" | "direct" | "swarm" | "consensus" | "resource-saver";

export interface OrchestratorStatus {
  enabled: boolean;
  mode: string;
  active_workflows: number;
  current_task: string | null;
  agents: string[];
  consensus: string | null;
  circuit_breakers: { key: string; state: string; reason?: string | null }[];
  gpus: {
    index: number;
    name?: string | null;
    vram_total?: number | null;
    vram_used?: number | null;
    utilization?: number | null;
    temperature_c?: number | null;
    hot?: boolean;
  }[];
  memory?: {
    ram_total?: number | null;
    ram_available?: number | null;
    ram_reserve?: number | null;
    pressure?: boolean;
    source?: string;
    lm_studio_gpu_offload?: boolean;
    note?: string;
  };
}

export interface ToolEvidenceView {
  agent: string;
  id: string;
  name: string;
  status: string;
  ok: boolean;
  output: string;
  artifact_path?: string | null;
  verified: boolean;
  preview?: string | null;
}

export interface WorkflowView {
  id: string;
  status: string;
  final_text: string;
  error: string | null;
  consensus: { verdict: string; summary: string; security_veto: boolean; escalation: boolean; automatic: boolean } | null;
  telemetry?: {
    scope?: string;
    model?: string | null;
    total_duration_ms?: number | null;
    agent_count?: number;
  };
  nodes: {
    id: string;
    role: string;
    state: string;
    model: string | null;
    gpu_index: number | null;
    placement: string;
    verdict: string | null;
    error: string | null;
    tools?: ToolEvidenceView[];
  }[];
}

export async function orchestratorStatus(): Promise<OrchestratorStatus> {
  return (await request("/orchestrator/status")).json();
}

export async function submitTask(
  body: { id: string; prompt: string; mode: RunMode; model?: string; tools?: boolean },
  signal?: AbortSignal,
): Promise<WorkflowView> {
  return (
    await request("/orchestrator/tasks", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
      signal,
    })
  ).json();
}

export async function workspacePng(name: string): Promise<string> {
  const res = await request(`/v1/workspace/${encodeURIComponent(name)}`);
  return URL.createObjectURL(await res.blob());
}

export async function cancelTask(id: string): Promise<void> {
  await request(`/orchestrator/tasks/${encodeURIComponent(id)}/cancel`, { method: "POST" });
}

export async function listOllamaModels(): Promise<string[]> {
  const body = await (await request("/v1/ollama/models")).json();
  const models = (body.models ?? []) as { name?: string }[];
  return models.map((model) => model.name).filter((name): name is string => Boolean(name));
}

/** Integrated IDE filesystem API (admin key). All paths are relative to the IDE workspace. */
let activeFsNode = "";

/** Empty selects this daemon. Any other id proxies `/api/nodes/:id/ide/fs`. */
export function setActiveFsNode(nodeId: string | null) {
  activeFsNode = nodeId?.trim() || "";
}

export function getActiveFsNode(): string {
  return activeFsNode;
}

function ideFs(suffix: string): string {
  const path = suffix.startsWith("/") ? suffix : `/${suffix}`;
  if (!activeFsNode) return `/api/fs${path}`;
  return `/api/nodes/${encodeURIComponent(activeFsNode)}/ide/fs${path}`;
}

export interface FsEntry {
  name: string;
  type: "dir" | "file" | "symlink";
  size: number;
  modified: string | null;
  ignored?: boolean;
}

export async function fsList(path: string, includeIgnored = false): Promise<{ path: string; entries: FsEntry[] }> {
  const params = new URLSearchParams({ path });
  if (includeIgnored) params.set("include_ignored", "true");
  const body = await (await request(ideFs(`/list?${params.toString()}`), {}, "admin")).json();
  return body as { path: string; entries: FsEntry[] };
}

export async function fsStat(path: string): Promise<{
  path: string;
  exists: boolean;
  type: "dir" | "file" | "symlink" | null;
  size: number;
  modified: string | null;
}> {
  const body = await (await request(ideFs(`/stat?path=${encodeURIComponent(path)}`), {}, "admin")).json();
  return body;
}

export async function fsRead(path: string): Promise<{
  path: string;
  content: string;
  size: number;
  truncated: boolean;
  sha256?: string;
}> {
  const body = await (await request(ideFs(`/read?path=${encodeURIComponent(path)}`), {}, "admin")).json();
  return body;
}

export type FileEditRequest =
  | {
      path: string;
      mode: "unified_diff";
      diff: string;
      expected_sha256?: string;
      create_if_missing?: boolean;
    }
  | {
      path: string;
      mode: "search_replace";
      search: string;
      replace: string;
      expected_sha256?: string;
      create_if_missing?: boolean;
    }
  | {
      path: string;
      mode: "full_replace";
      content: string;
      expected_sha256?: string;
      create_if_missing?: boolean;
    };

export interface AppliedFileResult {
  path: string;
  created: boolean;
  before_sha256: string | null;
  after_sha256: string;
  added_lines: number;
  removed_lines: number;
  content: string;
}

export interface ApplyPatchResponse {
  ok: boolean;
  snapshot_id: string;
  files: AppliedFileResult[];
}

export interface RevertedFileResult {
  path: string;
  restored: boolean;
  deleted: boolean;
  content: string | null;
  sha256: string | null;
}

export interface RevertPatchResponse {
  ok: boolean;
  snapshot_id: string;
  files: RevertedFileResult[];
}

export async function fsApply(edits: FileEditRequest[]): Promise<ApplyPatchResponse> {
  return (
    await request(
      ideFs("/apply"),
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ edits }),
      },
      "admin",
    )
  ).json();
}

export async function fsRevert(snapshotId: string, force = false): Promise<RevertPatchResponse> {
  return (
    await request(
      ideFs("/revert"),
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ snapshot_id: snapshotId, force }),
      },
      "admin",
    )
  ).json();
}

export async function fsWrite(path: string, content: string): Promise<{ ok: boolean; message: string }> {
  const body = await (
    await request(
      ideFs(`/write?path=${encodeURIComponent(path)}`),
      { method: "PUT", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ content }) },
      "admin",
    )
  ).json();
  return body;
}

export async function fsCreateFile(path: string): Promise<{ ok: boolean; message: string }> {
  const body = await (
    await request(ideFs(`/file?path=${encodeURIComponent(path)}`), { method: "POST" }, "admin")
  ).json();
  return body;
}

export async function fsRename(from: string, to: string): Promise<{ ok: boolean; message: string }> {
  const body = await (
    await request(
      ideFs("/rename"),
      { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ from, to }) },
      "admin",
    )
  ).json();
  return body;
}

export async function fsDuplicate(path: string, dest?: string): Promise<{ ok: boolean; path: string; message: string }> {
  const body = await (
    await request(
      ideFs("/duplicate"),
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ path, dest }),
      },
      "admin",
    )
  ).json();
  return body;
}

export async function fsMkdir(path: string): Promise<{ ok: boolean; message: string }> {
  const body = await (
    await request(
      ideFs(`/mkdir?path=${encodeURIComponent(path)}`),
      { method: "POST", headers: { "Content-Type": "application/json" } },
      "admin",
    )
  ).json();
  return body;
}

export interface FsIndexedFile {
  path: string;
  ignored: boolean;
}

export async function fsFiles(includeIgnored = false): Promise<{ files: FsIndexedFile[]; truncated: boolean }> {
  const query = includeIgnored ? "?include_ignored=true" : "";
  const body = await (await request(ideFs(`/files${query}`), {}, "admin")).json();
  return body as { files: FsIndexedFile[]; truncated: boolean };
}

export interface FsSearchHit {
  path: string;
  line: number;
  column: number;
  preview: string;
}

export async function fsSearch(
  q: string,
  regex = false,
  includeIgnored = false,
): Promise<{ matches: FsSearchHit[]; truncated: boolean }> {
  const params = new URLSearchParams({ q });
  if (regex) params.set("regex", "true");
  if (includeIgnored) params.set("include_ignored", "true");
  const body = await (await request(ideFs(`/search?${params.toString()}`), {}, "admin")).json();
  return body as { matches: FsSearchHit[]; truncated: boolean };
}

export interface FsGitFile {
  path: string;
  status: string;
}

export async function fsGit(): Promise<{ files: FsGitFile[] }> {
  const body = await (await request(ideFs("/git"), {}, "admin")).json();
  return body as { files: FsGitFile[] };
}

export interface FsWorkspace {
  path: string;
  recent: string[];
}

export async function fsWorkspace(): Promise<FsWorkspace> {
  const body = await (await request(ideFs("/workspace"), {}, "admin")).json();
  return body as FsWorkspace;
}

export async function fsSetWorkspace(path: string): Promise<FsWorkspace> {
  const body = await (
    await request(
      ideFs("/workspace"),
      { method: "PUT", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ path }) },
      "admin",
    )
  ).json();
  return body as FsWorkspace;
}

export async function fsDelete(path: string, recursive = false): Promise<{ ok: boolean; message: string }> {
  const body = await (
    await request(
      ideFs(`/delete?path=${encodeURIComponent(path)}&recursive=${recursive}`),
      { method: "DELETE" },
      "admin",
    )
  ).json();
  return body;
}

export interface RemoteTerminalSessionInfo {
  session_id: string;
  node_id: string;
  shell: string;
  cwd: string;
  cols: number;
  rows: number;
  created_at: number;
  attached_clients: number;
  last_seq: number;
  alive: boolean;
  exit_code: number | null;
}

export async function listTerminalSessions(baseUrl = API_BASE): Promise<RemoteTerminalSessionInfo[]> {
  const body = await (await requestAt(baseUrl, "/api/terminal/sessions", {}, "admin")).json();
  return (body.sessions ?? []) as RemoteTerminalSessionInfo[];
}

export async function createTerminalSession(
  opts: { cols?: number; rows?: number; shell?: string; cwd?: string } = {},
  baseUrl = API_BASE,
): Promise<RemoteTerminalSessionInfo> {
  return (
    await requestAt(
      baseUrl,
      "/api/terminal/sessions",
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(opts),
      },
      "admin",
    )
  ).json();
}

export async function deleteTerminalSession(sessionId: string, baseUrl = API_BASE): Promise<void> {
  await requestAt(
    baseUrl,
    `/api/terminal/sessions/${encodeURIComponent(sessionId)}`,
    { method: "DELETE" },
    "admin",
  );
}

export function terminalWsUrl(
  opts: {
    target?: TerminalNodeTarget | null;
    baseUrl?: string;
    sessionId?: string | null;
    lastSeq?: number;
    cols?: number;
    rows?: number;
  } = {},
): string {
  return buildNodeTerminalWsUrl(opts.target, {
    sessionId: opts.sessionId,
    lastSeq: opts.lastSeq,
    cols: opts.cols,
    rows: opts.rows,
    apiBase: opts.baseUrl || API_BASE,
  });
}

/** URL for the integrated terminal WebSocket. The client sends the admin key as the first frame. */
export function terminalUrl(): string {
  return terminalWsUrl();
}

export interface SwarmTailEvent {
  seq: number;
  caller_identity?: string | null;
  tier?: "light" | "standard" | "heavy" | string | null;
  link_penalty?: string | null;
  timestamp_ms: number;
  kind: string;
  source_node: string;
  target_node: string;
  source_node_id?: string | null;
  target_node_id?: string | null;
  traffic_type?:
    | "inference"
    | "mcp_call"
    | "mcp_result"
    | "pipeline_handoff"
    | "critique_loop"
    | "failover"
    | string
    | null;
  model?: string | null;
  tool_name?: string | null;
  tool?: string | null;
  stage_id?: string | null;
  run_id?: string | null;
  status: string;
  exit_code?: number | null;
  latency_ms?: number | null;
  stdout?: string | null;
  stderr?: string | null;
  message?: string | null;
  /** W3C trace id of the request behind this event. */
  trace_id?: string | null;
  span_id?: string | null;
  /** True when the request hit a cross-session prefix-cache entry. */
  prefix_cache_hit?: boolean | null;
  ewma_ttft_ms?: number | null;
  ewma_tpot_ms?: number | null;
  thermal_penalty?: string | null;
}

export async function streamSwarmTail(
  onEvent: (event: SwarmTailEvent) => void,
  signal?: AbortSignal,
): Promise<void> {
  const res = await request("/api/swarm/tail", { signal }, pipelineAuthKind());
  if (!res.body) throw new ApiError(res.status, "no response body");
  const reader = res.body.getReader();
  const decoder = new TextDecoder();
  let buffer = "";
  const handle = (line: string) => {
    const match = line.match(/^data:\s*(.*)$/);
    if (!match || match[1] === "[DONE]") return;
    try {
      onEvent(JSON.parse(match[1]) as SwarmTailEvent);
    } catch {
      // ignore partial SSE line
    }
  };
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      buffer += decoder.decode(value, { stream: true });
      const lines = buffer.split("\n");
      buffer = lines.pop() ?? "";
      lines.forEach(handle);
    }
    buffer += decoder.decode();
    if (buffer) handle(buffer);
  } finally {
    reader.cancel().catch(() => {});
  }
}

export async function generateTerminalCommand(
  req: { prompt: string; os: string; shell: string; model: string },
  signal?: AbortSignal,
): Promise<string> {
  const system =
    `You generate a single safe, idiomatic shell command for ${req.os} (${req.shell}). ` +
    `Return ONLY the raw single-line command without markdown fences, backticks, comments, or explanation.`;
  const res = await request(
    "/v1/chat/completions",
    {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        model: req.model,
        stream: false,
        temperature: 0.1,
        max_tokens: 256,
        messages: [
          { role: "system", content: system },
          { role: "user", content: req.prompt },
        ],
      }),
      signal,
    },
    "gateway",
  );
  const json = await res.json();
  const content: string = json?.choices?.[0]?.message?.content ?? "";
  return extractShellCommand(content);
}
/**
 * Stream a chat completion, calling `onChunk` with each piece of assistant
 * text. SSE lines are buffered across chunk boundaries, so a token split
 * between two network reads is not lost.
 */
export async function chatCompletion(
  req: ChatRequest,
  onChunk: (text: string) => void,
  signal?: AbortSignal,
  onTelemetry?: (telemetry: ResponseTelemetry) => void,
): Promise<void> {
  const startedAt = performance.now();
  const res = await request("/v1/chat/completions", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ ...req, stream: true }),
    signal,
  });
  if (!res.body) throw new ApiError(res.status, "no response body");

  const nodeId = res.headers.get("x-swarm-node-id");
  const nodeName = res.headers.get("x-swarm-node-name");
  const traceId = res.headers.get("x-swarm-trace-id");
  let ttftMs: number | null = null;
  let tokensGenerated: number | null = null;

  const emit = (final: boolean) => {
    if (!onTelemetry) return;
    const totalDurationMs = Math.round(performance.now() - startedAt);
    const tokensPerSec =
      tokensGenerated != null && tokensGenerated > 0 && totalDurationMs > 0
        ? tokensGenerated / (totalDurationMs / 1000)
        : null;
    onTelemetry({
      scope: "direct",
      nodeId,
      nodeName,
      model: req.model,
      tokensGenerated,
      tokensPerSec,
      ttftMs,
      totalDurationMs,
      final,
      traceId,
    });
  };

  emit(false);
  const reader = res.body.getReader();
  const decoder = new TextDecoder();
  let buffer = "";
  const handle = (line: string) => {
    const match = line.match(/^data:\s*(.*)$/);
    if (!match || match[1] === "[DONE]") return;
    try {
      const parsed = JSON.parse(match[1]);
      const usageTokens = parsed?.usage?.completion_tokens;
      if (typeof usageTokens === "number") {
        tokensGenerated = usageTokens;
      }
      const content = parsed?.choices?.[0]?.delta?.content;
      if (content) {
        if (ttftMs === null) {
          ttftMs = Math.round(performance.now() - startedAt);
        }
        onChunk(content);
        emit(false);
      }
    } catch {
      // ignore malformed events
    }
  };
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      buffer += decoder.decode(value, { stream: true });
      const lines = buffer.split("\n");
      buffer = lines.pop() ?? "";
      lines.forEach(handle);
    }
    buffer += decoder.decode();
    if (buffer) handle(buffer);
    emit(true);
  } finally {
    reader.cancel().catch(() => {});
  }
}

export function formatGb(bytes: number | null | undefined): string {
  if (bytes == null || Number.isNaN(bytes)) return "—";
  const hundredths = Math.round((bytes * 100) / 1024 ** 3);
  return `${(hundredths / 100).toFixed(2)}gb`;
}

export function formatTemp(celsius: number | null | undefined): string {
  if (celsius == null || Number.isNaN(celsius)) return "—";
  return `${Math.round(celsius)}°`;
}

export function formatFan(rpm: number | null | undefined, percent: number | null | undefined): string {
  if (rpm != null && !Number.isNaN(rpm)) return `${Math.round(rpm)} rpm`;
  if (percent != null && !Number.isNaN(percent)) return `${Math.round(percent)}%`;
  return "—";
}

export function vramPercent(used: number | null | undefined, total: number | null | undefined): string {
  if (used == null || total == null || total === 0 || Number.isNaN(used) || Number.isNaN(total)) return "—";
  return `${Math.round((used / total) * 100)}%`;
}

// ---------------------------------------------------------------------------
// Tailscale Discovery, Drain, Node Settings, Live Verification & Pipelines
// ---------------------------------------------------------------------------

export interface TailscaleDiscoveryResult {
  available: boolean;
  error: string | null;
  total_candidates: number;
  discovered: string[];
}

export async function discoverTailscalePeers(): Promise<TailscaleDiscoveryResult> {
  return (await request("/api/nodes/discover-tailscale", { method: "POST" }, "admin")).json();
}

export async function toggleNodeDrain(nodeId: string, draining: boolean): Promise<NodeInfo> {
  return (
    await request(
      `/api/nodes/${encodeURIComponent(nodeId)}/drain`,
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ draining }),
      },
      "admin",
    )
  ).json();
}

export async function updateNodeSettings(
  nodeId: string,
  patch: {
    roles?: string[];
    pinned_models?: string[];
    lock_loaded_model?: boolean;
    mcp_allowlist?: string[];
    mcp_denylist?: string[];
    draining?: boolean;
    max_concurrency?: number;
  },
): Promise<NodeInfo> {
  return (
    await request(
      `/api/nodes/${encodeURIComponent(nodeId)}/settings`,
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(patch),
      },
      "admin",
    )
  ).json();
}

export interface NodeProbeResult {
  ok: boolean;
  node_id: string;
  node_name: string;
  model: string | null;
  latency_ms: number;
  tokens_per_sec: number | null;
  output: string;
  error: string | null;
}

export async function testNodeInference(
  nodeId: string,
  prompt?: string,
  model?: string,
): Promise<NodeProbeResult> {
  return (
    await request(
      `/api/nodes/${encodeURIComponent(nodeId)}/test-inference`,
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ prompt, model }),
      },
      "admin",
    )
  ).json();
}

export interface FanoutTestResponse {
  prompt: string;
  tested_nodes: number;
  results: NodeProbeResult[];
}

export async function testMultiNodeFanout(
  prompt: string,
  model?: string,
): Promise<FanoutTestResponse> {
  return (
    await request(
      "/api/nodes/test-fanout",
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ prompt, model }),
      },
      "admin",
    )
  ).json();
}

export async function listSwarmMcpTools(): Promise<{ tools: McpToolInfo[]; pending_approvals: unknown[] }> {
  return (await request("/api/mcp/registry", {}, "admin")).json();
}

/** Configured external MCP upstreams on this node, with live health. */
export async function listMcpUpstreams(): Promise<{ node_id: string; upstreams: McpUpstreamStatus[] }> {
  return (await request("/api/mcp/upstreams", {}, "admin")).json();
}

/** Force a re-probe and tool-catalog refresh for one upstream. */
export async function refreshMcpUpstream(name: string): Promise<{ upstream: McpUpstreamStatus }> {
  return (
    await request(
      `/api/mcp/upstreams/${encodeURIComponent(name)}/refresh`,
      { method: "POST" },
      "admin",
    )
  ).json();
}

/** Runtime role of this node in the swarm. */
export type NodeMode = "coordinator" | "worker";

/** A peer that already advertises coordinator mode. */
export interface NodeRolePeer {
  node_id: string;
  name: string;
  hostname?: string;
  tailscale_ip?: string | null;
}

/** Live role state returned by `GET /api/node/role`. */
export interface NodeRoleState {
  mode: NodeMode;
  active_coordinators: NodeRolePeer[];
  in_flight_requests: number;
  active_pipelines: number;
  persisted: boolean;
}

/** Typed `409` payload when a role change needs `force: true`. */
export interface NodeRoleConflict {
  conflict: "split_brain" | "in_flight";
  message: string;
  peer?: NodeRolePeer | null;
  in_flight_requests?: number;
  active_pipelines?: number;
  role?: NodeRoleState;
}

/** One step of a guided coordinator handoff. */
export interface HandoffStep {
  step: string;
  status: "ok" | "warn" | "failed" | "skipped" | string;
  detail: string;
}

export interface HandoffResult {
  ok: boolean;
  from: NodeRolePeer | null;
  to: NodeRolePeer | null;
  steps: HandoffStep[];
  observed: NodeRoleState | null;
}

/** Move coordinator work from this node to `nodeId`, with a step log. */
export async function handoffToNode(nodeId: string, force = false): Promise<HandoffResult> {
  return (
    await request(
      `/api/nodes/${encodeURIComponent(nodeId)}/handoff`,
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ force }),
      },
      "admin",
    )
  ).json();
}

/** Change the role of another node through the local coordinator. */
export async function setNodeRoleOn(
  nodeId: string,
  mode: NodeMode,
  force = false,
): Promise<NodeRoleState> {
  return (
    await request(
      `/api/nodes/${encodeURIComponent(nodeId)}/role`,
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ mode, force }),
      },
      "admin",
    )
  ).json();
}

/** One short non-streaming prompt, for the first-run check. */
export async function testPrompt(prompt: string, model = ""): Promise<{
  text: string;
  node_id: string | null;
  node_name: string | null;
  trace_id: string | null;
}> {
  const res = await request("/v1/chat/completions", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      model,
      messages: [{ role: "user", content: prompt }],
      stream: false,
      max_tokens: 64,
    }),
  });
  const payload = (await res.json()) as {
    choices?: { message?: { content?: string } }[];
  };
  return {
    text: payload.choices?.[0]?.message?.content ?? "",
    node_id: res.headers.get("x-swarm-node-id"),
    node_name: res.headers.get("x-swarm-node-name"),
    trace_id: res.headers.get("x-swarm-trace-id"),
  };
}

export async function getNodeRole(): Promise<NodeRoleState> {
  return (await request("/api/node/role", {}, "admin")).json();
}

export async function setNodeRole(mode: NodeMode, force = false): Promise<NodeRoleState> {
  return (
    await request(
      "/api/node/role",
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ mode, force }),
      },
      "admin",
    )
  ).json();
}

/** Swarm-wide read-only kill switch for MCP tool execution. */
export interface McpLockdownState {
  engaged: boolean;
  read_only_allowed: boolean;
  inference_allowed: boolean;
  blocked_tiers: string[];
}

export async function getMcpLockdown(): Promise<McpLockdownState> {
  return (await request("/api/mcp/lockdown", {}, "admin")).json();
}

export async function setMcpLockdown(engaged: boolean): Promise<McpLockdownState> {
  return (
    await request(
      "/api/mcp/lockdown",
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ engaged }),
      },
      "admin",
    )
  ).json();
}

/** Result of asking a healthy warm peer to root-cause a node's telemetry window. */
export interface TriageReport {
  node_id: string;
  node_name: string;
  advisor_node: string;
  advisor_node_id: string;
  hypothesis: string;
  command: string;
  sample_count: number;
  window_ms: number;
}

/** Needs the admin key. The advisor runs a real model on another node. */
export async function requestNodeTriage(nodeId: string, model?: string): Promise<TriageReport> {
  return (
    await request(
      `/api/nodes/${encodeURIComponent(nodeId)}/triage`,
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(model ? { model } : {}),
      },
      "admin",
    )
  ).json();
}

export async function resolveMcpApproval(approvalId: string, approved: boolean): Promise<void> {
  await request(
    `/api/mcp/approvals/${encodeURIComponent(approvalId)}`,
    {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ approved }),
    },
    pipelineAuthKind(),
  );
}

export interface PipelineStageSpec {
  stage_id: string;
  role: string;
  preferred_model?: string | null;
  required_mcp_tools?: string[];
  required_os?: string | null;
  system_prompt: string;
  input_template: string;
  timeout_ms: number;
  max_tokens: number;
  loop_back_to?: string | null;
  max_iterations?: number | null;
}

export interface PipelineSpec {
  name: string;
  max_iterations: number;
  require_approval_for_mutating?: boolean;
  strict_roles?: boolean;
  stages: (PipelineStageSpec | { group_id: string; parallel: PipelineStageSpec[] })[];
}

export interface MissingCapability {
  stage_id: string;
  kind: string;
  detail: string;
}

export interface PreflightReport {
  ok: boolean;
  checked_nodes: number;
  eligible_nodes: number;
  missing_capabilities: MissingCapability[];
  stage_assignments: Record<string, string>;
}

export interface PipelineEventPayload {
  event: string;
  run_id: string;
  ok?: boolean;
  checked_nodes?: number;
  eligible_nodes?: number;
  missing_capabilities?: MissingCapability[];
  stage_assignments?: Record<string, string>;
  name?: string;
  max_iterations?: number;
  stage_id?: string;
  role?: string;
  node_id?: string;
  node_name?: string;
  model?: string;
  affinity_hit?: boolean;
  iteration?: number;
  tool?: string;
  target_node_id?: string;
  permission_tier?: string;
  approval_id?: string;
  args?: unknown;
  latency_ms?: number;
  output?: string;
  truncated?: boolean;
  delta?: string;
  from_stage_id?: string;
  to_stage_id?: string;
  reason?: string;
  failed_node_id?: string;
  new_node_id?: string | null;
  loop_limit_reached?: boolean;
  final_artifact?: {
    stage_id: string;
    node_name: string;
    model: string;
    output: string;
  } | null;
  trace_id?: string | null;
  error?: string | null;
}

function pipelineAuthKind(): AuthKind {
  return getApiKey() ? "gateway" : getAdminKey() ? "admin" : "none";
}

export async function getPipelinePresets(): Promise<PipelineSpec[]> {
  const body = await (await request("/api/pipelines/presets", {}, pipelineAuthKind())).json();
  return (body.presets ?? []) as PipelineSpec[];
}

export async function preflightPipeline(
  specOrText: { spec?: PipelineSpec; spec_text?: string },
): Promise<PreflightReport> {
  return (
    await request(
      "/api/pipelines/preflight",
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(specOrText),
      },
      pipelineAuthKind(),
    )
  ).json();
}

export interface TraceSummary {
  trace_id: string;
  root_name: string;
  started_at_ms: number;
  duration_ms: number;
  span_count: number;
  status: string;
  node_id: string | null;
  caller_identity: string | null;
}

/** One span of a stored trace. `start_ms` is relative to the trace start. */
export interface TraceSpan {
  trace_id: string;
  span_id: string;
  parent_span_id: string | null;
  name: string;
  node_id: string | null;
  caller_identity: string | null;
  status: string;
  start_ms: number;
  duration_ms: number;
  attributes?: unknown;
}

export interface TraceListResponse {
  traces: TraceSummary[];
  total: number;
  limit: number;
  offset: number;
}

export interface TraceQuery {
  limit?: number;
  offset?: number;
  node_id?: string;
  status?: string;
}

function traceQueryString(params: TraceQuery): string {
  const search = new URLSearchParams();
  if (params.limit != null) search.set("limit", String(params.limit));
  if (params.offset != null) search.set("offset", String(params.offset));
  if (params.node_id) search.set("node_id", params.node_id);
  if (params.status) search.set("status", params.status);
  const qs = search.toString();
  return qs ? `?${qs}` : "";
}

export async function listTraces(params: TraceQuery = {}): Promise<TraceListResponse> {
  return (await request(`/api/traces${traceQueryString(params)}`, {}, "admin")).json();
}

export async function listSlowTraces(limit = 20): Promise<TraceListResponse> {
  const qs = new URLSearchParams({ limit: String(limit) });
  return (await request(`/api/traces/slow?${qs.toString()}`, {}, "admin")).json();
}

export async function getTrace(traceId: string): Promise<{ trace_id: string; spans: TraceSpan[] }> {
  return (
    await request(`/api/traces/${encodeURIComponent(traceId)}`, {}, "admin")
  ).json();
}

export type AssimilateState = "idle" | "draining" | "launching_rpc" | "active" | "releasing";

export interface AssimilateWorkerStatus {
  node_id: string;
  name: string;
  rpc_addr: string | null;
  launched: boolean;
  error: string | null;
}

export interface AssimilateStatus {
  state: AssimilateState;
  model: string | null;
  coordinator_node_id: string | null;
  pooled_vram_bytes: number;
  free_vram_bytes: number;
  started_at_ms: number | null;
  idle_deadline_ms: number | null;
  workers: AssimilateWorkerStatus[];
  model_ready: boolean;
}

export interface AssimilateCheck {
  check: string;
  ok: boolean;
  detail: string;
}

export interface AssimilateRefusalBody {
  refused: true;
  reason: string;
  checks: AssimilateCheck[];
}

/** A pre-flight refusal. `checks` lists every gate and why it failed. */
export class AssimilateRefusedError extends ApiError {
  checks: AssimilateCheck[];
  constructor(message: string, checks: AssimilateCheck[]) {
    super(409, message, "assimilate_refused");
    this.checks = checks;
  }
}

export interface AssimilateRequest {
  model: string;
  model_path?: string | null;
  workers: string[];
  idle_timeout_secs?: number | null;
}

export async function assimilateStatus(): Promise<AssimilateStatus> {
  const body = await (await request("/api/swarm/assimilate/status", {}, "admin")).json();
  return body.status as AssimilateStatus;
}

export async function startAssimilate(req: AssimilateRequest): Promise<AssimilateStatus> {
  const res = await fetch(`${API_BASE}/api/swarm/assimilate`, {
    method: "POST",
    headers: withAuth("admin", { "Content-Type": "application/json" }),
    body: JSON.stringify(req),
  });
  const text = await res.text().catch(() => "");
  let body: unknown = null;
  try {
    body = text ? JSON.parse(text) : null;
  } catch {
    body = null;
  }
  if (res.status === 409) {
    const refusal = body as AssimilateRefusalBody | null;
    throw new AssimilateRefusedError(
      refusal?.reason ?? "Assimilation refused by pre-flight checks",
      refusal?.checks ?? [],
    );
  }
  if (!res.ok) {
    const message =
      (body as { error?: { message?: string } } | null)?.error?.message ??
      text ??
      `HTTP ${res.status}`;
    throw new ApiError(res.status, message || `HTTP ${res.status}`);
  }
  return (body as { status: AssimilateStatus }).status;
}

export async function releaseAssimilate(): Promise<AssimilateStatus> {
  const body = await (
    await request("/api/swarm/assimilate/release", { method: "POST" }, "admin")
  ).json();
  return body.status as AssimilateStatus;
}

export type McpTaskState = "queued" | "running" | "completed" | "failed" | "cancelled";

export interface McpTaskSnapshot {
  task_id: string;
  tool: string;
  node_id: string;
  state: McpTaskState;
  created_at_ms: number;
  started_at_ms: number | null;
  finished_at_ms: number | null;
  exit_code: number | null;
  stdout: string;
  stderr: string;
  progress: number | null;
  error: string | null;
}

export async function listMcpTasks(): Promise<McpTaskSnapshot[]> {
  const body = await (await request("/api/mcp/tasks", {}, "admin")).json();
  return (body.tasks ?? []) as McpTaskSnapshot[];
}

export async function getMcpTask(taskId: string): Promise<McpTaskSnapshot> {
  return (
    await request(`/api/mcp/tasks/${encodeURIComponent(taskId)}`, {}, "admin")
  ).json();
}

export async function cancelMcpTask(
  taskId: string,
): Promise<{ cancelled: boolean; task: McpTaskSnapshot }> {
  return (
    await request(`/api/mcp/tasks/${encodeURIComponent(taskId)}`, { method: "DELETE" }, "admin")
  ).json();
}

export async function runMcpTask(req: {
  tool: string;
  args: unknown;
  node_id?: string | null;
  timeout_ms?: number | null;
}): Promise<McpTaskSnapshot> {
  const body = await (
    await request(
      "/api/mcp/tasks",
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(req),
      },
      "admin",
    )
  ).json();
  return body.task as McpTaskSnapshot;
}

export async function invalidateMcpCatalog(scope?: string | null): Promise<number> {
  const body = await (
    await request(
      "/api/mcp/cache/invalidate",
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ scope: scope ?? null }),
      },
      "admin",
    )
  ).json();
  return Number(body.invalidated ?? 0);
}

export async function runPipelineStream(
  payload: { prompt: string; spec?: PipelineSpec; spec_text?: string },
  onEvent: (event: PipelineEventPayload) => void,
  signal?: AbortSignal,
): Promise<void> {
  const res = await request(
    "/api/pipelines/run",
    {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ ...payload, stream: true }),
      signal,
    },
    pipelineAuthKind(),
  );
  if (!res.body) throw new ApiError(res.status, "no response body");
  const reader = res.body.getReader();
  const decoder = new TextDecoder();
  let buffer = "";
  const handle = (line: string) => {
    const match = line.match(/^data:\s*(.*)$/);
    if (!match || match[1] === "[DONE]") return;
    try {
      onEvent(JSON.parse(match[1]) as PipelineEventPayload);
    } catch {
      // ignore partial SSE line
    }
  };
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      buffer += decoder.decode(value, { stream: true });
      const lines = buffer.split("\n");
      buffer = lines.pop() ?? "";
      lines.forEach(handle);
    }
    buffer += decoder.decode();
    if (buffer) handle(buffer);
  } finally {
    reader.cancel().catch(() => {});
  }
}

export interface StoredMessageApi {
  role: string;
  content: string;
  images?: string[];
  metadata?: Record<string, unknown> | null;
  created_at?: number;
}

export interface StoredConversationApi {
  id: string;
  title: string;
  title_edited: boolean;
  pinned: boolean;
  meta?: unknown;
  compaction_summary?: string | null;
  compacted_count: number;
  version: number;
  created_at: number;
  updated_at: number;
  messages: StoredMessageApi[];
}

export interface ContextBudgetResponse {
  model: string | null;
  model_context_limit: number | null;
  model_loaded: boolean;
  model_memory_bytes: number | null;
  adaptive_context_budget: number | null;
  pressure_level: "normal" | "warning" | "high" | "critical";
  is_small_gpu: boolean;
  vram_total_bytes: number | null;
  vram_used_bytes: number | null;
  vram_free_bytes: number | null;
  vram_safety_margin_bytes: number;
  kv_bytes_per_token: number;
  ram_total_bytes: number | null;
  ram_available_bytes: number | null;
  ram_pressure: boolean;
  active_requests: number;
  active_workflows: number;
  note: string | null;
}

export async function listConversationsApi(): Promise<StoredConversationApi[]> {
  const body = await (await request("/api/conversations", {}, pipelineAuthKind())).json();
  return (body.conversations ?? []) as StoredConversationApi[];
}

export async function getConversationApi(id: string): Promise<StoredConversationApi> {
  return (await request(`/api/conversations/${encodeURIComponent(id)}`, {}, pipelineAuthKind())).json();
}

export async function upsertConversationApi(
  conv: Omit<StoredConversationApi, "version"> & { version?: number; expected_version?: number },
): Promise<StoredConversationApi> {
  const res = await fetch(`${API_BASE}/api/conversations/${encodeURIComponent(conv.id)}`, {
    method: "PUT",
    headers: withAuth(pipelineAuthKind(), { "Content-Type": "application/json" }),
    body: JSON.stringify(conv),
  });
  if (res.status === 409) {
    const body = await res.json().catch(() => ({}));
    const err = new ApiError(409, body?.error?.message ?? "version conflict", "version_conflict");
    (err as ApiError & { current?: StoredConversationApi }).current = body?.current;
    throw err;
  }
  if (!res.ok) {
    const text = await res.text().catch(() => "");
    throw new ApiError(res.status, text || `HTTP ${res.status}`);
  }
  return res.json();
}

export async function deleteConversationApi(id: string): Promise<void> {
  await request(`/api/conversations/${encodeURIComponent(id)}`, { method: "DELETE" }, pipelineAuthKind());
}

export async function clearConversationsApi(): Promise<void> {
  await request("/api/conversations", { method: "DELETE" }, pipelineAuthKind());
}

export async function compactConversationApi(
  id: string,
  opts: { model?: string; preserve_recent?: number; expected_version?: number } = {},
): Promise<StoredConversationApi> {
  return (
    await request(
      `/api/conversations/${encodeURIComponent(id)}/compact`,
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(opts),
      },
      pipelineAuthKind(),
    )
  ).json();
}

export async function getContextBudget(model?: string): Promise<ContextBudgetResponse> {
  const qs = model ? `?model=${encodeURIComponent(model)}` : "";
  return (await request(`/api/context/budget${qs}`, {}, pipelineAuthKind())).json();
}


