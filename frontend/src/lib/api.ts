import type {
  ChatRequest,
  TelemetrySample,
} from "./types";

const API_BASE = import.meta.env.VITE_API_BASE || "http://127.0.0.1:8080";

export async function listModels() {
  const res = await fetch(`${API_BASE}/v1/models`);
  return res.json();
}

export async function chatCompletion(req: ChatRequest, onChunk?: (t: string) => void) {
  const res = await fetch(`${API_BASE}/v1/chat/completions`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ ...req, stream: !!onChunk }),
  });
  if (!res.ok) throw new Error(await res.text());
  if (onChunk && res.body) {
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
            const content =
              data.choices?.[0]?.delta?.content ??
              data.choices?.[0]?.message?.content;
            if (content) onChunk(content);
          } catch {
            /* ignore malformed lines */
          }
        }
      }
    }
  }
  return res.json();
}

export async function loadModel(nodeId: string, model: string) {
  const res = await fetch(`${API_BASE}/api/nodes/${nodeId}/models/load`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ model }),
  });
  return res.json();
}

export async function unloadModel(nodeId: string, model: string) {
  const res = await fetch(`${API_BASE}/api/nodes/${nodeId}/models/unload`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ model }),
  });
  return res.json();
}

export async function setNodeRole(nodeId: string, role: string, add: boolean) {
  const res = await fetch(`${API_BASE}/api/nodes/${nodeId}/roles`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ role, add }),
  });
  return res.json();
}

export async function setNodeExcluded(nodeId: string, excluded: boolean) {
  const res = await fetch(`${API_BASE}/api/nodes/${nodeId}/exclude`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ excluded }),
  });
  return res.json();
}
