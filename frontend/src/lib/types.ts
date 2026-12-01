export interface GpuInfo {
  index: number;
  vendor: "nvidia" | "amd" | "intel" | "apple" | "unknown";
  name?: string;
  vramUsedBytes?: number;
  vramTotalBytes?: number;
  utilizationPercent?: number;
  temperatureC?: number;
  memoryType?: "discrete" | "unified";
}

export interface HardwareSnapshot {
  cpuUtilizationPercent?: number;
  ramUsedBytes?: number;
  ramTotalBytes?: number;
  gpus: GpuInfo[];
  uptimeSeconds?: number;
}

export interface LinkSample {
  peerNodeId: string;
  latencyMs: number;
  bandwidthMbps: number;
  class: "10GbE" | "2.5GbE" | "1GbE" | "Wi-Fi" | "other";
}

export interface InferenceSample {
  tokensPerSec?: number;
  queueDepth?: number;
  activeRequests?: number;
  activeModel?: string;
  loadState?: string;
}

export interface TelemetrySample {
  nodeId: string;
  timestamp: number;
  hardware: HardwareSnapshot;
  link?: LinkSample;
  inference?: InferenceSample;
  trust?: string;
  online?: boolean;
  roles?: string[];
  healthScore?: number;
}

export interface NodeInfo {
  id: string;
  name: string;
  os: string;
  arch: string;
  trust: string;
  online: boolean;
  hardware?: HardwareSnapshot;
  link?: LinkSample;
  roles: string[];
  model?: string;
  loadState: string;
  queueDepth: number;
  tokensPerSec: number;
  healthScore: number;
}

export interface ChatMessage {
  role: string;
  content: string;
}

export interface ChatRequest {
  model: string;
  messages: ChatMessage[];
  stream?: boolean;
  temperature?: number;
  max_tokens?: number;
}
