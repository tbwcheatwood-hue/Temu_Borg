// Live chat run shared by the right composer dock and the center Chat Output
// tab. AssistantPanel owns the network request; this module only mirrors the
// state, so closing Chat Output never cancels the run.
import { useSyncExternalStore } from "react";
import type { ChatMessage, ToolCardItem } from "./api";

export interface ChatTimelineStep {
  id: string;
  label: string;
  node: string;
  ms?: number;
  pending: boolean;
}

export interface ChatSnapshot {
  conversationId: string;
  conversationTitle: string;
  messages: ChatMessage[];
  output: string;
  busy: boolean;
  error: string;
  toolCards: ToolCardItem[];
  timeline: ChatTimelineStep[];
  stages: { id: string; role?: string; status?: string }[];
  updatedAt: number;
}

const EMPTY: ChatSnapshot = {
  conversationId: "",
  conversationTitle: "Chat",
  messages: [],
  output: "",
  busy: false,
  error: "",
  toolCards: [],
  timeline: [],
  stages: [],
  updatedAt: 0,
};

let snapshot: ChatSnapshot = EMPTY;
const listeners = new Set<() => void>();

export function publishChatSnapshot(next: Omit<ChatSnapshot, "updatedAt">): void {
  const prev = snapshot;
  const same =
    prev.conversationId === next.conversationId &&
    prev.messages === next.messages &&
    prev.output === next.output &&
    prev.busy === next.busy &&
    prev.error === next.error &&
    prev.toolCards === next.toolCards &&
    prev.timeline === next.timeline &&
    prev.stages === next.stages;
  if (same) return;
  snapshot = { ...next, updatedAt: Date.now() };
  for (const listener of listeners) listener();
}

export function getChatSnapshot(): ChatSnapshot {
  return snapshot;
}

export function subscribeChat(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

export function useChatRuntime(): ChatSnapshot {
  return useSyncExternalStore(subscribeChat, getChatSnapshot, () => EMPTY);
}
