import { useCallback, useEffect, useState } from "react";
import {
  ApiError,
  chatCompletion,
  endpointUrl,
  getApiKey,
  health,
  listModels,
  listNodes,
  setApiKey,
  setTrust,
  type ModelInfo,
  type NodeInfo,
} from "./lib/api";

const AUTO_MODEL = "(auto: first loaded)";

export default function App() {
  const [apiKey, setApiKeyState] = useState(getApiKey);
  const [status, setStatus] = useState("checking…");
  const [models, setModels] = useState<ModelInfo[]>([]);
  const [nodes, setNodes] = useState<NodeInfo[] | null>(null);
  const [model, setModel] = useState(AUTO_MODEL);
  const [prompt, setPrompt] = useState("");
  const [output, setOutput] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");

  const refreshModels = useCallback(async () => {
    try {
      setModels(await listModels());
    } catch (e) {
      setStatus(e instanceof ApiError && e.status === 401 ? "API key required" : "gateway unreachable");
    }
  }, []);

  useEffect(() => {
    let cancelled = false;
    const poll = async () => {
      try {
        const h = await health();
        if (!cancelled) setStatus(`${h.status} · node ${h.node_id.slice(0, 12)}`);
      } catch {
        if (!cancelled) setStatus("gateway offline");
      }
    };
    void poll();
    void refreshModels();
    const healthTimer = setInterval(poll, 10_000);
    const modelTimer = setInterval(refreshModels, 5_000);
    return () => {
      cancelled = true;
      clearInterval(healthTimer);
      clearInterval(modelTimer);
    };
  }, [refreshModels]);

  const refreshNodes = async () => {
    try {
      setNodes(await listNodes());
      setError("");
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  const send = async () => {
    if (!prompt.trim() || busy) return;
    const chosen =
      model === AUTO_MODEL ? (models.find((m) => m.loaded && m.local) ?? models.find((m) => m.local))?.id : model;
    if (!chosen) {
      setError("No model available. Wait for the model list to load.");
      return;
    }
    setBusy(true);
    setOutput("");
    setError("");
    const controller = new AbortController();
    try {
      await chatCompletion(
        { model: chosen, messages: [{ role: "user", content: prompt }] },
        (t) => setOutput((o) => o + t),
        controller.signal,
      );
    } catch (e) {
      if (!(e instanceof DOMException && e.name === "AbortError")) {
        setError(e instanceof Error ? e.message : String(e));
      }
    } finally {
      setBusy(false);
    }
  };

  const change = async (nodeId: string, trust: "trusted" | "revoked") => {
    try {
      await setTrust(nodeId, trust);
      await refreshNodes();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  return (
    <div className="min-h-screen flex flex-col text-sm">
      <header className="flex items-center gap-4 px-6 py-3 border-b border-border">
        <h1 className="font-semibold tracking-wide">Temu Borg</h1>
        <span className={`text-xs px-2 py-0.5 rounded border ${status.startsWith("ok") ? "text-sage border-sage/40" : "text-ef4444 border-ef4444/40"}`}>
          {status}
        </span>
        <span className="ml-auto text-xs text-muted">
          endpoint <code className="text-lavender">{endpointUrl()}</code>
        </span>
        <input
          type="password"
          placeholder="API key"
          value={apiKey}
          onChange={(e) => {
            setApiKeyState(e.target.value.trim());
            setApiKey(e.target.value.trim());
            void refreshModels();
          }}
          className="w-56 px-2 py-1 bg-surface border border-border rounded text-xs"
        />
      </header>

      <main className="flex-1 grid grid-cols-[320px_1fr] gap-6 p-6">
        <aside className="space-y-4">
          <section className="bg-surface border border-border rounded p-4">
            <h2 className="text-xs uppercase tracking-wider text-muted mb-2">Models ({models.length})</h2>
            <ul className="max-h-72 overflow-y-auto space-y-1 font-mono text-xs">
              {models.map((m) => (
                <li key={m.id} className="flex items-center gap-2">
                  <span
                    className={`w-2 h-2 rounded-full shrink-0 ${m.loaded ? "bg-sage" : "bg-charcoal border border-border"}`}
                    title={m.loaded ? "loaded" : "not loaded"}
                  />
                  <span className="truncate" title={m.id}>
                    {m.id}
                  </span>
                  {!m.local && <span className="ml-auto text-[10px] text-copper">peer</span>}
                </li>
              ))}
              {models.length === 0 && <li className="text-muted">none yet</li>}
            </ul>
          </section>

          <section className="bg-surface border border-border rounded p-4">
            <div className="flex items-center justify-between mb-2">
              <h2 className="text-xs uppercase tracking-wider text-muted">Nodes</h2>
              <button onClick={refreshNodes} className="text-xs border border-border rounded px-2 py-0.5 hover:bg-charcoal">
                load
              </button>
            </div>
            <p className="text-[11px] text-muted mb-2">Loading nodes needs the admin API key.</p>
            {nodes && (
              <ul className="space-y-2 text-xs">
                {nodes.map((n) => (
                  <li key={n.node_id} className="border border-border rounded p-2">
                    <div className="flex items-center gap-2">
                      <span className={`w-2 h-2 rounded-full ${n.online ? "bg-sage" : "bg-ef4444"}`} />
                      <span className="truncate">{n.name || n.node_id.slice(0, 12)}</span>
                      <span className="ml-auto text-muted">{n.trust}</span>
                    </div>
                    <div className="mt-1 flex gap-1">
                      <button
                        onClick={() => change(n.node_id, "trusted")}
                        className="border border-border rounded px-2 py-0.5 hover:bg-charcoal"
                      >
                        trust
                      </button>
                      <button
                        onClick={() => change(n.node_id, "revoked")}
                        className="border border-border rounded px-2 py-0.5 hover:bg-charcoal"
                      >
                        revoke
                      </button>
                    </div>
                  </li>
                ))}
              </ul>
            )}
          </section>
        </aside>

        <section className="flex flex-col bg-surface border border-border rounded">
          <div className="px-4 py-2 border-b border-border flex items-center gap-2">
            <span className="text-muted text-xs">model</span>
            <select
              value={model}
              onChange={(e) => setModel(e.target.value)}
              className="bg-charcoal border border-border rounded px-2 py-1 text-xs max-w-md"
            >
              <option value={AUTO_MODEL}>{AUTO_MODEL}</option>
              {models.map((m) => (
                <option key={m.id} value={m.id}>
                  {m.id}
                </option>
              ))}
            </select>
          </div>
          <div className="flex-1 p-4 whitespace-pre-wrap overflow-y-auto min-h-[40vh]">
            {output ||
              (busy ? (
                <span className="text-muted">waiting for the first token…</span>
              ) : (
                <span className="text-muted">Ask the swarm something.</span>
              ))}
          </div>
          {error && <div className="px-4 py-2 text-xs text-ef4444 border-t border-border">error: {error}</div>}
          <div className="p-4 border-t border-border flex gap-2">
            <textarea
              value={prompt}
              onChange={(e) => setPrompt(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter" && !e.shiftKey) {
                  e.preventDefault();
                  void send();
                }
              }}
              placeholder="Prompt (Enter to send, Shift+Enter for a new line)"
              rows={3}
              disabled={busy}
              className="flex-1 bg-charcoal border border-border rounded p-2 resize-none focus:border-copper outline-none disabled:opacity-50"
            />
            <button
              onClick={send}
              disabled={busy || !prompt.trim()}
              className="self-end px-4 py-2 bg-copper text-black rounded font-semibold hover:brightness-110 disabled:opacity-50"
            >
              {busy ? "streaming…" : "send"}
            </button>
          </div>
        </section>
      </main>
    </div>
  );
}
