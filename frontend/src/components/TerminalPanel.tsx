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
  onSetSize: (id: string, cols: number, rows: number) => void;
}

type ConnectionState = "connecting" | "connected" | "disconnected";

const ANSI_ESCAPE_RE = /\x1b(?:\[[0-9;?]*[ -/]*[@-~]|\][^\x07]*(?:\x07|\x1b\\)|[()][0-9A-Za-z]|[=>])/g;
const MAX_TERMINAL_LINES = 50;

function stripAnsi(raw: string): string {
  return raw.replace(ANSI_ESCAPE_RE, "");
}

function appendTerminalOutput(lines: string[], chunk: string): string[] {
  const clean = stripAnsi(chunk);
  if (!clean) return lines;
  const next = lines.length > 0 ? [...lines] : [""];
  for (let i = 0; i < clean.length; i += 1) {
    const ch = clean[i];
    if (ch === "\n") {
      next.push("");
      if (next.length > MAX_TERMINAL_LINES + 1) {
        next.shift();
      }
    } else if (ch === "\r") {
      if (clean[i + 1] === "\n") {
        i += 1;
        next.push("");
        if (next.length > MAX_TERMINAL_LINES + 1) {
          next.shift();
        }
      } else {
        next[next.length - 1] = "";
      }
    } else if (ch === "\b") {
      const cur = next[next.length - 1];
      if (cur.length > 0) next[next.length - 1] = cur.slice(0, -1);
    } else {
      next[next.length - 1] += ch;
    }
  }
  return next.slice(-MAX_TERMINAL_LINES);
}

