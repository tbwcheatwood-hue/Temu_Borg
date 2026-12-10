// Integrated multi-node swarm terminal with persistent PTY reattach,
// horizontal/vertical split panes, broadcast input ("Sync Panes"), OSC 133
// "Send to Coder", clickable compiler file:line jumps to EditorPane,
// Ctrl+K OS-aware command generation, Ctrl+F search, VT serialization,
// WebGL fallback, output batching, and a live Swarm/MCP Tail tab.
import { memo, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Terminal, type IDisposable, type ILink } from "@xterm/xterm";
import "@xterm/xterm/css/xterm.css";
import { FitAddon } from "@xterm/addon-fit";
import { WebglAddon } from "@xterm/addon-webgl";
import { SearchAddon } from "@xterm/addon-search";
import { SerializeAddon } from "@xterm/addon-serialize";
import { WebLinksAddon } from "@xterm/addon-web-links";
import { useCommandPalette, useWorkspace } from "../lib/store";
import { TactileSwitch } from "./TactileSwitch";
import {
  createTerminalSession,
  deleteTerminalSession,
  generateTerminalCommand,
  getAdminKey,
  health,
  listModels,
  listNodes,
  listTerminalSessions,
  streamSwarmTail,
  terminalWsUrl,
  type ModelInfo,
  type NodeInfo,
  type RemoteTerminalSessionInfo,
  type SwarmTailEvent,
} from "../lib/api";
import {
  buildNodeHttpBase,
  normalizeWorkspacePath,
  Osc133Tracker,
  parseFileLinks,
  stripAnsi,
  type Osc133CommandRecord,
  type TerminalNodeTarget,
} from "../lib/terminalHelpers";

type ConnectionState = "connecting" | "connected" | "disconnected";
type SplitDirection = "horizontal" | "vertical";

interface TerminalPaneState {
  id: string;
  nodeId: string;
  remoteSessionId: string | null;
  attachNonce: number;
  shell: string;
  cwd: string;
  cols: number;
  rows: number;
  serializedState?: string;
}

interface TerminalTabGroup {
  id: string;
  name: string;
  splitDirection: SplitDirection;
  broadcastInput: boolean;
  panes: TerminalPaneState[];
}

interface DiscoveredSessionEntry {
  node: TerminalNodeTarget;
  session: RemoteTerminalSessionInfo;
}

const MAX_CONTEXT_LINES = 50;
const TAIL_TAB_ID = "__swarm_mcp_tail__";
const OUTPUT_FLUSH_MS = 16;
const RESIZE_DEBOUNCE_MS = 75;
const TAIL_EVENT_LIMIT = 200;
const TAIL_PREVIEW_CHARS = 4000;

