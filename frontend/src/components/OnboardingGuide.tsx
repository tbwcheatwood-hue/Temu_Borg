import { useCallback, useEffect, useMemo, useState } from "react";
import {
  getAdminKey,
  getApiKey,
  health,
  listNodes,
  testPrompt,
  type Health,
  type NodeInfo,
} from "../lib/api";
import {
  deriveFacts,
  nextStepText,
  onboardingSteps,
  type OnboardingFacts,
} from "../lib/onboardingHelpers";

interface OnboardingGuideProps {
  onOpenNodes: () => void;
  onDone: () => void;
}

/** First-run only. Every value comes from the daemon; nothing is invented. */
export function OnboardingGuide({ onOpenNodes, onDone }: OnboardingGuideProps) {
  const [facts, setFacts] = useState<OnboardingFacts | null>(null);
  const [error, setError] = useState("");
  const [promptText, setPromptText] = useState("");
  const [promptBusy, setPromptBusy] = useState(false);
  const [promptResult, setPromptResult] = useState<{
    text: string;
    node_name: string | null;
  } | null>(null);
  const hasAdminKey = Boolean(getAdminKey());
  const hasGatewayKey = Boolean(getApiKey());

  const load = useCallback(async () => {
    let healthValue: Health | null = null;
    let nodes: NodeInfo[] = [];
    let failure = "";
    try {
      healthValue = await health();
    } catch (e) {
      failure = e instanceof Error ? e.message : String(e);
    }
    if (!failure && hasAdminKey) {
      try {
        nodes = await listNodes();
      } catch (e) {
        failure = e instanceof Error ? e.message : String(e);
      }
    }
    setFacts(deriveFacts(healthValue, nodes, hasAdminKey, hasGatewayKey, failure));
    setError(failure);
  }, [hasAdminKey, hasGatewayKey]);

  useEffect(() => {
    void load();
    const timer = window.setInterval(() => void load(), 5_000);
    return () => window.clearInterval(timer);
  }, [load]);

  const steps = useMemo(() => (facts ? onboardingSteps(facts) : []), [facts]);
  const next = facts ? nextStepText(facts) : null;
  const selfModel = facts?.nodes.find((node) => node.self)?.models?.[0]?.id ?? "";

  const sendPrompt = async () => {
    setPromptBusy(true);
    try {
      const res = await testPrompt(
        promptText.trim() || "Reply with one short sentence about the Swarm.",
        selfModel,
      );
      setPromptResult({ text: res.text, node_name: res.node_name });
    } catch (e) {
      setPromptResult({
        text: e instanceof Error ? e.message : String(e),
        node_name: null,
      });
    } finally {
      setPromptBusy(false);
    }
  };

  return (
    <div className="fixed inset-x-3 bottom-3 z-40 mx-auto max-w-3xl rounded-lg border border-border-strong bg-panel shadow-2xl text-xs">
      <div className="flex items-center gap-2 border-b border-border px-4 py-2.5">
        <span className="led-dot led-dot-accent" aria-hidden="true" />
        <h2 className="text-sm font-semibold text-foreground">Set up your two-node swarm</h2>
        <span className="pill px-1.5 py-0 text-[9px] border-border text-muted">first run</span>
        <button
          type="button"
          onClick={onDone}
          className="btn ml-auto px-2 py-0.5 text-[10px]"
        >
          Skip · I know this
        </button>
      </div>
      <div className="grid gap-3 px-4 py-3 sm:grid-cols-2">
        <div className="space-y-1.5">
          {steps.map((step) => {
            const tone =
              step.status === "ok" ? "success" : step.status === "blocked" ? "danger" : "warning";
            return (
              <div
                key={step.id}
                className="flex items-start gap-2 rounded border border-border/70 bg-recessed/60 px-2 py-1.5"
              >
                <span className={`led-dot led-dot-${tone === "success" ? "success" : tone === "warning" ? "warn" : "danger"} mt-1`} />
                <div className="min-w-0">
                  <div className="font-medium text-foreground">{step.label}</div>
                  <div className="text-[10px] text-muted break-words">{step.detail}</div>
                </div>
              </div>
            );
          })}
          {error && (
            <p className="text-[10px] text-destructive break-words">Daemon error: {error}</p>
          )}
        </div>
        <div className="space-y-2">
          <div className="rounded border border-border/70 bg-elevated/50 px-2 py-2">
            <div className="text-[10px] uppercase tracking-wider text-muted">Next step</div>
            <p className="mt-1 text-foreground">
              {next ?? "All core steps are ready. Send a test prompt to confirm routing."}
            </p>
            {facts && facts.pendingPeers.length > 0 && (
              <button type="button" className="btn mt-2 px-2 py-0.5 text-[10px]" onClick={onOpenNodes}>
                Open Nodes to approve
              </button>
            )}
          </div>
          <div className="rounded border border-border/70 bg-elevated/50 px-2 py-2">
            <div className="text-[10px] uppercase tracking-wider text-muted">Test prompt</div>
            <div className="mt-1 flex gap-1">
              <input
                value={promptText}
                onChange={(event) => setPromptText(event.target.value)}
                placeholder="One short prompt"
                className="field flex-1 px-2 py-1 text-[11px]"
              />
              <button
                type="button"
                className="btn btn-primary px-2 py-0.5 text-[10px]"
                disabled={promptBusy || !hasGatewayKey}
                onClick={() => void sendPrompt()}
              >
                {promptBusy ? "Sending…" : "Send"}
              </button>
            </div>
            {promptResult && (
              <p className="mt-1 text-[10px] text-muted break-words">
                {promptResult.node_name
                  ? `Served by ${promptResult.node_name}. `
                  : ""}
                {promptResult.text || "(empty reply)"}
              </p>
            )}
            {!hasGatewayKey && (
              <p className="mt-1 text-[10px] text-warning">Set the gateway key in the header first.</p>
            )}
          </div>
          <p className="text-[10px] text-muted">
            Fresh installs listen on 127.0.0.1 only. To share, rerun the installer with{" "}
            <code className="kbd-cap">--share lan</code> or{" "}
            <code className="kbd-cap">--share tailscale</code>. Discovery never grants trust.
          </p>
          <button type="button" className="btn px-2 py-1 text-[10px]" onClick={onOpenNodes}>
            Open Nodes
          </button>
        </div>
      </div>
      <div className="border-t border-border px-4 py-2 text-right">
        <button type="button" className="btn px-3 py-1 text-[11px]" onClick={onDone}>
          Done
        </button>
      </div>
    </div>
  );
}