function TerminalTab({ session, active, onSetSize }: TerminalTabProps) {
  const { registerTerminalReader, unregisterTerminalReader, updateTerminalMeta } = useWorkspace();
  const hostRef = useRef<HTMLDivElement>(null);
  const termRef = useRef<Terminal | null>(null);
  const fitRef = useRef<FitAddon | null>(null);
  const webglRef = useRef<WebglAddon | null>(null);
  const wsRef = useRef<WebSocket | null>(null);
  const acceptedRef = useRef(false);
  const queueRef = useRef<string[]>([]);
  const pendingSizeRef = useRef<{ cols: number; rows: number } | null>(null);
  const onSetSizeRef = useRef(onSetSize);
  onSetSizeRef.current = onSetSize;

  const linesRef = useRef<string[]>([]);
  const statusRef = useRef<ConnectionState>("connecting");
  const exitCodeRef = useRef<number | null>(null);
  const updatedAtRef = useRef<number>(Date.now());
  const metaTimerRef = useRef<number | null>(null);

  const [connState, setConnState] = useState<ConnectionState>("connecting");
  const [reconnectSeq, setReconnectSeq] = useState(0);

  const scheduleMetaSync = useCallback(() => {
    if (metaTimerRef.current !== null) return;
    metaTimerRef.current = window.setTimeout(() => {
      metaTimerRef.current = null;
      const nonEmpty = linesRef.current.filter((l) => l.length > 0);
      updateTerminalMeta(session.id, {
        sessionName: session.name,
        lineCount: nonEmpty.length,
        status: statusRef.current,
      });
    }, 300);
  }, [session.id, session.name, updateTerminalMeta]);

  useEffect(() => {
    registerTerminalReader(session.id, () => ({
      sessionId: session.id,
      sessionName: session.name,
      lines: [...linesRef.current].slice(-MAX_TERMINAL_LINES),
      status: statusRef.current,
      exitCode: exitCodeRef.current,
      updatedAt: updatedAtRef.current,
    }));
    scheduleMetaSync();
    return () => {
      if (metaTimerRef.current !== null) {
        window.clearTimeout(metaTimerRef.current);
        metaTimerRef.current = null;
      }
      unregisterTerminalReader(session.id);
    };
  }, [session.id, session.name, registerTerminalReader, unregisterTerminalReader, scheduleMetaSync]);

  const triggerReconnect = useCallback(() => {
    setReconnectSeq((n) => n + 1);
  }, []);

  // Mount Terminal once per session so switching tabs preserves the PTY and scrollback.
  useEffect(() => {
    const container = hostRef.current;
    if (!container) return;

    const term = new Terminal({
      cursorBlink: true,
      fontSize: 13,
      fontFamily: '"Menlo", "Consolas", monospace',
      theme: { background: "#09090b" },
    });
    const fitAddon = new FitAddon();
    term.loadAddon(fitAddon);
    term.open(container);

    termRef.current = term;
    fitRef.current = fitAddon;

    const dataDisposable = term.onData((data: string) => {
      const ws = wsRef.current;
      if (!acceptedRef.current || !ws || ws.readyState !== WebSocket.OPEN) {
        queueRef.current.push(data);
        return;
      }
      ws.send(JSON.stringify({ type: "input", text: data }));
    });

    const resizeDisposable = term.onResize(({ cols, rows }) => {
      pendingSizeRef.current = { cols, rows };
      const ws = wsRef.current;
      if (acceptedRef.current && ws && ws.readyState === WebSocket.OPEN) {
        ws.send(JSON.stringify({ type: "resize", cols, rows }));
      }
      onSetSizeRef.current(session.id, cols, rows);
    });

    const observer = new ResizeObserver(() => {
      if (container.clientWidth > 0 && container.clientHeight > 0) {
        try {
          fitAddon.fit();
        } catch {
          // ignore layout transitions while hidden
        }
      }
    });
    observer.observe(container);

    return () => {
      observer.disconnect();
      dataDisposable.dispose();
      resizeDisposable.dispose();
      webglRef.current?.dispose();
      webglRef.current = null;
      fitRef.current = null;
      term.dispose();
      termRef.current = null;
    };
  }, [session.id]);

  // Manage the PTY WebSocket independently of tab visibility, with manual/auto reconnect.
  useEffect(() => {
    const term = termRef.current;
    if (!term) return;

    let cancelled = false;
    statusRef.current = "connecting";
    exitCodeRef.current = null;
    setConnState("connecting");
    scheduleMetaSync();
    acceptedRef.current = false;

    const ws = new WebSocket(terminalUrl());
    wsRef.current = ws;

    ws.onopen = () => {
      if (cancelled) return;
      const key = getAdminKey();
      if (key) ws.send(JSON.stringify({ api_key: key }));
      acceptedRef.current = true;
      for (const text of queueRef.current.splice(0, queueRef.current.length)) {
        ws.send(JSON.stringify({ type: "input", text }));
      }
      const size = pendingSizeRef.current ?? { cols: term.cols, rows: term.rows };
      ws.send(JSON.stringify({ type: "resize", cols: size.cols, rows: size.rows }));
    };
    ws.onmessage = (event) => {
      if (cancelled) return;
      try {
        const msg = JSON.parse(event.data);
        if (msg.type === "output") {
          term.write(msg.text);
          linesRef.current = appendTerminalOutput(linesRef.current, String(msg.text ?? ""));
          statusRef.current = "connected";
          updatedAtRef.current = Date.now();
          setConnState("connected");
          scheduleMetaSync();
        } else if (msg.type === "exit") {
          const line = `[process exited code ${msg.code ?? "unknown"}]`;
          term.write(`\r\n${line}\r\n`);
          linesRef.current = appendTerminalOutput(linesRef.current, `\n${line}\n`);
          statusRef.current = "disconnected";
          exitCodeRef.current = typeof msg.code === "number" ? msg.code : null;
          updatedAtRef.current = Date.now();
          setConnState("disconnected");
          scheduleMetaSync();
        } else if (msg.type === "error") {
          const line = `[error: ${msg.message}]`;
          term.write(`\r\n${line}\r\n`);
          linesRef.current = appendTerminalOutput(linesRef.current, `\n${line}\n`);
          updatedAtRef.current = Date.now();
          scheduleMetaSync();
        }
      } catch {
        // ignore malformed frames
      }
    };
    ws.onerror = () => {
      if (!cancelled) {
        statusRef.current = "disconnected";
        setConnState("disconnected");
        scheduleMetaSync();
      }
    };
    ws.onclose = () => {
      acceptedRef.current = false;
      if (wsRef.current === ws) wsRef.current = null;
      if (!cancelled) {
        statusRef.current = "disconnected";
        setConnState("disconnected");
        scheduleMetaSync();
      }
    };

    return () => {
      cancelled = true;
      acceptedRef.current = false;
      ws.close();
      if (wsRef.current === ws) wsRef.current = null;
    };
  }, [session.id, reconnectSeq]);

  // Attach WebGL only to the active tab and fall back cleanly on context loss.
  useEffect(() => {
    const term = termRef.current;
    if (!term) return;

    if (!active) {
      term.blur();
      webglRef.current?.dispose();
      webglRef.current = null;
      return;
    }

    try {
      const webgl = new WebglAddon();
      webgl.onContextLoss(() => {
        webgl.dispose();
        if (webglRef.current === webgl) webglRef.current = null;
      });
      term.loadAddon(webgl);
      webglRef.current = webgl;
    } catch {
      // Fall back to xterm's default DOM renderer when WebGL2 is unavailable.
      webglRef.current = null;
    }

    requestAnimationFrame(() => {
      try {
        fitRef.current?.fit();
      } catch {
        // ignore if unmounted before frame
      }
      term.focus();
    });

    return () => {
      webglRef.current?.dispose();
      webglRef.current = null;
    };
  }, [active]);

  return (
    <div className={`ide-terminal-wrap relative h-full w-full ${active ? "" : "hidden"} border-t border-border`}>
      <div className="h-full w-full" ref={hostRef} />
      {active && connState !== "connected" && (
        <div className="absolute top-1 right-2 z-10 flex items-center gap-2 rounded border border-border bg-raised/90 px-2 py-1 text-[10px] text-muted">
          <span>{connState === "connecting" ? "connecting to terminal…" : "terminal disconnected"}</span>
          {connState === "disconnected" && (
            <button
              type="button"
              onClick={triggerReconnect}
              className="rounded border border-border px-1.5 py-0.5 text-foreground hover:bg-surface"
            >
              Reconnect
            </button>
          )}
        </div>
      )}
    </div>
  );
}