function appendTerminalOutput(lines: string[], chunk: string): string[] {
  const clean = stripAnsi(chunk);
  if (!clean) return lines;
  const next = lines.length > 0 ? [...lines] : [""];
  for (let i = 0; i < clean.length; i += 1) {
    const ch = clean[i];
    if (ch === "\n") {
      next.push("");
      if (next.length > MAX_CONTEXT_LINES + 1) next.shift();
    } else if (ch === "\r") {
      if (clean[i + 1] === "\n") {
        i += 1;
        next.push("");
        if (next.length > MAX_CONTEXT_LINES + 1) next.shift();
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
  return next.slice(-MAX_CONTEXT_LINES);
}

function buildNodeTargets(nodes: NodeInfo[], fallbackLocalId: string): TerminalNodeTarget[] {
  const out: TerminalNodeTarget[] = [];
  for (const n of nodes) {
    const isLocal = Boolean(n.self) || (fallbackLocalId !== "" && n.node_id === fallbackLocalId);
    const tsIp = n.tailscale_ip || n.tailscale_ips?.[0] || "";
    const address = tsIp || n.address || "";
    if (!address && !isLocal) continue;
    out.push({
      nodeId: n.node_id,
      name: n.name || n.hostname || n.node_id.slice(0, 8),
      hostname: n.hostname || n.name || n.node_id.slice(0, 8),
      os: (n.os || "linux").toLowerCase(),
      address,
      apiPort: n.api_port || 8080,
      isLocal,
      online: Boolean(n.online) || isLocal,
      roles: n.roles ?? [],
    });
  }
  if (out.length === 0) {
    out.push({
      nodeId: fallbackLocalId || "local",
      name: "local",
      hostname: typeof location !== "undefined" ? location.hostname : "local",
      os: "linux",
      address: "",
      apiPort: 8080,
      isLocal: true,
      online: true,
      roles: [],
    });
  }
  return out;
}

function selectFastModel(nodes: NodeInfo[], models: ModelInfo[]): string | null {
  for (const n of nodes) {
    if (!n.online) continue;
    const isFast = (n.roles ?? []).some((r) => r.toLowerCase() === "fast");
    if (!isFast) continue;
    const loaded = (n.models ?? []).find((m) => m.loaded);
    if (loaded) return loaded.id;
    const first = (n.models ?? [])[0];
    if (first) return first.id;
  }
  const loadedLocal = models.find((m) => m.loaded && m.local);
  if (loadedLocal) return loadedLocal.id;
  const loadedAny = models.find((m) => m.loaded);
  if (loadedAny) return loadedAny.id;
  return models[0]?.id ?? null;
}

interface TerminalPaneViewProps {
  pane: TerminalPaneState;
  tabActive: boolean;
  focused: boolean;
  broadcastActive: boolean;
  node: TerminalNodeTarget;
  availableNodes: TerminalNodeTarget[];
  allNodesRaw: NodeInfo[];
  models: ModelInfo[];
  onFocusPane: () => void;
  onChangeNode: (paneId: string, nodeId: string) => void;
  onUpdatePaneMeta: (paneId: string, patch: Partial<TerminalPaneState>) => void;
  onBroadcastInput: (sourcePaneId: string, data: string) => void;
  registerSender: (paneId: string, sender: ((data: string) => void) | null) => void;
  onClosePane: (paneId: string, killRemote: boolean) => void;
}

function TerminalPaneView({
  pane,
  tabActive,
  focused,
  broadcastActive,
  node,
  availableNodes,
  allNodesRaw,
  models,
  onFocusPane,
  onChangeNode,
  onUpdatePaneMeta,
  onBroadcastInput,
  registerSender,
  onClosePane,
}: TerminalPaneViewProps) {
  const {
    registerTerminalReader,
    unregisterTerminalReader,
    updateTerminalMeta,
    workspaceFiles,
    openFileAtLine,
    dispatchToAssistant,
    setActiveTerminal,
    pushToast,
  } = useWorkspace();

  const hostRef = useRef<HTMLDivElement>(null);
  const termRef = useRef<Terminal | null>(null);
  const fitRef = useRef<FitAddon | null>(null);
  const webglRef = useRef<WebglAddon | null>(null);
  const searchRef = useRef<SearchAddon | null>(null);
  const serializeRef = useRef<SerializeAddon | null>(null);
  const wsRef = useRef<WebSocket | null>(null);
  const acceptedRef = useRef(false);
  const queueRef = useRef<string[]>([]);
  const pendingSizeRef = useRef<{ cols: number; rows: number } | null>(null);
  const lastSentSizeRef = useRef<{ cols: number; rows: number } | null>(null);
  const remoteSessionIdRef = useRef<string | null>(pane.remoteSessionId);
  remoteSessionIdRef.current = pane.remoteSessionId;
  const lastSeqRef = useRef<number>(0);
  const sessionScopeRef = useRef<string>("");
  const tabActiveRef = useRef(tabActive);
  tabActiveRef.current = tabActive;

  const linesRef = useRef<string[]>([]);
  const statusRef = useRef<ConnectionState>("connecting");
  const exitCodeRef = useRef<number | null>(null);
  const updatedAtRef = useRef<number>(Date.now());
  const metaTimerRef = useRef<number | null>(null);

  const writeBatchRef = useRef<string[]>([]);
  const batchTimerRef = useRef<number | null>(null);
  const batchRafRef = useRef<number | null>(null);

  const oscTrackerRef = useRef(new Osc133Tracker());
  const workspaceFilesRef = useRef(workspaceFiles);
  workspaceFilesRef.current = workspaceFiles;

  const broadcastActiveRef = useRef(broadcastActive);
  broadcastActiveRef.current = broadcastActive;
  const onBroadcastRef = useRef(onBroadcastInput);
  onBroadcastRef.current = onBroadcastInput;
  const onUpdateMetaRef = useRef(onUpdatePaneMeta);
  onUpdateMetaRef.current = onUpdatePaneMeta;
  const onFocusRef = useRef(onFocusPane);
  onFocusRef.current = onFocusPane;
  const openFileAtLineRef = useRef(openFileAtLine);
  openFileAtLineRef.current = openFileAtLine;

  const [connState, setConnState] = useState<ConnectionState>("connecting");
  const [reconnectSeq, setReconnectSeq] = useState(0);
  const [lastCmd, setLastCmd] = useState<Osc133CommandRecord | null>(null);
  const [searchOpen, setSearchOpen] = useState(false);
  const [searchQuery, setSearchQuery] = useState("");
  const [searchCase, setSearchCase] = useState(false);
  const [searchRegex, setSearchRegex] = useState(false);
  const searchInputRef = useRef<HTMLInputElement>(null);

  const [aiBarOpen, setAiBarOpen] = useState(false);
  const [aiPrompt, setAiPrompt] = useState("");
  const [aiBusy, setAiBusy] = useState(false);
  const [aiError, setAiError] = useState("");
  const aiInputRef = useRef<HTMLInputElement>(null);

  const paneTitle = `${node.hostname} (${node.os})`;

  const scheduleMetaSync = useCallback(() => {
    if (metaTimerRef.current !== null) return;
    metaTimerRef.current = window.setTimeout(() => {
      metaTimerRef.current = null;
      const nonEmpty = linesRef.current.filter((l) => l.length > 0);
      updateTerminalMeta(pane.id, {
        sessionName: paneTitle,
        lineCount: nonEmpty.length,
        status: statusRef.current,
      });
    }, 300);
  }, [pane.id, paneTitle, updateTerminalMeta]);

  const sendRawToPty = useCallback((data: string) => {
    const ws = wsRef.current;
    if (!acceptedRef.current || !ws || ws.readyState !== WebSocket.OPEN) {
      queueRef.current.push(data);
      return;
    }
    try {
      ws.send(JSON.stringify({ type: "input", text: data }));
    } catch {
      queueRef.current.push(data);
    }
  }, []);

  useEffect(() => {
    if (!focused) return;
    const onLine = (event: Event) => {
      const text = (event as CustomEvent<string>).detail;
      if (typeof text === "string" && text.length > 0) sendRawToPty(text);
    };
    window.addEventListener("lm-swarm-terminal-line", onLine);
    return () => window.removeEventListener("lm-swarm-terminal-line", onLine);
  }, [focused, sendRawToPty]);

  const sendBroadcastToPty = useCallback((data: string) => {
    const ws = wsRef.current;
    if (!acceptedRef.current || !ws || ws.readyState !== WebSocket.OPEN) {
      return;
    }
    try {
      ws.send(JSON.stringify({ type: "input", text: data }));
    } catch {
      // skip closed/errored pane during broadcast without throwing
    }
  }, []);

  useEffect(() => {
    registerSender(pane.id, sendBroadcastToPty);
    return () => registerSender(pane.id, null);
  }, [pane.id, registerSender, sendBroadcastToPty]);

  useEffect(() => {
    registerTerminalReader(pane.id, () => ({
      sessionId: pane.id,
      sessionName: paneTitle,
      lines: [...linesRef.current].slice(-MAX_CONTEXT_LINES),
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
      unregisterTerminalReader(pane.id);
    };
  }, [pane.id, paneTitle, registerTerminalReader, unregisterTerminalReader, scheduleMetaSync]);

  // Mount xterm v6 + addons once per pane.
  useEffect(() => {
    const container = hostRef.current;
    if (!container) return;

    const term = new Terminal({
      cursorBlink: true,
      fontSize: 13,
      fontFamily: '"Menlo", "Consolas", monospace',
      scrollback: 5000,
      theme: {
        background: "#09090b",
        foreground: "#f4f4f5",
        cursor: "#c4b5fd",
        selectionBackground: "rgba(196, 181, 253, 0.28)",
      },
    });
    const fitAddon = new FitAddon();
    const searchAddon = new SearchAddon();
    const serializeAddon = new SerializeAddon();
    const webLinksAddon = new WebLinksAddon();

    term.loadAddon(fitAddon);
    term.loadAddon(searchAddon);
    term.loadAddon(serializeAddon);
    term.loadAddon(webLinksAddon);
    term.open(container);

    if (pane.serializedState) {
      term.write(pane.serializedState);
    }

    termRef.current = term;
    fitRef.current = fitAddon;
    searchRef.current = searchAddon;
    serializeRef.current = serializeAddon;

    term.attachCustomKeyEventHandler((ev: KeyboardEvent) => {
      if (ev.type === "keydown") {
        const k = ev.key.toLowerCase();
        if ((ev.ctrlKey || ev.metaKey) && ev.shiftKey && (k === "p" || k === "z")) {
          return false;
        }
        if (ev.altKey && !ev.ctrlKey && !ev.metaKey && k === "k") {
          return false;
        }
        if ((ev.ctrlKey || ev.metaKey) && !ev.shiftKey && ev.key === "`") {
          return false;
        }
        if ((ev.ctrlKey || ev.metaKey) && !ev.shiftKey && k === "k") {
          ev.preventDefault();
          ev.stopPropagation();
          setAiBarOpen((open) => !open);
          return false;
        }
        if ((ev.ctrlKey || ev.metaKey) && !ev.shiftKey && k === "f") {
          ev.preventDefault();
          ev.stopPropagation();
          setSearchOpen(true);
          requestAnimationFrame(() => searchInputRef.current?.focus());
          return false;
        }
      }
      return true;
    });

    const oscDisposable: IDisposable = term.parser.registerOscHandler(133, () => true);

    const linkDisposable: IDisposable = term.registerLinkProvider({
      provideLinks(bufferLineNumber: number, callback: (links: ILink[] | undefined) => void) {
        const line = term.buffer.active.getLine(bufferLineNumber - 1);
        if (!line) {
          callback(undefined);
          return;
        }
        const text = line.translateToString(true);
        const matches = parseFileLinks(text);
        if (matches.length === 0) {
          callback(undefined);
          return;
        }
        const links: ILink[] = matches.map((m) => ({
          text: m.raw,
          range: {
            start: { x: m.startIndex + 1, y: bufferLineNumber },
            end: { x: m.endIndex, y: bufferLineNumber },
          },
          activate: () => {
            const knownPaths = workspaceFilesRef.current.map((f) => f.path);
            const resolved = normalizeWorkspacePath(m.path, knownPaths);
            openFileAtLineRef.current(resolved, m.line, m.column);
          },
        }));
        callback(links);
      },
    });

    const dataDisposable = term.onData((data: string) => {
      onFocusRef.current();
      if (broadcastActiveRef.current) {
        onBroadcastRef.current(pane.id, data);
      } else {
        sendRawToPty(data);
      }
    });

    const resizeDisposable = term.onResize(({ cols, rows }) => {
      pendingSizeRef.current = { cols, rows };
      const ws = wsRef.current;
      const changed =
        lastSentSizeRef.current?.cols !== cols || lastSentSizeRef.current?.rows !== rows;
      if (changed && cols > 0 && rows > 0 && acceptedRef.current && ws && ws.readyState === WebSocket.OPEN) {
        try {
          ws.send(JSON.stringify({ type: "resize", cols, rows }));
          lastSentSizeRef.current = { cols, rows };
        } catch {
          // ignore transient socket error
        }
      }
      onUpdateMetaRef.current(pane.id, { cols, rows });
    });

    let resizeTimer: number | null = null;
    const observer = new ResizeObserver(() => {
      if (resizeTimer !== null) window.clearTimeout(resizeTimer);
      resizeTimer = window.setTimeout(() => {
        resizeTimer = null;
        if (!tabActiveRef.current || container.clientWidth <= 0 || container.clientHeight <= 0) {
          return;
        }
        try {
          fitAddon.fit();
        } catch {
          // ignore layout transitions while hidden
        }
      }, RESIZE_DEBOUNCE_MS);
    });
    observer.observe(container);

    return () => {
      if (resizeTimer !== null) window.clearTimeout(resizeTimer);
      observer.disconnect();
      if (batchTimerRef.current !== null) {
        window.clearTimeout(batchTimerRef.current);
        batchTimerRef.current = null;
      }
      if (batchRafRef.current !== null) {
        cancelAnimationFrame(batchRafRef.current);
        batchRafRef.current = null;
      }
      writeBatchRef.current.length = 0;
      try {
        const snapshot = serializeAddon.serialize();
        if (snapshot) onUpdateMetaRef.current(pane.id, { serializedState: snapshot });
      } catch {
        // ignore serialization error on teardown
      }
      oscDisposable.dispose();
      linkDisposable.dispose();
      dataDisposable.dispose();
      resizeDisposable.dispose();
      webglRef.current?.dispose();
      webglRef.current = null;
      searchAddon.dispose();
      searchRef.current = null;
      serializeAddon.dispose();
      serializeRef.current = null;
      webLinksAddon.dispose();
      fitAddon.dispose();
      fitRef.current = null;
      term.dispose();
      termRef.current = null;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [pane.id]);

  // Connect WebSocket to target node PTY session with delta replay on reconnect.
  useEffect(() => {
    const term = termRef.current;
    if (!term) return;

    const scope = `${node.nodeId}:${pane.attachNonce}`;
    if (sessionScopeRef.current !== scope) {
      if (sessionScopeRef.current !== "") {
        term.reset();
        linesRef.current = [];
        oscTrackerRef.current.reset();
        setLastCmd(null);
      }
      writeBatchRef.current.length = 0;
      queueRef.current.length = 0;
      lastSeqRef.current = 0;
      sessionScopeRef.current = scope;
    }

    let cancelled = false;
    statusRef.current = "connecting";
    exitCodeRef.current = null;
    setConnState("connecting");
    scheduleMetaSync();
    acceptedRef.current = false;

    const flushOutputBatch = () => {
      batchTimerRef.current = null;
      batchRafRef.current = null;
      if (cancelled) return;
      const chunks = writeBatchRef.current.splice(0, writeBatchRef.current.length);
      if (chunks.length === 0) return;
      const joined = chunks.join("");
      term.write(joined);
      linesRef.current = appendTerminalOutput(linesRef.current, joined);
      updatedAtRef.current = Date.now();
      scheduleMetaSync();
    };

    const scheduleOutputFlush = () => {
      if (batchTimerRef.current !== null || batchRafRef.current !== null) return;
      batchTimerRef.current = window.setTimeout(() => {
        batchTimerRef.current = null;
        if (typeof document !== "undefined" && document.hidden) {
          flushOutputBatch();
        } else {
          batchRafRef.current = requestAnimationFrame(flushOutputBatch);
        }
      }, OUTPUT_FLUSH_MS);
    };

    const size = pendingSizeRef.current ?? { cols: term.cols, rows: term.rows };
    const wsUrl = terminalWsUrl({
      target: node,
      sessionId: remoteSessionIdRef.current,
      lastSeq: lastSeqRef.current,
      cols: size.cols,
      rows: size.rows,
    });
    const ws = new WebSocket(wsUrl);
    wsRef.current = ws;

    ws.onopen = () => {
      if (cancelled) return;
      const key = getAdminKey();
      if (key) ws.send(JSON.stringify({ api_key: key }));
      acceptedRef.current = true;
      lastSentSizeRef.current = null;
      statusRef.current = "connected";
      setConnState("connected");
      for (const text of queueRef.current.splice(0, queueRef.current.length)) {
        ws.send(JSON.stringify({ type: "input", text }));
      }
      const curSize = pendingSizeRef.current ?? { cols: term.cols, rows: term.rows };
      if (curSize.cols > 0 && curSize.rows > 0) {
        ws.send(JSON.stringify({ type: "resize", cols: curSize.cols, rows: curSize.rows }));
        lastSentSizeRef.current = { cols: curSize.cols, rows: curSize.rows };
      }
      scheduleMetaSync();
    };

    ws.onmessage = (event) => {
      if (cancelled) return;
      try {
        const msg = JSON.parse(event.data);
        if (msg.type === "ready") {
          if (typeof msg.session_id === "string" && msg.session_id) {
            remoteSessionIdRef.current = msg.session_id;
            onUpdateMetaRef.current(pane.id, {
              remoteSessionId: msg.session_id,
              shell: typeof msg.shell === "string" ? msg.shell : pane.shell,
              cwd: typeof msg.cwd === "string" ? msg.cwd : pane.cwd,
            });
          }
          statusRef.current = "connected";
          setConnState("connected");
          scheduleMetaSync();
        } else if (msg.type === "output") {
          if (typeof msg.seq === "number" && msg.seq > lastSeqRef.current) {
            lastSeqRef.current = msg.seq;
          }
          const text = String(msg.text ?? "");
          const completed = oscTrackerRef.current.feed(text);
          if (completed.length > 0) {
            setLastCmd(completed[completed.length - 1]);
          }
          writeBatchRef.current.push(text);
          scheduleOutputFlush();
          if (statusRef.current !== "connected") {
            statusRef.current = "connected";
            setConnState("connected");
          }
        } else if (msg.type === "exit") {
          flushOutputBatch();
          const line = `[process exited code ${msg.code ?? "unknown"}]`;
          term.write(`\r\n${line}\r\n`);
          linesRef.current = appendTerminalOutput(linesRef.current, `\n${line}\n`);
          statusRef.current = "disconnected";
          exitCodeRef.current = typeof msg.code === "number" ? msg.code : null;
          updatedAtRef.current = Date.now();
          setConnState("disconnected");
          scheduleMetaSync();
        } else if (msg.type === "error") {
          flushOutputBatch();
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
      if (batchTimerRef.current !== null) {
        window.clearTimeout(batchTimerRef.current);
        batchTimerRef.current = null;
      }
      if (batchRafRef.current !== null) {
        cancelAnimationFrame(batchRafRef.current);
        batchRafRef.current = null;
      }
      writeBatchRef.current.length = 0;
      ws.close();
      if (wsRef.current === ws) wsRef.current = null;
    };
    // Reconnect when target node, explicit attachNonce, or manual reconnect changes.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [pane.id, node.nodeId, node.address, node.apiPort, pane.attachNonce, reconnectSeq]);

  // Attach WebGL only while tab is visible, with graceful fallback on context loss.
  useEffect(() => {
    const term = termRef.current;
    if (!term) return;

    if (!tabActive) {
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
      webglRef.current = null;
    }

    return () => {
      webglRef.current?.dispose();
      webglRef.current = null;
    };
  }, [tabActive]);

  // Fit & focus when active tab or focused pane changes without resetting WebGL.
  useEffect(() => {
    const term = termRef.current;
    if (!term || !tabActive) return;
    const raf = requestAnimationFrame(() => {
      const container = hostRef.current;
      if (container && container.clientWidth > 0 && container.clientHeight > 0) {
        try {
          fitRef.current?.fit();
        } catch {
          // ignore layout transitions
        }
      }
      if (focused) {
        term.focus();
        setActiveTerminal(pane.id);
      }
    });
    return () => cancelAnimationFrame(raf);
  }, [tabActive, focused, pane.id, setActiveTerminal]);

  useEffect(() => {
    if (aiBarOpen) {
      requestAnimationFrame(() => aiInputRef.current?.focus());
    }
  }, [aiBarOpen]);

  const runSearch = useCallback(
    (direction: "next" | "prev") => {
      const addon = searchRef.current;
      if (!addon || !searchQuery) return;
      const opts = { caseSensitive: searchCase, regex: searchRegex };
      if (direction === "next") addon.findNext(searchQuery, opts);
      else addon.findPrevious(searchQuery, opts);
    },
    [searchQuery, searchCase, searchRegex],
  );

  const handleExportLog = useCallback(() => {
    const content = serializeRef.current
      ? stripAnsi(serializeRef.current.serialize())
      : linesRef.current.join("\n");
    const filename = `${node.hostname}-${pane.remoteSessionId?.slice(0, 8) ?? "terminal"}.log`;
    const blob = new Blob([content], { type: "text/plain;charset=utf-8" });
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = filename;
    a.click();
    URL.revokeObjectURL(url);
    pushToast({ tone: "success", title: "Exported terminal log", detail: filename });
  }, [node.hostname, pane.remoteSessionId, pushToast]);

  const handleSendToCoder = useCallback(() => {
    if (!lastCmd) return;
    const outputSnippet = lastCmd.output || linesRef.current.slice(-25).join("\n");
    const msg = [
      `Terminal command failed on node \`${node.hostname}\` (${node.os}, shell \`${pane.shell || "shell"}\`) with exit code ${lastCmd.exitCode}.`,
      lastCmd.command ? `Command:\n\`\`\`\n${lastCmd.command}\n\`\`\`` : "",
      `Captured output / stderr:\n\`\`\`\n${outputSnippet.slice(-6000)}\n\`\`\``,
      "Diagnose the failure and propose a concrete fix.",
    ]
      .filter(Boolean)
      .join("\n\n");
    dispatchToAssistant({ text: msg, targetRole: "coder", autoSend: true });
  }, [lastCmd, node.hostname, node.os, pane.shell, dispatchToAssistant]);

  const handleGenerateCommand = useCallback(async () => {
    const reqText = aiPrompt.trim();
    if (!reqText || aiBusy) return;
    const chosenModel = selectFastModel(allNodesRaw, models);
    if (!chosenModel) {
      setAiError("No loaded model available on fast or local node.");
      return;
    }
    setAiBusy(true);
    setAiError("");
    try {
      const cmd = await generateTerminalCommand({
        prompt: reqText,
        os: node.os,
        shell: pane.shell || (node.os === "windows" ? "powershell" : "bash"),
        model: chosenModel,
      });
      if (!cmd) {
        setAiError("Model returned an empty command.");
        return;
      }
      // Stage onto prompt line WITHOUT pressing Enter / auto-executing.
      sendRawToPty(cmd);
      setAiPrompt("");
      setAiBarOpen(false);
      requestAnimationFrame(() => termRef.current?.focus());
    } catch (e) {
      setAiError(e instanceof Error ? e.message : String(e));
    } finally {
      setAiBusy(false);
    }
  }, [aiPrompt, aiBusy, allNodesRaw, models, node.os, pane.shell, sendRawToPty]);

  return (
    <div
      onMouseDown={() => {
        onFocusPane();
        setActiveTerminal(pane.id);
      }}
      className={`relative flex flex-col flex-1 min-w-0 min-h-0 bg-recessed transition-colors ${
        broadcastActive
          ? "ring-2 ring-inset ring-destructive/80 border border-destructive"
          : focused
            ? "border border-accent/60"
            : "border border-border"
      }`}
    >
      {/* Per-pane compact header */}
      <div className="flex items-center gap-1.5 px-2 py-1 border-b border-border bg-elevated/80 text-[10px] shrink-0 overflow-x-auto">
        <span
          className={`dot ${
            connState === "connected"
              ? "bg-emerald-400 border-transparent"
              : connState === "connecting"
                ? "bg-amber-400 border-transparent"
                : "bg-red-500 border-transparent"
          }`}
          title={connState}
        />
        <select
          value={node.nodeId}
          onChange={(e) => {
            lastSeqRef.current = 0;
            onChangeNode(pane.id, e.target.value);
          }}
          className="field px-1 py-0 text-[10px] max-w-[10rem]"
          title="Target Tailscale node"
        >
          {availableNodes.map((n) => (
            <option key={n.nodeId} value={n.nodeId}>
              {n.hostname} ({n.os}){n.isLocal ? " · local" : ` · ${n.address}`}
            </option>
          ))}
        </select>
        <span className="pill px-1 py-0 text-[9px] uppercase">{node.os}</span>
        {pane.remoteSessionId && (
          <span className="pill px-1 py-0 text-[9px] font-mono text-muted" title={`Session ${pane.remoteSessionId}`}>
            {pane.shell || "shell"}·{pane.remoteSessionId.slice(0, 6)}
          </span>
        )}
        {broadcastActive && (
          <span className="px-1 py-0 rounded bg-amber-500/20 border border-amber-500/50 text-amber-200 font-semibold">
            SYNC
          </span>
        )}

        <div className="ml-auto flex items-center gap-1 shrink-0">
          {lastCmd && lastCmd.exitCode !== 0 && (
            <button
              type="button"
              onClick={handleSendToCoder}
              className="px-1.5 py-0.5 rounded border border-red-500/50 bg-red-500/15 text-red-200 hover:bg-red-500/25"
              title={`Command "${lastCmd.command}" exited ${lastCmd.exitCode} — send to Coder`}
            >
              Exit {lastCmd.exitCode} · Send to Coder
            </button>
          )}
          {connState === "disconnected" && (
            <button
              type="button"
              onClick={() => setReconnectSeq((n) => n + 1)}
              className="btn px-1.5 py-0.5 text-[10px] hover:border-accent"
              title="Reconnect and replay missed scrollback"
            >
              Reconnect
            </button>
          )}
          <button
            type="button"
            onClick={() => setAiBarOpen((v) => !v)}
            className={`btn px-1.5 py-0.5 text-[10px] inline-flex items-center gap-1 ${aiBarOpen ? "border-accent text-foreground" : "text-muted hover:text-foreground"}`}
            title="OS-aware command generator (Ctrl+K)"
          >
            <span>AI</span>
            <kbd className="kbd-cap">Ctrl+K</kbd>
          </button>
          <button
            type="button"
            onClick={() => {
              setSearchOpen((v) => {
                const next = !v;
                if (next) requestAnimationFrame(() => searchInputRef.current?.focus());
                return next;
              });
            }}
            className={`btn px-1.5 py-0.5 text-[10px] inline-flex items-center gap-1 ${searchOpen ? "border-accent text-foreground" : "text-muted hover:text-foreground"}`}
            title="Find in terminal (Ctrl+F)"
          >
            <span>Find</span>
            <kbd className="kbd-cap">Ctrl+F</kbd>
          </button>
          <button
            type="button"
            onClick={handleExportLog}
            className="btn px-1.5 py-0.5 text-[10px] text-muted hover:text-foreground"
            title="Export serialized terminal log"
          >
            Log
          </button>
          <button
            type="button"
            onClick={() => onClosePane(pane.id, true)}
            className="btn px-1.5 py-0.5 text-[10px] text-red-300 border-red-500/30 hover:bg-red-500/20"
            title="Kill remote PTY session and close pane"
          >
            Kill
          </button>
          <button
            type="button"
            onClick={() => onClosePane(pane.id, false)}
            className="px-1 py-0.5 text-muted hover:text-foreground"
            title="Detach and close pane (keeps remote PTY alive)"
          >
            ×
          </button>
        </div>
      </div>

      {/* Ctrl+K OS-aware command generator bar */}
      {aiBarOpen && (
        <div
          onKeyDown={(e) => e.stopPropagation()}
          className="relative z-20 flex items-center gap-1.5 px-2 py-1.5 border-b border-accent/40 bg-elevated text-xs shrink-0"
        >
          <span className="pill px-1.5 py-0.5 text-[10px] text-accent shrink-0">
            {node.os} · {pane.shell || (node.os === "windows" ? "powershell" : "bash")}
          </span>
          <input
            ref={aiInputRef}
            type="text"
            value={aiPrompt}
            onChange={(e) => setAiPrompt(e.target.value)}
            onKeyDown={(e) => {
              e.stopPropagation();
              if (e.key === "Enter") {
                e.preventDefault();
                void handleGenerateCommand();
              } else if (e.key === "Escape") {
                e.preventDefault();
                setAiBarOpen(false);
                termRef.current?.focus();
              }
            }}
            placeholder="Describe command to stage (will NOT auto-run)…"
            className="field flex-1 px-2 py-1 text-xs"
            disabled={aiBusy}
          />
          <button
            type="button"
            onClick={() => void handleGenerateCommand()}
            disabled={aiBusy || !aiPrompt.trim()}
            className="btn btn-primary px-2 py-1 text-[11px]"
          >
            {aiBusy ? "…" : "Stage"}
          </button>
          <button
            type="button"
            onClick={() => {
              setAiBarOpen(false);
              termRef.current?.focus();
            }}
            className="btn px-1.5 py-1 text-[11px] text-muted"
          >
            Esc
          </button>
          {aiError && <span className="text-[10px] text-red-400">{aiError}</span>}
        </div>
      )}

      {/* Ctrl+F Search overlay bar */}
      {searchOpen && (
        <div
          onKeyDown={(e) => e.stopPropagation()}
          className="relative z-20 flex items-center gap-1.5 px-2 py-1 border-b border-border bg-elevated text-[11px] shrink-0"
        >
          <input
            ref={searchInputRef}
            type="text"
            value={searchQuery}
            onChange={(e) => {
              const q = e.target.value;
              setSearchQuery(q);
              if (q && searchRef.current) {
                searchRef.current.findNext(q, { caseSensitive: searchCase, regex: searchRegex });
              }
            }}
            onKeyDown={(e) => {
              e.stopPropagation();
              if (e.key === "Enter") {
                e.preventDefault();
                runSearch(e.shiftKey ? "prev" : "next");
              } else if (e.key === "Escape") {
                e.preventDefault();
                setSearchOpen(false);
                termRef.current?.focus();
              }
            }}
            placeholder="Search terminal output…"
            className="field flex-1 px-2 py-0.5 text-[11px]"
          />
          <button
            type="button"
            onClick={() => setSearchCase((v) => !v)}
            className={`btn px-1.5 py-0.5 text-[10px] ${searchCase ? "border-accent text-foreground" : "text-muted"}`}
            title="Case sensitive"
          >
            Aa
          </button>
          <button
            type="button"
            onClick={() => setSearchRegex((v) => !v)}
            className={`btn px-1.5 py-0.5 text-[10px] ${searchRegex ? "border-accent text-foreground" : "text-muted"}`}
            title="Regular expression"
          >
            .*
          </button>
          <button type="button" onClick={() => runSearch("prev")} className="btn px-1.5 py-0.5 text-[10px]">
            Prev
          </button>
          <button type="button" onClick={() => runSearch("next")} className="btn px-1.5 py-0.5 text-[10px]">
            Next
          </button>
          <button
            type="button"
            onClick={() => {
              setSearchOpen(false);
              termRef.current?.focus();
            }}
            className="btn px-1.5 py-0.5 text-[10px] text-muted"
          >
            ×
          </button>
        </div>
      )}

      {/* Xterm host */}
      <div className="ide-terminal-wrap relative flex-1 min-h-0 w-full">
        <div className="h-full w-full" ref={hostRef} />
      </div>
    </div>
  );
}

function SwarmTailView({ active }: { active: boolean }) {
  const [events, setEvents] = useState<SwarmTailEvent[]>([]);
  const [paused, setPaused] = useState(false);
  const [filter, setFilter] = useState("");
  const [connected, setConnected] = useState(false);
  const [error, setError] = useState("");
  const pausedRef = useRef(paused);
  pausedRef.current = paused;
  const backoffRef = useRef(1500);
  const feedRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    let cancelled = false;
    let retryTimer: number | null = null;
    let controller: AbortController | null = null;

    const scheduleReconnect = (errMsg = "") => {
      if (cancelled) return;
      setConnected(false);
      setError(errMsg);
      const delay = backoffRef.current;
      backoffRef.current = Math.min(10_000, Math.round(delay * 1.5));
      retryTimer = window.setTimeout(connect, delay);
    };

    const connect = () => {
      if (cancelled) return;
      controller = new AbortController();
      setConnected(true);
      setError("");
      void streamSwarmTail(
        (ev) => {
          backoffRef.current = 1500;
          if (pausedRef.current) return;
          setEvents((prev) => {
            if (prev.some((p) => p.seq === ev.seq)) return prev;
            return [...prev, ev].slice(-TAIL_EVENT_LIMIT);
          });
        },
        controller.signal,
      )
        .then(() => {
          // Reconnect cleanly even if SSE stream ends with clean EOF
          scheduleReconnect("");
        })
        .catch((err) => {
          scheduleReconnect(err instanceof Error ? err.message : String(err));
        });
    };

    connect();
    return () => {
      cancelled = true;
      if (retryTimer !== null) window.clearTimeout(retryTimer);
      controller?.abort();
    };
  }, []);

  useEffect(() => {
    if (!paused && active && feedRef.current) {
      feedRef.current.scrollTop = feedRef.current.scrollHeight;
    }
  }, [events.length, paused, active]);

  const filtered = useMemo(() => {
    const q = filter.trim().toLowerCase();
    if (!q) return events;
    return events.filter((ev) =>
      [ev.kind, ev.source_node, ev.target_node, ev.tool, ev.stage_id, ev.status, ev.message, ev.stdout, ev.stderr]
        .filter(Boolean)
        .join(" ")
        .toLowerCase()
        .includes(q),
    );
  }, [events, filter]);

  return (
    <div className={`flex flex-col h-full w-full bg-[#09090b] ${active ? "" : "hidden"}`}>
      <div className="flex items-center gap-2 px-2 py-1 border-b border-border bg-raised text-[11px] shrink-0">
        <span className={`dot ${connected ? "bg-emerald-400 border-transparent" : "bg-red-500 border-transparent"}`} />
        <span className="text-muted">{connected ? "live SSE stream" : `reconnecting${error ? ` (${error})` : ""}`}</span>
        <input
          type="text"
          value={filter}
          onChange={(e) => setFilter(e.target.value)}
          placeholder="Filter node, tool, stage, status…"
          className="field px-2 py-0.5 text-[11px] flex-1 max-w-[18rem]"
        />
        <button
          type="button"
          onClick={() => setPaused((v) => !v)}
          className={`btn px-2 py-0.5 text-[10px] ${paused ? "border-amber-400 text-amber-200" : "text-muted"}`}
        >
          {paused ? "Resume" : "Pause"}
        </button>
        <button
          type="button"
          onClick={() => setEvents([])}
          className="btn px-2 py-0.5 text-[10px] text-muted hover:text-foreground"
        >
          Clear
        </button>
      </div>
      <div ref={feedRef} className="flex-1 min-h-0 overflow-y-auto p-2 font-mono text-[11px] space-y-1.5">
        {filtered.length === 0 ? (
          <div className="text-muted text-xs py-6 text-center">
            Waiting for live MCP tool dispatches and pipeline execution events…
          </div>
        ) : (
          filtered.map((ev) => {
            const statusColor =
              ev.status === "ok"
                ? "text-emerald-300 border-emerald-500/40 bg-emerald-500/10"
                : ev.status === "error"
                  ? "text-red-300 border-red-500/40 bg-red-500/10"
                  : ev.status === "approval_required"
                    ? "text-amber-300 border-amber-500/40 bg-amber-500/10"
                    : "text-accent border-accent/40 bg-accent/10";
            return (
              <div key={ev.seq} className="rounded border border-border/70 bg-panel/75 px-2 py-1 space-y-1">
                <div className="flex flex-wrap items-center gap-1.5 metric-num">
                  <span className="text-[10px] text-muted">
                    {new Date(ev.timestamp_ms).toLocaleTimeString()}
                  </span>
                  <span className="pill px-1 py-0 text-[9px] text-foreground">
                    {ev.source_node} → {ev.target_node}
                  </span>
                  <span className={`px-1 py-0 rounded border text-[9px] ${statusColor}`}>
                    {ev.status}
                    {ev.exit_code != null ? ` (${ev.exit_code})` : ""}
                  </span>
                  {ev.tool && <span className="text-sky-300">{ev.tool}</span>}
                  {ev.stage_id && <span className="text-accent">stage:{ev.stage_id}</span>}
                  {ev.latency_ms != null && <span className="text-[10px] text-muted">{ev.latency_ms}ms</span>}
                </div>
                {ev.message && <div className="text-foreground/90">{ev.message}</div>}
                {ev.stdout && (
                  <pre className="whitespace-pre-wrap break-words text-emerald-200/90 bg-black/30 rounded p-1 text-[10px]">
                    {ev.stdout.length > TAIL_PREVIEW_CHARS
                      ? `${ev.stdout.slice(0, TAIL_PREVIEW_CHARS)}\n…[truncated]`
                      : ev.stdout}
                  </pre>
                )}
                {ev.stderr && (
                  <pre className="whitespace-pre-wrap break-words text-red-300 bg-red-950/30 rounded p-1 text-[10px]">
                    {ev.stderr.length > TAIL_PREVIEW_CHARS
                      ? `${ev.stderr.slice(0, TAIL_PREVIEW_CHARS)}\n…[truncated]`
                      : ev.stderr}
                  </pre>
                )}
              </div>
            );
          })
        )}
      </div>
    </div>
  );
}

function shellQuote(path: string): string {
  return `'${path.split("'").join(`'\\''`)}'`;
}

export const TerminalPanel = memo(function TerminalPanel() {
  const {
    setActiveTerminal,
    refreshWorkspaceFiles,
    setTerminalTabsSnapshot,
    terminalAction,
    clearTerminalAction,
    pushToast,
  } = useWorkspace();
  const { commandPaletteOpen } = useCommandPalette();
  const [nodesRaw, setNodesRaw] = useState<NodeInfo[]>([]);
  const [localNodeId, setLocalNodeId] = useState("");
  const [models, setModels] = useState<ModelInfo[]>([]);

  const availableNodes = useMemo(
    () => buildNodeTargets(nodesRaw, localNodeId),
    [nodesRaw, localNodeId],
  );

  const [tabs, setTabs] = useState<TerminalTabGroup[]>(() => {
    const paneId = crypto.randomUUID();
    return [
      {
        id: crypto.randomUUID(),
        name: "Shell 1",
        splitDirection: "horizontal",
        broadcastInput: false,
        panes: [
          {
            id: paneId,
            nodeId: "local",
            remoteSessionId: null,
            attachNonce: 1,
            shell: "",
            cwd: "",
            cols: 80,
            rows: 24,
          },
        ],
      },
    ];
  });
  const [activeTabId, setActiveTabId] = useState<string>(() => tabs[0].id);
  const [focusedPaneByTab, setFocusedPaneByTab] = useState<Record<string, string>>(() => ({
    [tabs[0].id]: tabs[0].panes[0].id,
  }));
  const [selectedTargetNodeId, setSelectedTargetNodeId] = useState<string>("");

  const [sessionPickerOpen, setSessionPickerOpen] = useState(false);
  const [discoveredSessions, setDiscoveredSessions] = useState<DiscoveredSessionEntry[]>([]);
  const [sessionsLoading, setSessionsLoading] = useState(false);

  const paneSendersRef = useRef<Map<string, (data: string) => void>>(new Map());
  const tabsRef = useRef(tabs);
  tabsRef.current = tabs;
  const nextTabNumberRef = useRef(2);

  useEffect(() => {
    void refreshWorkspaceFiles();
    let cancelled = false;
    const poll = async () => {
      try {
        const [h, n, m] = await Promise.all([
          health().catch(() => null),
          listNodes().catch(() => [] as NodeInfo[]),
          listModels().catch(() => [] as ModelInfo[]),
        ]);
        if (cancelled) return;
        if (h?.node_id) setLocalNodeId(h.node_id);
        if (n.length > 0) setNodesRaw(n);
        if (m.length > 0) setModels(m);
      } catch {
        // ignore transient discovery failure
      }
    };
    void poll();
    const timer = window.setInterval(() => void poll(), 8000);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, [refreshWorkspaceFiles]);

  // Resolve initial `"local"` placeholder nodeId once real local node ID is known.
  useEffect(() => {
    const preferred = availableNodes.find((n) => n.isLocal) ?? availableNodes[0];
    if (!preferred) return;
    if (!selectedTargetNodeId) setSelectedTargetNodeId(preferred.nodeId);
    setTabs((prev) =>
      prev.map((tab) => ({
        ...tab,
        panes: tab.panes.map((p) =>
          p.nodeId === "local" && preferred.nodeId !== "local"
            ? { ...p, nodeId: preferred.nodeId }
            : p,
        ),
      })),
    );
  }, [availableNodes, selectedTargetNodeId]);

  const activeGroup = useMemo(
    () => tabs.find((t) => t.id === activeTabId) ?? null,
    [tabs, activeTabId],
  );

  const registerSender = useCallback((paneId: string, sender: ((data: string) => void) | null) => {
    if (sender) paneSendersRef.current.set(paneId, sender);
    else paneSendersRef.current.delete(paneId);
  }, []);

  const handleBroadcastInput = useCallback(
    (tabId: string, _sourcePaneId: string, data: string) => {
      const group = tabsRef.current.find((t) => t.id === tabId);
      if (!group || !group.broadcastInput) return;
      for (const p of group.panes) {
        paneSendersRef.current.get(p.id)?.(data);
      }
    },
    [],
  );

  const resolveNode = useCallback(
    (nodeId: string): TerminalNodeTarget => {
      return (
        availableNodes.find((n) => n.nodeId === nodeId) ??
        availableNodes.find((n) => n.isLocal) ??
        availableNodes[0]
      );
    },
    [availableNodes],
  );

  const createNewTab = useCallback(
    (nodeIdOverride?: string, remoteSessionId: string | null = null, shell = "", cwd = "") => {
      const targetNode = resolveNode(nodeIdOverride || selectedTargetNodeId);
      const paneId = crypto.randomUUID();
      const tabId = crypto.randomUUID();
      const num = nextTabNumberRef.current++;
      const newTab: TerminalTabGroup = {
        id: tabId,
        name: `${targetNode.hostname} #${num}`,
        splitDirection: "horizontal",
        broadcastInput: false,
        panes: [
          {
            id: paneId,
            nodeId: targetNode.nodeId,
            remoteSessionId,
            attachNonce: 1,
            shell,
            cwd,
            cols: 80,
            rows: 24,
          },
        ],
      };
      setTabs((prev) => [...prev, newTab]);
      setActiveTabId(tabId);
      setFocusedPaneByTab((prev) => ({ ...prev, [tabId]: paneId }));
      setActiveTerminal(paneId);
    },
    [resolveNode, selectedTargetNodeId, setActiveTerminal],
  );

  const splitActiveTab = useCallback(
    (direction: SplitDirection) => {
      if (!activeGroup) return;
      if (activeGroup.panes.length >= 4) return;
      const targetNode = resolveNode(selectedTargetNodeId);
      const paneId = crypto.randomUUID();
      setTabs((prev) =>
        prev.map((tab) =>
          tab.id === activeGroup.id
            ? {
                ...tab,
                splitDirection: direction,
                panes: [
                  ...tab.panes,
                  {
                    id: paneId,
                    nodeId: targetNode.nodeId,
                    remoteSessionId: null,
                    attachNonce: 1,
                    shell: "",
                    cwd: "",
                    cols: 80,
                    rows: 24,
                  },
                ],
              }
            : tab,
        ),
      );
      setFocusedPaneByTab((prev) => ({ ...prev, [activeGroup.id]: paneId }));
      setActiveTerminal(paneId);
    },
    [activeGroup, resolveNode, selectedTargetNodeId, setActiveTerminal],
  );

  const toggleBroadcast = useCallback((tabId: string) => {
    setTabs((prev) =>
      prev.map((tab) =>
        tab.id === tabId ? { ...tab, broadcastInput: !tab.broadcastInput } : tab,
      ),
    );
  }, []);

  const updatePaneMeta = useCallback((paneId: string, patch: Partial<TerminalPaneState>) => {
    setTabs((prev) =>
      prev.map((tab) => ({
        ...tab,
        panes: tab.panes.map((p) => (p.id === paneId ? { ...p, ...patch } : p)),
      })),
    );
  }, []);

  const changePaneNode = useCallback((paneId: string, nodeId: string) => {
    setTabs((prev) =>
      prev.map((tab) => ({
        ...tab,
        panes: tab.panes.map((p) =>
          p.id === paneId
            ? { ...p, nodeId, remoteSessionId: null, attachNonce: p.attachNonce + 1 }
            : p,
        ),
      })),
    );
  }, []);

  const closePane = useCallback(
    async (tabId: string, paneId: string, killRemote: boolean) => {
      const group = tabs.find((t) => t.id === tabId);
      const targetPane = group?.panes.find((p) => p.id === paneId);
      if (killRemote && targetPane?.remoteSessionId) {
        const targetNode = resolveNode(targetPane.nodeId);
        try {
          await deleteTerminalSession(targetPane.remoteSessionId, buildNodeHttpBase(targetNode));
        } catch {
          // ignore if session already exited
        }
      }
      setTabs((prev) => {
        const next: TerminalTabGroup[] = [];
        for (const tab of prev) {
          if (tab.id !== tabId) {
            next.push(tab);
            continue;
          }
          const remaining = tab.panes.filter((p) => p.id !== paneId);
          if (remaining.length > 0) {
            next.push({ ...tab, panes: remaining });
          }
        }
        return next;
      });
      if (activeTabId === tabId && group && group.panes.length <= 1) {
        const remainingTabs = tabs.filter((t) => t.id !== tabId);
        setActiveTabId(remainingTabs[0]?.id ?? TAIL_TAB_ID);
      }
    },
    [tabs, activeTabId, resolveNode],
  );

  const closeTabGroup = useCallback(
    (tabId: string) => {
      const remaining = tabs.filter((t) => t.id !== tabId);
      setTabs(remaining);
      if (activeTabId === tabId) {
        setActiveTabId(remaining[0]?.id ?? TAIL_TAB_ID);
      }
    },
    [tabs, activeTabId],
  );

  const refreshDiscoveredSessions = useCallback(async () => {
    setSessionsLoading(true);
    try {
      const onlineNodes = availableNodes.filter((n) => n.online);
      const results = await Promise.all(
        onlineNodes.map(async (node) => {
          try {
            const list = await listTerminalSessions(buildNodeHttpBase(node));
            return list.map((session) => ({ node, session }));
          } catch {
            return [] as DiscoveredSessionEntry[];
          }
        }),
      );
      setDiscoveredSessions(results.flat());
    } finally {
      setSessionsLoading(false);
    }
  }, [availableNodes]);

  const handleCreateExplicitSession = useCallback(async () => {
    const targetNode = resolveNode(selectedTargetNodeId);
    try {
      const created = await createTerminalSession({ cols: 80, rows: 24 }, buildNodeHttpBase(targetNode));
      createNewTab(targetNode.nodeId, created.session_id, created.shell, created.cwd);
      setSessionPickerOpen(false);
      pushToast({
        tone: "success",
        title: `Spawned PTY session on ${targetNode.hostname}`,
        detail: created.session_id.slice(0, 8),
      });
    } catch {
      createNewTab(targetNode.nodeId);
      setSessionPickerOpen(false);
    }
  }, [resolveNode, selectedTargetNodeId, createNewTab, pushToast]);

  // Publish live terminal tab list for Command Palette
  useEffect(() => {
    setTerminalTabsSnapshot(
      tabs.map((tab) => {
        const firstNode = resolveNode(tab.panes[0]?.nodeId ?? "");
        return {
          id: tab.id,
          name: tab.name,
          nodeName: firstNode.hostname,
          os: firstNode.os,
        };
      }),
    );
  }, [tabs, resolveNode, setTerminalTabsSnapshot]);

  // Consume terminal actions dispatched from Command Palette / empty state cards
  useEffect(() => {
    if (!terminalAction) return;
    const act = terminalAction;
    clearTerminalAction();
    let stageTimer: number | null = null;

    // Type a staged command into an existing pane. The text has no newline, so
    // the shell never runs it until the operator presses Enter.
    const stageInto = (groupId: string, command: string) => {
      const group = tabsRef.current.find((tab) => tab.id === groupId);
      if (!group) return;
      const focusedId = focusedPaneByTab[group.id];
      const paneId =
        group.panes.find((pane) => pane.id === focusedId)?.id ?? group.panes[0]?.id;
      const sender = paneId ? paneSendersRef.current.get(paneId) : undefined;
      if (sender) {
        sender(command);
        return;
      }
      window.dispatchEvent(new CustomEvent("lm-swarm-terminal-line", { detail: command }));
    };

    if (act.kind === "open-tail") {
      setActiveTabId(TAIL_TAB_ID);
    } else if (act.kind === "focus-tab" && act.tabId) {
      setActiveTabId(act.tabId);
    } else if (act.kind === "new-tab") {
      createNewTab(act.nodeId);
    } else if (act.kind === "reveal") {
      const cwd = act.cwd || ".";
      const group = tabs.find((tab) => tab.id === activeTabId);
      const paneId = group ? focusedPaneByTab[group.id] ?? group.panes[0]?.id : undefined;
      if (paneId && paneSendersRef.current.has(paneId)) {
        window.dispatchEvent(new CustomEvent("lm-swarm-terminal-line", { detail: `cd ${shellQuote(cwd)}\n` }));
      } else {
        createNewTab(act.nodeId, null, "", cwd);
      }
    } else if (act.kind === "stage-command") {
      // Never stage a control character: a newline would press Enter.
      const command = (act.command ?? "").replace(/[\r\n]+/g, " ").trimEnd();
      if (command.length > 0) {
        const existing = tabs.find((tab) => tab.panes[0]?.nodeId === act.nodeId);
        if (existing) {
          setActiveTabId(existing.id);
          stageTimer = window.setTimeout(() => stageInto(existing.id, command), 0);
        } else {
          createNewTab(act.nodeId);
          stageTimer = window.setTimeout(() => {
            const created = tabsRef.current.find(
              (tab) => tab.panes[0]?.nodeId === act.nodeId,
            );
            if (created) {
              setActiveTabId(created.id);
              stageInto(created.id, command);
            } else {
              window.dispatchEvent(
                new CustomEvent("lm-swarm-terminal-line", { detail: command }),
              );
            }
          }, 400);
        }
      }
    }

    return () => {
      if (stageTimer !== null) window.clearTimeout(stageTimer);
    };
  }, [terminalAction, clearTerminalAction, createNewTab, tabs, activeTabId, focusedPaneByTab]);

  // Escape closes session picker popover cleanly unless Command Palette is on top
  useEffect(() => {
    if (!sessionPickerOpen || commandPaletteOpen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.stopPropagation();
        setSessionPickerOpen(false);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [sessionPickerOpen, commandPaletteOpen]);

  return (
    <div className="ide-terminal-panel relative flex flex-col h-full min-h-0 border-t border-border bg-surface">
      {/* Top Tab & Swarm Control Bar */}
      <div className="flex items-center gap-1 px-2 py-1 border-b border-border bg-raised shrink-0 overflow-x-auto">
        <h2 className="text-[10px] uppercase tracking-wider text-muted shrink-0 mr-1">Terminal</h2>

        <div className="flex items-center gap-1 flex-1 min-w-0 overflow-x-auto">
          {tabs.map((tab) => {
            const isActive = tab.id === activeTabId;
            return (
              <div
                key={tab.id}
                onClick={() => setActiveTabId(tab.id)}
                className={`group inline-flex items-center gap-1.5 px-2 py-1 text-xs border rounded-t cursor-pointer shrink-0 ${
                  isActive
                    ? tab.broadcastInput
                      ? "border-amber-500 text-amber-200 bg-amber-500/10"
                      : "border-accent text-foreground bg-surface"
                    : "border-transparent text-muted hover:text-foreground hover:border-border"
                }`}
              >
                <span>{tab.name}</span>
                {tab.panes.length > 1 && (
                  <span className="pill px-1 py-0 text-[9px]">{tab.panes.length}</span>
                )}
                {tab.broadcastInput && (
                  <span className="text-[9px] text-amber-300 font-semibold">SYNC</span>
                )}
                <button
                  type="button"
                  onClick={(e) => {
                    e.stopPropagation();
                    closeTabGroup(tab.id);
                  }}
                  className="ml-0.5 opacity-0 group-hover:opacity-100 p-0.5 text-[10px] text-muted hover:text-foreground"
                  title="Close tab (detaches PTY sessions)"
                >
                  ×
                </button>
              </div>
            );
          })}

          <button
            type="button"
            onClick={() => setActiveTabId(TAIL_TAB_ID)}
            className={`inline-flex items-center gap-1 px-2 py-1 text-xs border rounded-t cursor-pointer shrink-0 ${
              activeTabId === TAIL_TAB_ID
                ? "border-accent text-foreground bg-surface"
                : "border-transparent text-muted hover:text-foreground hover:border-border"
            }`}
          >
            <span>Swarm / MCP Tail</span>
          </button>
        </div>

        {/* Right controls */}
        <div className="flex items-center gap-1 shrink-0">
          <select
            value={selectedTargetNodeId}
            onChange={(e) => setSelectedTargetNodeId(e.target.value)}
            className="field px-1.5 py-0.5 text-[11px] max-w-[10rem]"
            title="Target node for new terminal or split pane"
          >
            {availableNodes.map((n) => (
              <option key={n.nodeId} value={n.nodeId}>
                {n.hostname} ({n.os})
              </option>
            ))}
          </select>
          <button
            type="button"
            onClick={() => createNewTab()}
            className="btn px-2 py-0.5 text-xs hover:bg-surface"
            title="Open new terminal tab on selected node"
          >
            +
          </button>
          {activeGroup && (
            <>
              <button
                type="button"
                onClick={() => splitActiveTab("horizontal")}
                disabled={activeGroup.panes.length >= 4}
                className="btn px-1.5 py-0.5 text-[11px] text-muted hover:text-foreground"
                title="Split horizontally (side-by-side)"
              >
                ◫ H
              </button>
              <button
                type="button"
                onClick={() => splitActiveTab("vertical")}
                disabled={activeGroup.panes.length >= 4}
                className="btn px-1.5 py-0.5 text-[11px] text-muted hover:text-foreground"
                title="Split vertically (stacked)"
              >
                ⬓ V
              </button>
              {activeGroup.panes.length > 1 && (
                <TactileSwitch
                  pressed={activeGroup.broadcastInput}
                  variant="danger"
                  onClick={() => toggleBroadcast(activeGroup.id)}
                  label={activeGroup.broadcastInput ? "Sync Panes: ON" : "Sync Panes"}
                  title="Mirror keystrokes simultaneously to all panes in this split group"
                />
              )}
            </>
          )}
          <button
            type="button"
            onClick={() => {
              const next = !sessionPickerOpen;
              setSessionPickerOpen(next);
              if (next) void refreshDiscoveredSessions();
            }}
            className={`btn px-2 py-0.5 text-[11px] ${
              sessionPickerOpen ? "border-accent text-foreground" : "text-muted hover:text-foreground"
            }`}
            title="List, reattach, or kill persistent remote PTY sessions"
          >
            Sessions
          </button>
        </div>
      </div>

      {/* Unmistakable Broadcast Input Banner */}
      {activeGroup && activeGroup.broadcastInput && activeGroup.panes.length > 1 && (
        <div className="flex items-center justify-between px-3 py-1 bg-destructive/20 border-b border-destructive/70 text-[11px] text-destructive shrink-0">
          <span>
            <strong>BROADCAST INPUT ACTIVE</strong> — keystrokes are mirrored to all{" "}
            {activeGroup.panes.length} panes simultaneously.
          </span>
          <button
            type="button"
            onClick={() => toggleBroadcast(activeGroup.id)}
            className="btn px-2 py-0.5 border-destructive/60 text-destructive text-[10px]"
          >
            Disable Sync
          </button>
        </div>
      )}

      {/* Session Picker / Reattach Popover */}
      {sessionPickerOpen && (
        <div className="absolute top-9 right-2 z-30 w-[30rem] max-w-[92vw] max-h-[75%] flex flex-col rounded-md border border-border-strong bg-surface shadow-2xl">
          <div className="flex items-center justify-between px-3 py-2 border-b border-border bg-raised">
            <span className="text-xs font-medium text-foreground">Persistent PTY Sessions</span>
            <div className="flex items-center gap-1.5">
              <button
                type="button"
                onClick={() => void handleCreateExplicitSession()}
                className="btn btn-primary px-2 py-0.5 text-[10px]"
              >
                + Spawn on {resolveNode(selectedTargetNodeId).hostname}
              </button>
              <button
                type="button"
                onClick={() => void refreshDiscoveredSessions()}
                className="btn px-2 py-0.5 text-[10px]"
                disabled={sessionsLoading}
              >
                {sessionsLoading ? "…" : "Refresh"}
              </button>
              <button
                type="button"
                onClick={() => setSessionPickerOpen(false)}
                className="btn px-1.5 py-0.5 text-[10px] text-muted"
              >
                ×
              </button>
            </div>
          </div>
          <div className="flex-1 overflow-y-auto p-2 space-y-1.5 text-xs">
            {discoveredSessions.length === 0 ? (
              <div className="card text-center py-4 px-3 space-y-2">
                <div className="text-foreground font-medium">No Active PTY Sessions Found</div>
                <div className="text-[11px] text-muted">
                  Spawn a persistent PTY session on {resolveNode(selectedTargetNodeId).hostname} or refresh online nodes.
                </div>
                <div className="flex items-center justify-center gap-1.5">
                  <button
                    type="button"
                    onClick={() => void handleCreateExplicitSession()}
                    className="btn btn-primary px-2.5 py-1 text-[10px]"
                  >
                    New Node Terminal
                  </button>
                  <button
                    type="button"
                    onClick={() => void refreshDiscoveredSessions()}
                    className="btn px-2.5 py-1 text-[10px]"
                  >
                    Refresh
                  </button>
                </div>
              </div>
            ) : (
              discoveredSessions.map(({ node, session }) => (
                <div
                  key={`${node.nodeId}:${session.session_id}`}
                  className="flex items-center justify-between gap-2 rounded border border-border bg-elevated/50 px-2.5 py-1.5"
                >
                  <div className="min-w-0 flex-1">
                    <div className="flex items-center gap-1.5">
                      <span className="font-medium text-foreground">{node.hostname}</span>
                      <span className="pill px-1 py-0 text-[9px] uppercase">{node.os}</span>
                      <span className="font-mono text-[10px] text-accent">{session.session_id.slice(0, 8)}</span>
                      <span className={`text-[10px] ${session.alive ? "text-success" : "text-destructive"}`}>
                        {session.alive ? "alive" : `exited(${session.exit_code ?? "?"})`}
                      </span>
                    </div>
                    <div className="text-[10px] text-muted truncate metric-num">
                      {session.shell} · {session.cwd} · clients:{session.attached_clients} · seq:{session.last_seq}
                    </div>
                  </div>
                  <div className="flex items-center gap-1 shrink-0">
                    <button
                      type="button"
                      onClick={() => {
                        createNewTab(node.nodeId, session.session_id, session.shell, session.cwd);
                        setSessionPickerOpen(false);
                        pushToast({
                          tone: "info",
                          title: `Reattached to ${node.hostname}`,
                          detail: `session ${session.session_id.slice(0, 8)} · seq ${session.last_seq}`,
                        });
                      }}
                      className="btn px-2 py-0.5 text-[10px] border-accent/60 hover:bg-accent/20"
                    >
                      Reattach
                    </button>
                    <button
                      type="button"
                      onClick={async () => {
                        await deleteTerminalSession(session.session_id, buildNodeHttpBase(node)).catch(() => {});
                        void refreshDiscoveredSessions();
                      }}
                      className="btn px-2 py-0.5 text-[10px] text-destructive border-destructive/40 hover:bg-destructive/20"
                    >
                      Kill
                    </button>
                  </div>
                </div>
              ))
            )}
          </div>
        </div>
      )}

      {/* Main terminal viewport */}
      <div className="flex-1 relative min-h-0 overflow-hidden">
        {tabs.map((tab) => {
          const tabActive = tab.id === activeTabId;
          const focusedPaneId = focusedPaneByTab[tab.id] ?? tab.panes[0]?.id;
          return (
            <div
              key={tab.id}
              className={`h-full w-full flex ${tab.splitDirection === "horizontal" ? "flex-row" : "flex-col"} ${
                tabActive ? "" : "hidden"
              }`}
            >
              {tab.panes.map((pane) => (
                <TerminalPaneView
                  key={pane.id}
                  pane={pane}
                  tabActive={tabActive}
                  focused={focusedPaneId === pane.id}
                  broadcastActive={tab.broadcastInput && tab.panes.length > 1}
                  node={resolveNode(pane.nodeId)}
                  availableNodes={availableNodes}
                  allNodesRaw={nodesRaw}
                  models={models}
                  onFocusPane={() =>
                    setFocusedPaneByTab((prev) => ({ ...prev, [tab.id]: pane.id }))
                  }
                  onChangeNode={changePaneNode}
                  onUpdatePaneMeta={updatePaneMeta}
                  onBroadcastInput={(srcId, data) => handleBroadcastInput(tab.id, srcId, data)}
                  registerSender={registerSender}
                  onClosePane={(pid, killRemote) => void closePane(tab.id, pid, killRemote)}
                />
              ))}
            </div>
          );
        })}

        <SwarmTailView active={activeTabId === TAIL_TAB_ID} />
      </div>
    </div>
  );
});
