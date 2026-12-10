// Pure helpers for the first-run guide (no DOM/React).

import type { Health, NodeInfo } from "./api.ts";

export const ONBOARDING_KEY = "lm-swarm.onboarding.done";
export const ADVANCED_KEY = "lm-swarm.advanced.unlocked";

export interface OnboardingFacts {
  daemonUp: boolean;
  backendStatus: string;
  models: string[];
  nodes: NodeInfo[];
  peers: number;
  pendingPeers: NodeInfo[];
  hasAdminKey: boolean;
  hasGatewayKey: boolean;
}

export type OnboardingStepStatus = "ok" | "todo" | "blocked";

export interface OnboardingStep {
  id: string;
  label: string;
  status: OnboardingStepStatus;
  detail: string;
}

export function deriveFacts(
  health: Health | null,
  nodes: NodeInfo[],
  hasAdminKey: boolean,
  hasGatewayKey: boolean,
  error?: string,
): OnboardingFacts {
  const selfId = health?.node_id ?? "";
  const peers = nodes.filter((node) => !node.self && node.node_id !== selfId);
  return {
    daemonUp: Boolean(health) && !error,
    backendStatus: health?.inference_backend?.status ?? "unknown",
    models: health?.inference_backend?.loaded_models ?? [],
    nodes,
    peers: peers.length,
    pendingPeers: peers.filter((node) => (node.trust ?? "").toLowerCase() !== "trusted"),
    hasAdminKey,
    hasGatewayKey,
  };
}

/** The next action a person should take, or null when every core step is done. */
export function nextStepText(facts: OnboardingFacts): string | null {
  if (!facts.daemonUp) {
    return "Start the daemon: services/install.sh --user, then check GET /health on port 8080.";
  }
  if (!facts.hasGatewayKey) {
    return "Set the gateway key in the header so chat and the test prompt can run.";
  }
  if (facts.backendStatus !== "online") {
    return "Start LM Studio or Ollama locally, then point node.inference_url at it.";
  }
  if (facts.models.length === 0) {
    return "Load one model in LM Studio or Ollama; the swarm cannot route without it.";
  }
  if (!facts.hasAdminKey) {
    return "Set the admin key in the header to discover and approve a second node.";
  }
  if (facts.pendingPeers.length > 0) {
    return `Approve ${facts.pendingPeers[0]?.name ?? "the waiting peer"} in the Nodes panel; discovery alone never grants trust.`;
  }
  if (facts.peers === 0) {
    return "Add a second rig with the install command and --share lan, then wait for it in the Nodes panel.";
  }
  return null;
}

export function onboardingSteps(facts: OnboardingFacts): OnboardingStep[] {
  const daemon: OnboardingStep = {
    id: "daemon",
    label: "Daemon reachable",
    status: facts.daemonUp ? "ok" : "blocked",
    detail: facts.daemonUp ? "GET /health answered." : "No answer from this daemon.",
  };
  const backend: OnboardingStep = {
    id: "backend",
    label: "Local model backend",
    status: facts.backendStatus === "online" ? "ok" : "todo",
    detail:
      facts.backendStatus === "online"
        ? "LM Studio or Ollama is online."
        : "Start LM Studio or Ollama and set the inference URL.",
  };
  const model: OnboardingStep = {
    id: "model",
    label: "Model loaded",
    status: facts.models.length > 0 ? "ok" : "todo",
    detail:
      facts.models.length > 0
        ? `${facts.models.length} model(s): ${facts.models.slice(0, 2).join(", ")}`
        : "Load one model in the backend.",
  };
  const peer: OnboardingStep = {
    id: "peer",
    label: "Second node approved",
    status: facts.peers > 0 && facts.pendingPeers.length === 0 ? "ok" : "todo",
    detail:
      facts.pendingPeers.length > 0
        ? `${facts.pendingPeers.length} peer(s) wait for approval.`
        : facts.peers > 0
          ? `${facts.peers} trusted peer(s).`
          : "No second node yet.",
  };
  const test: OnboardingStep = {
    id: "prompt",
    label: "Test prompt",
    status: facts.peers > 0 && facts.models.length > 0 ? "todo" : "blocked",
    detail:
      facts.peers > 0 && facts.models.length > 0
        ? "Send a prompt and check which node served it."
        : "Needs a loaded model and a trusted peer first.",
  };
  return [daemon, backend, model, peer, test];
}

export function onboardingComplete(facts: OnboardingFacts): boolean {
  return nextStepText(facts) === null;
}