export function TerminalPanel() {
  const { terminalSessions, activeTerminalId, setActiveTerminal, addTerminal, removeTerminal, setTerminalSize } = useWorkspace();

  return (
    <div className="ide-terminal-panel flex flex-col border-t border-border bg-surface">
      <div className="flex items-center gap-1 px-2 py-1 border-b border-border bg-raised">
        <h2 className="text-[10px] uppercase tracking-wider text-muted shrink-0">Terminal</h2>
        <div className="flex-1 overflow-x-auto">
          {terminalSessions.map((s) => (
            <div
              key={s.id}
              className={`group inline-flex items-center gap-1.5 px-2 py-1 text-xs border border-transparent rounded-t-lg cursor-pointer ${s.id === activeTerminalId ? "border-accent text-foreground bg-raised/50" : "text-muted hover:text-foreground hover:border-border"}`}
              onClick={() => setActiveTerminal(s.id)}
            >
              {s.name}
              <button
                onClick={(e) => {
                  e.stopPropagation();
                  removeTerminal(s.id);
                }}
                className="ml-1 opacity-0 group-hover:opacity-100 p-0.5 text-[10px] text-muted hover:text-foreground"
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
            onSetSize={setTerminalSize}
          />
        ))}
        {terminalSessions.length === 0 && <button onClick={addTerminal} className="absolute inset-0 flex items-center justify-center text-xs text-muted">No terminals</button>}
      </div>
    </div>
  );
}
