// Pure helpers for the external MCP upstream health UI.
import type { McpToolInfo, McpUpstreamState, McpUpstreamStatus } from "./api.ts";

export type UpstreamTone = "success" | "warning" | "destructive";

/** Map an upstream health state to a semantic tone used by theme tokens. */
export function upstreamStateTone(state: McpUpstreamState | string): UpstreamTone {
  switch (state) {
    case "healthy":
      return "success";
    case "degraded":
    case "half_open":
      return "warning";
    default:
      return "destructive";
  }
}

/** Human label for an upstream health state. */
export function upstreamStateLabel(state: McpUpstreamState | string): string {
  switch (state) {
    case "healthy":
      return "Healthy";
    case "degraded":
      return "Degraded";
    case "half_open":
      return "Probing";
    default:
      return "Unavailable";
  }
}

/** Show the negotiated transport when `auto` resolved one. */
export function transportLabel(transport: string, active: string | null | undefined): string {
  const configured = (transport || "auto").trim();
  const used = (active ?? "").trim();
  if (!used || used === configured) return configured;
  return `${configured} -> ${used}`;
}

/** One-line counts for the upstream section header. */
export function summarizeUpstreams(upstreams: McpUpstreamStatus[]): {
  healthy: number;
  degraded: number;
  unavailable: number;
  tools: number;
} {
  let healthy = 0;
  let degraded = 0;
  let unavailable = 0;
  let tools = 0;
  for (const upstream of upstreams) {
    const tone = upstreamStateTone(upstream.state);
    if (tone === "success") healthy += 1;
    else if (tone === "warning") degraded += 1;
    else unavailable += 1;
    tools += upstream.tool_count;
  }
  return { healthy, degraded, unavailable, tools };
}

/** Collapse whitespace and cut a long error to a tooltip-friendly length. */
export function truncateError(error: string | null | undefined, max = 80): string {
  const text = (error ?? "").replace(/\s+/g, " ").trim();
  if (text.length <= max) return text;
  return `${text.slice(0, Math.max(0, max - 1)).trimEnd()}…`;
}

/** Replace one upstream status by name, keep the order, append new entries. */
export function mergeUpstreamStatus(
  list: McpUpstreamStatus[],
  next: McpUpstreamStatus,
): McpUpstreamStatus[] {
  const index = list.findIndex((u) => u.name === next.name);
  if (index === -1) return [...list, next];
  const copy = list.slice();
  copy[index] = next;
  return copy;
}

/** Badge text for a tool served by an external upstream. */
export function upstreamToolBadge(tool: Pick<McpToolInfo, "upstream" | "permission_tier">): string | null {
  const upstream = (tool.upstream ?? "").trim();
  if (!upstream) return null;
  return `${upstream} · ${tool.permission_tier}`;
}
