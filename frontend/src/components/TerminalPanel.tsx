// Integrated terminal. Each tab is a real PTY session backed by the daemon's
// /api/terminal WebSocket; shell sessions persist across panel navigation.
import { useEffect, useRef, useState } from "react";
import { Terminal } from "xterm";
import "xterm/css/xterm.css";
import { FitAddon } from "@xterm/addon-fit";
import { WebglAddon } from "@xterm/addon-webgl";
import { useWorkspace } from "../lib/store";
import { terminalUrl, getAdminKey } from "../lib/api";

interface TerminalTabProps {
  session: ReturnType<typeof useWorkspace>["terminalSessions"][number];
  active: boolean;
  onSelect: (id: string) => void;
  onClose: (id: string) => void;
  onSetSize: (cols: number, rows: number) => void;
}

function TerminalTab({ session, active, onSelect, onClose, onSetSize }: TerminalTabProps) {
  const ref = useRef<HTMLDivElement>(null);
  const termRef = useRef<Terminal | null>(null);
  const fitRef = useRef<FitAddon | null>(null);
  const wsRef = useRef<WebSocket | null>(null);
  const onSetSizeRef = useRef(onSetSize);
  onSetSizeRef.current = onSetSize;
  const [connected, setConnected] = useState(false);

  // The socket stays up for the life of the tab. Switching the active tab only
  // hides this pane; closing the tab is what disconnects the shell.
  useEffect(() => {
    const container = ref.current;
    if (!container) return;
    const term = new Terminal({
      cursorBlink: true,
      fontSize: 13,
      fontFamily: '"Menlo", "Consolas", monospace',
      theme: { background: "#09090b" },
    });
    const fit = new FitAddon();
    fitRef.current = fit;
    term.loadAddon(fit);
    term.loadAddon(new WebglAddon());
    term.open(container);
    termRef.current = term;

    const ws = new WebSocket(terminalUrl());
    wsRef.current = ws;
    let accepted = false;
    const queued: string[] = [];
    let pendingSize: { cols: number; rows: number } | null = null;
    const sendInput = (text: string) => {
      if (!accepted || ws.readyState !== WebSocket.OPEN) {
        queued.push(text);
        return;
      }
      ws.send(JSON.stringify({ type: "input", text }));
    };
    const sendSize = () => {
      if (!pendingSize || !accepted || ws.readyState !== WebSocket.OPEN) return;
      ws.send(JSON.stringify({ type: "resize", cols: pendingSize.cols, rows: pendingSize.rows }));
    };

    ws.onopen = () => {
      const key = getAdminKey();
      if (key) ws.send(JSON.stringify({ api_key: key }));
      accepted = true;
      for (const text of queued.splice(0, queued.length)) {
        ws.send(JSON.stringify({ type: "input", text }));
      }
      sendSize();
    };
    ws.onmessage = (event) => {
      try {
        const msg = JSON.parse(event.data);
        if (msg.type === "output") {
          term.write(msg.text);
          setConnected(true);
        } else if (msg.type === "exit") {
          term.write(`\r\n[process exited code ${msg.code ?? "unknown"}]\r\n`);
        } else if (msg.type === "error") {
          term.write(`\r\n[error: ${msg.message}]\r\n`);
        }
      } catch {
        // ignore malformed frames
      }
    };
    ws.onerror = () => setConnected(false);
    ws.onclose = () => {
      setConnected(false);
      wsRef.current = null;
    };

    term.onData((data: string) => sendInput(data));
    term.onResize(({ cols, rows }) => {
      onSetSizeRef.current(cols, rows);
      pendingSize = { cols, rows };
      sendSize();
    });

    return () => {
      accepted = false;
      ws.close();
      term.dispose();
      termRef.current = null;
      fitRef.current = null;
      wsRef.current = null;
    };
  }, [session.id]);

  useEffect(() => {
    if (!active) {
      termRef.current?.blur();
      return;
    }
    termRef.current?.focus();
    try {
      fitRef.current?.fit();
    } catch {
      // The pane can be hidden or not laid out yet.
    }
  }, [active]);

  return (
    <div
      className={`ide-terminal-wrap ${active ? "" : "hidden"} border-t border-border`}
      ref={ref}
    >
      {!connected && active && <div className="px-2 py-1 text-[10px] text-muted">connecting to terminal…</div>}
    </div>
  );
}

export function TerminalPanel() {
  const { terminalSessions, activeTerminalId, setActiveTerminal, addTerminal, removeTerminal, setTerminalSize } = useWorkspace();
  const containers = useRef<Map<string, HTMLDivElement>>(new Map());

  return (
    <div className="ide-terminal-panel flex flex-col border-t border-border bg-surface">
      <div className="flex items-center gap-1 px-2 py-1 border-b border-border bg-raised">
        <h2 className="text-[10px] uppercase tracking-wider text-muted shrink-0">Terminal</h2>
        <div className="flex-1 overflow-x-auto">
          {terminalSessions.map((s) => (
            <div
              key={s.id}
              className={`inline-flex items-center gap-1.5 px-2 py-1 text-xs border border-transparent rounded-t-lg ${s.id === activeTerminalId ? "border-accent text-foreground bg-raised/50" : "text-muted hover:text-foreground hover:border-border"}`}
              onClick={() => setActiveTerminal(s.id)}
            >
              {s.name}
              <button
                onClick={(e) => {
                  e.stopPropagation();
                  removeTerminal(s.id);
                }}
                className="ml-1 opacity-0 group-hover:opacity-100 p-0.5 text-[10px] text-muted"
              >
                ×
              </button>
            </div>
          ))}
        </div>
        <button
          onClick={addTerminal}
          className="px-2 py-1 text-xs border border-border rounded hover:bg-raised text-xs"
          title="New terminal"
        >
          +
        </button>
      </div>
      <div className="flex-1 relative min-h-0 overflow-hidden">
        {terminalSessions.map((s) => (
          <TerminalTab
            key={s.id}
            session={s}
            active={s.id === activeTerminalId}
            onSelect={setActiveTerminal}
            onClose={removeTerminal}
            onSetSize={setTerminalSize}
          />
        ))}
        {terminalSessions.length === 0 && <button onClick={addTerminal} className="absolute inset-0 flex items-center justify-center text-xs text-muted">No terminals</button>}
      </div>
    </div>
  );
}
