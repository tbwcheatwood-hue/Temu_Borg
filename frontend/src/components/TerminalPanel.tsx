// Integrated terminal. Each tab is a real PTY session backed by the daemon's
// /api/terminal WebSocket; shell sessions persist across panel navigation.
import { useCallback, useEffect, useRef, useState } from "react";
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
  const wsRef = useRef<WebSocket | null>(null);
  const [connected, setConnected] = useState(false);

  useEffect(() => {
    if (!active) {
      termRef.current?.blur?.();
      return;
    }
    const container = ref.current;
    if (!container) return;
    if (termRef.current) {
      container.appendChild(termRef.current.element);
      termRef.current.focus();
      return;
    }
    const term = new Terminal({
      cursorBlink: true,
      fontSize: 13,
      fontFamily: '"Menlo", "Consolas", monospace',
      theme: { background: "#09090b" },
    });
    term.loadAddon(new FitAddon());
    term.loadAddon(new WebglAddon());
    term.open(container);
    termRef.current = term;

    const ws = new WebSocket(terminalUrl());
    let initialized = false;
    ws.onopen = () => {
      if (getAdminKey()) ws.send(JSON.stringify({ api_key: getAdminKey() }));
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
    wsRef.current = ws;

    term.onData((data: string) => {
      if (!initialized) {
        initialized = true;
        // wait until the admin key round trip is done before sending input
      }
      if (ws.readyState === WebSocket.OPEN) ws.send(data);
    });
    term.onResize(({ cols, rows }) => {
      if (ws.readyState === WebSocket.OPEN)
        ws.send(JSON.stringify({ type: "resize", cols, rows }));
      onSetSize(cols, rows);
    });

    return () => {
      term.dispose();
      ws.close();
      termRef.current = null;
      wsRef.current = null;
    };
  }, [active, session.id, onSetSize, getAdminKey()]);

  // When the admin key changes, re-auth. (Simplified: reconnect handled by remount.)
  const write = useCallback((data: string) => {
    termRef.current?.write(data);
  }, []);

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
