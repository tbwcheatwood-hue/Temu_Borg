import { useState } from "react";
import { Copy, ChevronUp, ChevronDown, Zap } from "lucide-react";
import type { NodeInfo } from "../lib/types";

interface CommandDrawerProps {
  gatewayUrl: string;
  nodes: NodeInfo[];
  connected: boolean;
}

export function CommandDrawer({ gatewayUrl, nodes, connected }: CommandDrawerProps) {
  const [open, setOpen] = useState(false);
  const [prompt, setPrompt] = useState("");
  const [streaming, setStreaming] = useState(false);
  const [response, setResponse] = useState("");

  const onlineNodes = nodes.filter((n) => n.online).length;

  return (
    <div className="fixed bottom-0 left-0 right-0 h-[55vh] border-t border-border bg-surface/95 backdrop-blur z-40 flex flex-col">
      <div className="px-6 py-3 border-b border-border flex items-center justify-between cursor-pointer hover:bg-charcoal/50 transition" onClick={() => setOpen(!open)}>
        <div className="flex items-center gap-3">
          <LayoutIcon className={`w-5 h-5 ${open ? "text-copper" : "text-muted"}`} />
          <h3 className="font-semibold text-sm">command drawer</h3>
        </div>
        <div className="flex items-center gap-2">
          <span className={`text-[10px] px-2 py-0.5 rounded ${connected ? "bg-sage/20 text-sage border border-sage/30" : "bg-ef4444/20 text-ef4444 border border-ef4444/30"}`}>
            {connected ? "gateway online" : "gateway offline"}
          </span>
          <span className="text-[10px] text-muted">{onlineNodes} nodes online</span>
          {open ? <ChevronDown className="w-4 h-4 text-muted" /> : <ChevronUp className="w-4 h-4 text-muted" />}
        </div>
      </div>

      {open && (
        <div className="flex-1 overflow-y-auto p-6 space-y-5">
          <div className="bg-charcoal rounded-lg border border-border p-4 mb-2">
            <div className="flex items-center gap-2 mb-3">
              <Copy className="w-4 h-4 text-copper" />
              <span className="text-xs font-semibold uppercase tracking-wider text-copper">unified endpoint</span>
            </div>
            <div className="flex gap-2">
              <input
                readOnly
                value={gatewayUrl || "http://<swarm-ip>:8080/v1"}
                className="flex-1 px-3 py-2 bg-surface border border-border rounded text-sm font-mono text-slate-100"
              />
              <button
                onClick={() => {
                  navigator.clipboard.writeText(gatewayUrl || "");
                }}
                className="px-3 py-2 bg-copper text-black rounded hover:bg-lavender transition"
              >
                <Copy className="w-4 h-4" />
              </button>
            </div>
            <div className="mt-3 flex items-center gap-3">
              <span className="text-[10px] text-muted">roles:</span>
              <span className="text-xs font-mono text-sage">swarm/coder</span>
              <span className="text-xs font-mono text-sage">swarm/architect</span>
              <span className="text-xs font-mono text-sage">swarm/draft</span>
              <span className="text-xs font-mono text-sage">swarm/embedder</span>
            </div>
          </div>

          <div className="bg-charcoal rounded-lg border border-border p-4">
            <div className="flex items-center gap-2 mb-3">
              <Zap className="w-4 h-4 text-lavender" />
              <span className="text-xs font-semibold uppercase tracking-wider text-lavender">quick chat / swarm test</span>
            </div>
            <div className="flex flex-col gap-3">
              <textarea
                value={prompt}
                onChange={(e) => setPrompt(e.target.value)}
                placeholder="Ask the swarm... (e.g. route to swarm/coder)"
                rows={3}
                className="w-full px-3 py-2 bg-surface border border-border rounded text-sm text-slate-100 focus:border-copper outline-none resize-none disabled:opacity-50"
                disabled={streaming || !connected}
              />
              <div className="flex items-center gap-2">
                <button
                  onClick={async () => {
                    if (!prompt.trim()) return;
                    setStreaming(true);
                    setResponse("");
                    try {
                      const res = await fetch(`${gatewayUrl || "http://127.0.0.1:8080"}/v1/chat/completions`, {
                        method: "POST",
                        headers: { "Content-Type": "application/json" },
                        body: JSON.stringify({
                          model: "swarm/architect",
                          messages: [{ role: "user", content: prompt }],
                          stream: true,
                        }),
                      });
                      if (!res.ok) throw new Error(await res.text());
                      if (res.body) {
                        const reader = res.body.getReader();
                        const dec = new TextDecoder();
                        while (true) {
                          const { done, value } = await reader.read();
                          if (done) break;
                          const text = dec.decode(value, { stream: true });
                          for (const line of text.split("\n")) {
                            const m = line.match(/^data:\s*(.+)$/);
                            if (m && m[1] !== "[DONE]") {
                              try {
                                const data = JSON.parse(m[1]);
                                const c = data.choices?.[0]?.delta?.content;
                                if (c) setResponse((r) => r + c);
                              } catch {}
                            }
                          }
                        }
                      }
                    } catch (e) {
                      setResponse("error: " + (e as Error).message);
                    } finally {
                      setStreaming(false);
                    }
                  }}
                  disabled={streaming || !connected || !prompt.trim()}
                  className="px-4 py-2 bg-lavender text-black rounded text-sm font-semibold hover:bg-[#9fbbff] transition disabled:opacity-50"
                >
                  {streaming ? "streaming..." : "send"}
                </button>
              </div>
              {response && (
                <div className="mt-3 p-3 bg-surface border border-border rounded text-sm text-slate-200 whitespace-pre-wrap">{response}</div>
              )}
            </div>
          </div>

          <div className="text-[10px] text-muted text-center">
            close the drawer — inference keeps running without the frontend
          </div>
        </div>
      )}
    </div>
  );
}

function LayoutIcon() {
  return (
    <svg className="w-5 h-5" fill="none" stroke="currentColor" viewBox="0 0 24 24">
      <path strokeLinecap="round" strokeLinejoin="round" strokeWidth={1.5} d="M3 10h18M3 14h18m-9-4v8m-7 0h14a2 2 0 002-2V6a2 2 0 00-2-2H5a2 2 0 00-2 2v12a2 2 0 002 2z" />
    </svg>
  );
}
