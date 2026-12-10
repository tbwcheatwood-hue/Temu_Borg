// IDE workspace state. Kept intentionally small and derived from the real
// filesystem/backend APIs; nothing here is simulated.
import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react";
import { fsList, fsWorkspace, getAdminKey, type FsEntry } from "./api";
import { parsePersistedLayout, parsePersistedTheme } from "./topologyHelpers";

export type UiTheme = "copper-slate" | "lavender-olive";
export type CenterView = "editor" | "topology";
export type CenterTab = { kind: "files" } | { kind: "chat" } | { kind: "triage" };

export interface DiagnoseRequest {
  id: string;
  nodeId?: string;
  nodeName?: string;
  jobId?: string;
  traceId?: string;
  model?: string;
}

export interface ToastItem {
  id: string;
  title: string;
  detail?: string;
  tone: "info" | "success" | "warning" | "danger";
  durationMs?: number;
  action?: { label: string; onClick: () => void };
}

export interface TerminalTabSummary {
  id: string;
  name: string;
  nodeName: string;
  os: string;
}

export interface TerminalCommandAction {
  id: string;
  kind: "new-tab" | "focus-tab" | "open-tail" | "reveal" | "stage-command";
  nodeId?: string;
  tabId?: string;
  cwd?: string;
  /** Text typed into the node's terminal without pressing Enter. */
  command?: string;
}

export interface ChatAttachmentRequest {
  id: string;
  kind: "file" | "folder";
  path: string;
  name: string;
}

export interface PipelineLaunchRequest {
  id: string;
  prompt?: string;
  autoRun?: boolean;
}

const THEME_STORAGE_KEY = "lm-swarm.theme";
const LAYOUT_STORAGE_KEY = "lm-swarm.layout.v1";
const CENTER_TAB_KEY = "lm-swarm.center-tab.v1";

const DEFAULT_SIDEBAR_WIDTH = 24;
const DEFAULT_TERMINAL_HEIGHT = 32;
const DEFAULT_ASSISTANT_WIDTH = 26;

interface PersistedLayout {
  sidebarWidth: number;
  terminalHeight: number;
  assistantWidth: number;
  sidebarCollapsed: boolean;
  terminalCollapsed: boolean;
  assistantVisible: boolean;
}

function loadTheme(): UiTheme {
  try {
    return parsePersistedTheme(localStorage.getItem(THEME_STORAGE_KEY));
  } catch {
    return "copper-slate";
  }
}

function loadLayout(): PersistedLayout {
  try {
    return parsePersistedLayout(localStorage.getItem(LAYOUT_STORAGE_KEY));
  } catch {
    return parsePersistedLayout(null);
  }
}

export interface OpenFile {
  id: string;
  path: string;
  name: string;
  language: string;
  content: string;
  dirty: boolean;
  loaded?: boolean;
}

export interface EditorBridge {
  fileId: string;
  filePath: string;
  insertAtCursor: (text: string) => boolean;
  jumpToLine: (line: number, column?: number) => boolean;
}

export interface PendingEditorJump {
  path: string;
  line: number;
  column?: number;
  token: number;
}

export interface AssistantDraftDispatch {
  id: string;
  text: string;
  targetRole?: "coder" | "fast";
  autoSend?: boolean;
}

export interface InsertAtCursorResult {
  ok: boolean;
  filePath?: string;
  error?: string;
}

export interface TerminalSession {
  id: string;
  name: string;
  cols: number;
  rows: number;
}

export interface EditorSelection {
  filePath: string;
  fileName: string;
  language: string;
  text: string;
  startLine: number;
  endLine: number;
  cursorLine: number;
  cursorCol: number;
  hasSelection: boolean;
}

export interface TerminalContextSnapshot {
  sessionId: string;
  sessionName: string;
  lines: string[];
  status: "connecting" | "connected" | "disconnected";
  exitCode?: number | null;
  updatedAt: number;
}

export interface TerminalContextMeta {
  sessionName: string;
  lineCount: number;
  status: "connecting" | "connected" | "disconnected";
}

export interface WorkspaceFileEntry {
  path: string;
  name: string;
}

interface WorkspaceState {
  openFiles: OpenFile[];
  activeFileId: string | null;
  activeFile: OpenFile | null;
  setActiveFile: (id: string | null) => void;
  openFile: (path: string) => void;
  openFileAtLine: (path: string, line: number, column?: number) => void;
  pendingEditorJump: PendingEditorJump | null;
  clearPendingEditorJump: () => void;
  pendingAssistantDraft: AssistantDraftDispatch | null;
  dispatchToAssistant: (draft: Omit<AssistantDraftDispatch, "id">) => void;
  clearAssistantDraft: () => void;
  updateFileContent: (id: string, content: string, dirty?: boolean) => void;
  markFileLoaded: (id: string) => void;
  reloadOpenFile: (path: string, content: string, markClean?: boolean) => void;
  setFileDirty: (id: string, dirty: boolean) => void;
  closeFile: (id: string) => void;
  closeOthers: (id: string) => void;
  closeAllFiles: () => void;
  renameOpenPaths: (from: string, to: string) => void;
  registerEditorBridge: (bridge: EditorBridge | null) => void;
  insertAtCursor: (text: string) => InsertAtCursorResult;
  editorSelection: EditorSelection | null;
  setEditorSelection: (sel: EditorSelection | null) => void;
  terminalSessions: TerminalSession[];
  activeTerminalId: string | null;
  addTerminal: () => void;
  removeTerminal: (id: string) => void;
  setActiveTerminal: (id: string | null) => void;
  setTerminalSize: (id: string, cols: number, rows: number) => void;
  registerTerminalReader: (sessionId: string, reader: () => TerminalContextSnapshot) => void;
  unregisterTerminalReader: (sessionId: string) => void;
  getActiveTerminalContext: () => TerminalContextSnapshot | null;
  terminalContexts: Record<string, TerminalContextMeta>;
  updateTerminalMeta: (sessionId: string, meta: TerminalContextMeta) => void;
  workspaceFiles: WorkspaceFileEntry[];
  refreshWorkspaceFiles: (force?: boolean) => Promise<void>;
  mergeWorkspaceEntries: (dir: string, entries: FsEntry[]) => void;
  sidebarWidth: number;
  setSidebarWidth: (v: number) => void;
  terminalHeight: number;
  setTerminalHeight: (v: number) => void;
  assistantWidth: number;
  setAssistantWidth: (v: number) => void;
  assistantVisible: boolean;
  setAssistantVisible: (v: boolean) => void;
  sidebarCollapsed: boolean;
  setSidebarCollapsed: (v: boolean) => void;
  terminalCollapsed: boolean;
  setTerminalCollapsed: (v: boolean) => void;
  zenMode: boolean;
  toggleZenMode: () => void;
  resetPaneSize: (pane: "sidebar" | "terminal" | "assistant") => void;
  theme: UiTheme;
  setTheme: (t: UiTheme) => void;
  pushToast: (toast: Omit<ToastItem, "id">) => string;
  dismissToast: (id: string) => void;
  setCommandPaletteOpen: (v: boolean) => void;
  focusedNodeId: string | null;
  focusNodeSettings: (nodeId?: string | null) => void;
  clearFocusedNode: () => void;
  nodesRefreshToken: number;
  triggerNodesRefresh: () => void;
  terminalTabsSnapshot: TerminalTabSummary[];
  setTerminalTabsSnapshot: (tabs: TerminalTabSummary[]) => void;
  terminalAction: TerminalCommandAction | null;
  dispatchTerminalAction: (action: Omit<TerminalCommandAction, "id">) => void;
  clearTerminalAction: () => void;
  pipelineLaunchRequest: PipelineLaunchRequest | null;
  requestPipelineLaunch: (req: Omit<PipelineLaunchRequest, "id">) => void;
  clearPipelineLaunch: () => void;
  activeActivity: "explorer" | "nodes" | "pipelines";
  setActiveActivity: (a: "explorer" | "nodes" | "pipelines") => void;
  explorerView: "files" | "search";
  setExplorerView: (view: "files" | "search") => void;
  requestExplorerSearch: () => void;
  agentTouched: string[];
  noteAgentTouch: (path: string) => void;
  clearAgentTouched: () => void;
  pendingChatAttachment: ChatAttachmentRequest | null;
  queueChatAttachment: (attachment: Omit<ChatAttachmentRequest, "id">) => void;
  clearChatAttachment: () => void;
  centerView: CenterView;
  setCenterView: (v: CenterView) => void;
  /** Center tab strip: open files, chat output, or triage. */
  centerTab: CenterTab;
  setCenterTab: (tab: CenterTab) => void;
  /** Unread chat output arrivals while another center tab is active. */
  chatUnread: number;
  markChatUnread: () => void;
  clearChatUnread: () => void;
  diagnoseRequest: DiagnoseRequest | null;
  requestDiagnosis: (target: Omit<DiagnoseRequest, "id">) => void;
  clearDiagnosisRequest: () => void;
  /** Focus the pipeline runner on a run id when it can show it. */
  openPipeline: (runId: string) => void;
  nodeGridVisible: boolean;
  setNodeGridVisible: (v: boolean) => void;
  /** W3C trace waterfall drawer: which trace to show, if any. */
  traceDrawer: { open: boolean; traceId: string | null };
  openTrace: (traceId: string) => void;
  /// Open the drawer with no trace selected, so it can offer recent traces.
  openTraceDrawer: () => void;
  closeTrace: () => void;
  /** Recent trace ids so the palette can reopen one without a fresh run. */
  recentTraceIds: string[];
  noteTrace: (traceId: string) => void;
  assimilateOpen: boolean;
  setAssimilateOpen: (v: boolean) => void;
  /** Repo-memory inspector: the drawer and the workspace it mirrors. */
  memoryDrawer: { open: boolean };
  openMemoryDrawer: () => void;
  closeMemoryDrawer: () => void;
  memoryWorkspace: string | null;
  setMemoryWorkspace: (path: string | null) => void;
  /** Bumped after an out-of-drawer sync so the inspector reloads its list. */
  memoryRefreshToken: number;
  bumpMemoryRefresh: () => void;
}

const Context = createContext<WorkspaceState | null>(null);
const ToastContext = createContext<{ toasts: ToastItem[]; dismissToast: (id: string) => void } | null>(null);
const PaletteContext = createContext<{
  commandPaletteOpen: boolean;
  setCommandPaletteOpen: (v: boolean) => void;
} | null>(null);

export function useWorkspace(): WorkspaceState {
  const store = useContext(Context);
  if (!store) throw new Error("useWorkspace must be used inside a WorkspaceProvider");
  return store;
}

export function useToasts() {
  const ctx = useContext(ToastContext);
  if (!ctx) throw new Error("useToasts must be used inside a WorkspaceProvider");
  return ctx;
}

export function useCommandPalette() {
  const ctx = useContext(PaletteContext);
  if (!ctx) throw new Error("useCommandPalette must be used inside a WorkspaceProvider");
  return ctx;
}

function languageFor(path: string): string {
  const name = path.split("/").pop() || path;
  const dot = name.lastIndexOf(".");
  if (dot <= 0) return "plaintext";
  const ext = name.slice(dot).toLowerCase();
  switch (ext) {
    case ".tsx":
      return "tsx";
    case ".ts":
      return "typescript";
    case ".jsx":
      return "jsx";
    case ".js":
      return "javascript";
    case ".py":
      return "python";
    case ".rs":
      return "rust";
    case ".go":
      return "go";
    case ".toml":
      return "toml";
    case ".json":
      return "json";
    case ".md":
      return "markdown";
    case ".css":
      return "css";
    case ".html":
      return "html";
    case ".sql":
      return "sql";
    case ".sh":
      return "shell";
    default:
      return "plaintext";
  }
}

export function WorkspaceProvider({ children }: { children: ReactNode }) {
  const [openFiles, setOpenFiles] = useState<OpenFile[]>([]);
  const [activeFileId, setActiveFileId] = useState<string | null>(null);
  const [editorSelection, setEditorSelectionState] = useState<EditorSelection | null>(null);
  const [terminalSessions, setTerminalSessions] = useState<TerminalSession[]>([]);
  const [activeTerminalId, setActiveTerminalId] = useState<string | null>(null);
  const [terminalContexts, setTerminalContexts] = useState<Record<string, TerminalContextMeta>>({});
  const [workspaceFiles, setWorkspaceFiles] = useState<WorkspaceFileEntry[]>([]);
  const initialLayoutRef = useRef<PersistedLayout | null>(null);
  if (initialLayoutRef.current === null) {
    initialLayoutRef.current = loadLayout();
  }
  const [sidebarWidth, setSidebarWidth] = useState(initialLayoutRef.current.sidebarWidth);
  const [terminalHeight, setTerminalHeight] = useState(initialLayoutRef.current.terminalHeight);
  const [assistantWidth, setAssistantWidth] = useState(initialLayoutRef.current.assistantWidth);
  const [assistantVisible, setAssistantVisible] = useState(initialLayoutRef.current.assistantVisible);
  const [sidebarCollapsed, setSidebarCollapsed] = useState(initialLayoutRef.current.sidebarCollapsed);
  const [terminalCollapsed, setTerminalCollapsed] = useState(initialLayoutRef.current.terminalCollapsed);
  const [zenMode, setZenMode] = useState(false);
  const preZenLayoutRef = useRef<{
    sidebarCollapsed: boolean;
    terminalCollapsed: boolean;
    assistantVisible: boolean;
  } | null>(null);

  const [theme, setThemeState] = useState<UiTheme>(loadTheme);
  const [toasts, setToasts] = useState<ToastItem[]>([]);
  const toastTimersRef = useRef<Map<string, number>>(new Map());

  const [commandPaletteOpen, setCommandPaletteOpen] = useState(false);
  const [focusedNodeId, setFocusedNodeId] = useState<string | null>(null);
  const [nodesRefreshToken, setNodesRefreshToken] = useState(0);
  const [terminalTabsSnapshot, setTerminalTabsSnapshot] = useState<TerminalTabSummary[]>([]);
  const [terminalAction, setTerminalAction] = useState<TerminalCommandAction | null>(null);
  const [pipelineLaunchRequest, setPipelineLaunchRequest] = useState<PipelineLaunchRequest | null>(null);

  const [activeActivity, setActiveActivity] = useState<"explorer" | "nodes" | "pipelines">("explorer");
  const [explorerView, setExplorerView] = useState<"files" | "search">("files");
  const requestExplorerSearch = useCallback(() => {
    setSidebarCollapsed(false);
    setActiveActivity("explorer");
    setExplorerView("search");
  }, []);
  const [agentTouched, setAgentTouched] = useState<string[]>([]);
  const noteAgentTouch = useCallback((path: string) => {
    setAgentTouched((prev) => (prev.includes(path) ? prev : [...prev, path]));
  }, []);
  const clearAgentTouched = useCallback(() => setAgentTouched([]), []);
  const [pendingChatAttachment, setPendingChatAttachment] = useState<ChatAttachmentRequest | null>(null);
  const queueChatAttachment = useCallback((attachment: Omit<ChatAttachmentRequest, "id">) => {
    setAssistantVisible(true);
    setPendingChatAttachment({ ...attachment, id: crypto.randomUUID() });
  }, []);
  const clearChatAttachment = useCallback(() => setPendingChatAttachment(null), []);
  const [centerView, setCenterView] = useState<CenterView>("editor");
  const [centerTab, setCenterTabState] = useState<CenterTab>({ kind: "files" });
  const [chatUnread, setChatUnread] = useState(0);
  const [diagnoseRequest, setDiagnoseRequest] = useState<DiagnoseRequest | null>(null);
  const [workspaceRoot, setWorkspaceRoot] = useState("");
  const [nodeGridVisible, setNodeGridVisible] = useState(true);
  const [traceDrawer, setTraceDrawer] = useState<{ open: boolean; traceId: string | null }>({
    open: false,
    traceId: null,
  });
  const [recentTraceIds, setRecentTraceIds] = useState<string[]>([]);
  const [assimilateOpen, setAssimilateOpen] = useState(false);
  const [memoryDrawer, setMemoryDrawer] = useState<{ open: boolean }>({ open: false });
  const [memoryWorkspace, setMemoryWorkspaceState] = useState<string | null>(null);

  const openMemoryDrawer = useCallback(() => {
    setMemoryDrawer({ open: true });
    // The two right-side drawers share the same slot, so only one stays open.
    setTraceDrawer((prev) => (prev.open ? { ...prev, open: false } : prev));
  }, []);

  const closeMemoryDrawer = useCallback(() => {
    setMemoryDrawer({ open: false });
  }, []);

  const setMemoryWorkspace = useCallback((path: string | null) => {
    const clean = path?.trim();
    setMemoryWorkspaceState(clean ? clean : null);
  }, []);

  const [memoryRefreshToken, setMemoryRefreshToken] = useState(0);
  const bumpMemoryRefresh = useCallback(() => setMemoryRefreshToken((n) => n + 1), []);

  const noteTrace = useCallback((traceId: string) => {
    const clean = traceId.trim();
    if (!clean) return;
    setRecentTraceIds((prev) => [clean, ...prev.filter((id) => id !== clean)].slice(0, 20));
  }, []);

  const openTrace = useCallback(
    (traceId: string) => {
      const clean = traceId.trim();
      if (!clean) return;
      noteTrace(clean);
      setTraceDrawer({ open: true, traceId: clean });
    },
    [noteTrace],
  );

  const openTraceDrawer = useCallback(() => {
    setTraceDrawer((prev) => ({ traceId: prev.traceId, open: true }));
  }, []);

  const closeTrace = useCallback(() => {
    setTraceDrawer((prev) => ({ ...prev, open: false }));
  }, []);
  const [pendingEditorJump, setPendingEditorJump] = useState<PendingEditorJump | null>(null);
  const [pendingAssistantDraft, setPendingAssistantDraft] = useState<AssistantDraftDispatch | null>(null);

  useEffect(() => {
    document.documentElement.dataset.theme = theme;
    try {
      localStorage.setItem(THEME_STORAGE_KEY, theme);
    } catch {
      // ignore storage errors
    }
  }, [theme]);

  useEffect(() => {
    const payload: PersistedLayout = {
      sidebarWidth,
      terminalHeight,
      assistantWidth,
      sidebarCollapsed,
      terminalCollapsed,
      assistantVisible,
    };
    const timer = window.setTimeout(() => {
      try {
        localStorage.setItem(LAYOUT_STORAGE_KEY, JSON.stringify(payload));
      } catch {
        // ignore storage errors
      }
    }, 250);
    return () => window.clearTimeout(timer);
  }, [sidebarWidth, terminalHeight, assistantWidth, sidebarCollapsed, terminalCollapsed, assistantVisible]);

  // Center tab layout is saved per workspace. The workspace path comes from the
  // same /api/fs/workspace route the explorer uses; a missing admin key keeps a
  // single local fallback entry.
  useEffect(() => {
    if (!getAdminKey()) return;
    let cancelled = false;
    fsWorkspace()
      .then((info) => {
        if (cancelled) return;
        setWorkspaceRoot(info.path);
        try {
          const raw = localStorage.getItem(CENTER_TAB_KEY);
          const map = raw ? (JSON.parse(raw) as Record<string, CenterTab>) : {};
          const saved = map[info.path];
          if (saved?.kind === "chat" || saved?.kind === "triage" || saved?.kind === "files") {
            setCenterTabState(saved);
          }
        } catch {
          // ignore a corrupt layout entry
        }
      })
      .catch(() => undefined);
    return () => {
      cancelled = true;
    };
  }, []);

  const setCenterTab = useCallback((tab: CenterTab) => {
    setCenterTabState(tab);
    if (tab.kind !== "files") setCenterView("editor");
    try {
      const raw = localStorage.getItem(CENTER_TAB_KEY);
      const map = raw ? (JSON.parse(raw) as Record<string, CenterTab>) : {};
      map[workspaceRoot || "local"] = tab;
      localStorage.setItem(CENTER_TAB_KEY, JSON.stringify(map));
    } catch {
      // storage may be unavailable
    }
  }, [workspaceRoot]);

  const markChatUnread = useCallback(() => setChatUnread((n) => n + 1), []);
  const clearChatUnread = useCallback(() => setChatUnread(0), []);
  const requestDiagnosis = useCallback((target: Omit<DiagnoseRequest, "id">) => {
    setDiagnoseRequest({ ...target, id: crypto.randomUUID() });
    setCenterView("editor");
    setAssistantVisible(true);
  }, []);
  const clearDiagnosisRequest = useCallback(() => setDiagnoseRequest(null), []);
  const openPipeline = useCallback((runId: string) => {
    setActiveActivity("pipelines");
    setSidebarCollapsed(false);
    setZenMode(false);
    try {
      localStorage.setItem("lm-swarm.pipeline-focus", runId);
    } catch {
      // ignore
    }
  }, []);

  useEffect(() => {
    const timers = toastTimersRef.current;
    return () => {
      for (const timer of timers.values()) {
        window.clearTimeout(timer);
      }
      timers.clear();
    };
  }, []);
  const openFilesRef = useRef(openFiles);
  openFilesRef.current = openFiles;
  const activeFileIdRef = useRef(activeFileId);
  activeFileIdRef.current = activeFileId;
  const editorBridgeRef = useRef<EditorBridge | null>(null);
  const terminalSessionsRef = useRef(terminalSessions);
  terminalSessionsRef.current = terminalSessions;
  const activeTerminalIdRef = useRef(activeTerminalId);
  activeTerminalIdRef.current = activeTerminalId;
  const terminalReadersRef = useRef<Map<string, () => TerminalContextSnapshot>>(new Map());
  const workspaceScanRef = useRef<{ lastAt: number; inFlight: Promise<void> | null }>({
    lastAt: 0,
    inFlight: null,
  });
  const nextTerminalNumberRef = useRef(1);

  const openFile = useCallback((path: string) => {
    setCenterView("editor");
    setCenterTabState({ kind: "files" });
    const existing = openFilesRef.current.find((f) => f.path === path);
    if (existing) {
      setActiveFileId(existing.id);
      return;
    }
    const id = crypto.randomUUID();
    const file: OpenFile = {
      id,
      path,
      name: path.split("/").pop() || path,
      language: languageFor(path),
      content: "",
      dirty: false,
      loaded: false,
    };
    setOpenFiles((prev) => [...prev, file]);
    setActiveFileId(id);
  }, []);

  const openFileAtLine = useCallback(
    (path: string, line: number, column?: number) => {
      setCenterView("editor");
      setCenterTabState({ kind: "files" });
      const existing = openFilesRef.current.find((f) => f.path === path);
      if (existing && existing.id === activeFileIdRef.current && existing.loaded) {
        const bridge = editorBridgeRef.current;
        if (bridge && bridge.fileId === existing.id && bridge.jumpToLine(line, column)) {
          setPendingEditorJump(null);
          return;
        }
      }
      openFile(path);
      setPendingEditorJump({ path, line, column, token: Date.now() });
    },
    [openFile],
  );

  const clearPendingEditorJump = useCallback(() => {
    setPendingEditorJump(null);
  }, []);

  const dispatchToAssistant = useCallback((draft: Omit<AssistantDraftDispatch, "id">) => {
    setPendingAssistantDraft({ ...draft, id: crypto.randomUUID() });
    setAssistantVisible(true);
  }, []);

  const clearAssistantDraft = useCallback(() => {
    setPendingAssistantDraft(null);
  }, []);

  const updateFileContent = useCallback((id: string, content: string, dirty = true) => {
    setOpenFiles((prev) =>
      prev.map((f) => (f.id === id ? { ...f, content, dirty } : f)),
    );
  }, []);

  const markFileLoaded = useCallback((id: string) => {
    setOpenFiles((prev) =>
      prev.map((f) => (f.id === id ? { ...f, loaded: true } : f)),
    );
  }, []);

  const reloadOpenFile = useCallback((path: string, content: string, markClean = true) => {
    setOpenFiles((prev) =>
      prev.map((f) =>
        f.path === path ? { ...f, content, dirty: !markClean, loaded: true } : f,
      ),
    );
  }, []);

  const setFileDirty = useCallback((id: string, dirty: boolean) => {
    setOpenFiles((prev) => prev.map((f) => (f.id === id ? { ...f, dirty } : f)));
  }, []);

  const registerEditorBridge = useCallback((bridge: EditorBridge | null) => {
    editorBridgeRef.current = bridge;
  }, []);

  const insertAtCursor = useCallback((text: string): InsertAtCursorResult => {
    const currentId = activeFileIdRef.current;
    const active = openFilesRef.current.find((f) => f.id === currentId);
    if (!active) {
      return { ok: false, error: "No active editor file is open." };
    }
    const bridge = editorBridgeRef.current;
    if (!bridge || bridge.fileId !== active.id) {
      return { ok: false, error: "Editor buffer is not ready yet." };
    }
    const inserted = bridge.insertAtCursor(text);
    if (!inserted) {
      return { ok: false, error: "Failed to insert into editor buffer." };
    }
    return { ok: true, filePath: active.path };
  }, []);

  const closeFile = useCallback((id: string) => {
    const currentFiles = openFilesRef.current;
    const idx = currentFiles.findIndex((f) => f.id === id);
    const remaining = currentFiles.filter((f) => f.id !== id);
    setOpenFiles(remaining);
    setActiveFileId((current) => {
      if (current !== id) return current;
      if (remaining.length === 0) return null;
      return remaining[Math.min(idx, remaining.length - 1)].id;
    });
  }, []);

  const closeOthers = useCallback((id: string) => {
    setOpenFiles((prev) => prev.filter((f) => f.id === id));
    setActiveFileId(id);
  }, []);

  const closeAllFiles = useCallback(() => {
    setOpenFiles([]);
    setActiveFileId(null);
  }, []);

  const renameOpenPaths = useCallback((from: string, to: string) => {
    const rewrite = (path: string) => {
      if (path === from) return to;
      if (path.startsWith(`${from}/`)) return `${to}${path.slice(from.length)}`;
      return path;
    };
    setOpenFiles((prev) =>
      prev.map((file) => {
        const next = rewrite(file.path);
        if (next === file.path) return file;
        return { ...file, path: next, name: next.split("/").pop() || next };
      }),
    );
  }, []);

  const setActiveFile = useCallback((id: string | null) => {
    setActiveFileId(id);
  }, []);

  const addTerminal = useCallback(() => {
    const id = crypto.randomUUID();
    const num = nextTerminalNumberRef.current++;
    const session: TerminalSession = { id, name: `Terminal ${num}`, cols: 80, rows: 24 };
    setTerminalSessions((prev) => [...prev, session]);
    setActiveTerminalId(id);
  }, []);

  const removeTerminal = useCallback((id: string) => {
    const currentSessions = terminalSessionsRef.current;
    const idx = currentSessions.findIndex((t) => t.id === id);
    const remaining = currentSessions.filter((t) => t.id !== id);
    setTerminalSessions(remaining);
    setActiveTerminalId((current) => {
      if (current !== id) return current;
      if (remaining.length === 0) return null;
      return remaining[Math.min(idx, remaining.length - 1)].id;
    });
  }, []);

  const setActiveTerminal = useCallback((id: string | null) => {
    setActiveTerminalId(id);
  }, []);

  const setTerminalSize = useCallback((id: string, cols: number, rows: number) => {
    setTerminalSessions((prev) => prev.map((t) => (t.id === id ? { ...t, cols, rows } : t)));
  }, []);

  const setEditorSelection = useCallback((sel: EditorSelection | null) => {
    setEditorSelectionState((prev) => {
      if (prev === sel) return prev;
      if (
        prev &&
        sel &&
        prev.filePath === sel.filePath &&
        prev.startLine === sel.startLine &&
        prev.endLine === sel.endLine &&
        prev.cursorLine === sel.cursorLine &&
        prev.cursorCol === sel.cursorCol &&
        prev.hasSelection === sel.hasSelection &&
        prev.text === sel.text
      ) {
        return prev;
      }
      return sel;
    });
  }, []);

  const registerTerminalReader = useCallback((sessionId: string, reader: () => TerminalContextSnapshot) => {
    terminalReadersRef.current.set(sessionId, reader);
  }, []);

  const unregisterTerminalReader = useCallback((sessionId: string) => {
    terminalReadersRef.current.delete(sessionId);
    setTerminalContexts((prev) => {
      if (!(sessionId in prev)) return prev;
      const next = { ...prev };
      delete next[sessionId];
      return next;
    });
  }, []);

  const updateTerminalMeta = useCallback((sessionId: string, meta: TerminalContextMeta) => {
    setTerminalContexts((prev) => {
      const cur = prev[sessionId];
      if (cur && cur.sessionName === meta.sessionName && cur.lineCount === meta.lineCount && cur.status === meta.status) {
        return prev;
      }
      return { ...prev, [sessionId]: meta };
    });
  }, []);

  const getActiveTerminalContext = useCallback((): TerminalContextSnapshot | null => {
    const id = activeTerminalIdRef.current ?? terminalSessionsRef.current[0]?.id;
    if (!id) return null;
    const reader = terminalReadersRef.current.get(id);
    if (reader) return reader();
    for (const fallback of terminalReadersRef.current.values()) {
      return fallback();
    }
    return null;
  }, []);

  const mergeWorkspaceEntries = useCallback((dir: string, entries: FsEntry[]) => {
    const cleanDir = dir.replace(/^\/+|\/+$/g, "");
    const files: WorkspaceFileEntry[] = entries
      .filter((e) => e.type === "file")
      .map((e) => ({
        path: cleanDir ? `${cleanDir}/${e.name}` : e.name,
        name: e.name,
      }));
    if (files.length === 0) return;
    setWorkspaceFiles((prev) => {
      const map = new Map<string, WorkspaceFileEntry>();
      for (const item of prev) map.set(item.path, item);
      let added = false;
      for (const f of files) {
        if (!map.has(f.path)) {
          map.set(f.path, f);
          added = true;
        }
      }
      if (!added) return prev;
      return Array.from(map.values()).sort((a, b) => a.path.localeCompare(b.path));
    });
  }, []);

  const refreshWorkspaceFiles = useCallback(async (force = false) => {
    const now = Date.now();
    if (!force && now - workspaceScanRef.current.lastAt < 30_000) {
      return;
    }
    if (workspaceScanRef.current.inFlight) {
      return workspaceScanRef.current.inFlight;
    }
    const skipDirs = new Set([".git", "node_modules", "target", "dist", ".venv", "__pycache__"]);
    const MAX_FILES = 500;
    const MAX_DEPTH = 4;

    const run = (async () => {
      try {
        const discovered = new Map<string, WorkspaceFileEntry>();
        const queue: Array<{ dir: string; depth: number }> = [{ dir: "", depth: 0 }];
        while (queue.length > 0 && discovered.size < MAX_FILES) {
          const item = queue.shift()!;
          let entries: FsEntry[];
          try {
            const res = await fsList(item.dir);
            entries = res.entries;
          } catch {
            continue;
          }
          for (const entry of entries) {
            const full = item.dir ? `${item.dir}/${entry.name}` : entry.name;
            if (entry.type === "file") {
              discovered.set(full, { path: full, name: entry.name });
              if (discovered.size >= MAX_FILES) break;
            } else if (entry.type === "dir" && item.depth < MAX_DEPTH && !skipDirs.has(entry.name)) {
              queue.push({ dir: full, depth: item.depth + 1 });
            }
          }
        }
        workspaceScanRef.current.lastAt = Date.now();
        setWorkspaceFiles(Array.from(discovered.values()).sort((a, b) => a.path.localeCompare(b.path)));
      } finally {
        workspaceScanRef.current.inFlight = null;
      }
    })();
    workspaceScanRef.current.inFlight = run;
    return run;
  }, []);

  const setSidebarWidthV = useCallback((v: number) => setSidebarWidth(Math.max(15, Math.min(50, v))), []);
  const setTerminalHeightV = useCallback((v: number) => setTerminalHeight(Math.max(15, Math.min(60, v))), []);
  const setAssistantWidthV = useCallback((v: number) => setAssistantWidth(Math.max(15, Math.min(50, v))), []);

  const resetPaneSize = useCallback((pane: "sidebar" | "terminal" | "assistant") => {
    if (pane === "sidebar") setSidebarWidth(DEFAULT_SIDEBAR_WIDTH);
    else if (pane === "terminal") setTerminalHeight(DEFAULT_TERMINAL_HEIGHT);
    else setAssistantWidth(DEFAULT_ASSISTANT_WIDTH);
  }, []);

  const toggleZenMode = useCallback(() => {
    setZenMode((cur) => {
      if (!cur) {
        preZenLayoutRef.current = {
          sidebarCollapsed,
          terminalCollapsed,
          assistantVisible,
        };
        setSidebarCollapsed(true);
        setTerminalCollapsed(true);
        setAssistantVisible(false);
        return true;
      }
      const prev = preZenLayoutRef.current;
      preZenLayoutRef.current = null;
      if (prev) {
        setSidebarCollapsed(prev.sidebarCollapsed);
        setTerminalCollapsed(prev.terminalCollapsed);
        setAssistantVisible(prev.assistantVisible);
      } else {
        setSidebarCollapsed(false);
        setTerminalCollapsed(false);
        setAssistantVisible(true);
      }
      return false;
    });
  }, [sidebarCollapsed, terminalCollapsed, assistantVisible]);

  const setTheme = useCallback((next: UiTheme) => {
    setThemeState(next);
  }, []);

  const dismissToast = useCallback((id: string) => {
    const timer = toastTimersRef.current.get(id);
    if (timer !== undefined) {
      window.clearTimeout(timer);
      toastTimersRef.current.delete(id);
    }
    setToasts((prev) => prev.filter((t) => t.id !== id));
  }, []);

  const pushToast = useCallback(
    (toast: Omit<ToastItem, "id">): string => {
      const id = crypto.randomUUID();
      const duration = toast.durationMs ?? 4500;
      setToasts((prev) => [...prev.slice(-4), { ...toast, id }]);
      if (duration > 0) {
        const timer = window.setTimeout(() => {
          toastTimersRef.current.delete(id);
          setToasts((prev) => prev.filter((t) => t.id !== id));
        }, duration);
        toastTimersRef.current.set(id, timer);
      }
      return id;
    },
    [],
  );

  const focusNodeSettings = useCallback((nodeId?: string | null) => {
    setActiveActivity("nodes");
    setSidebarCollapsed(false);
    setZenMode(false);
    setFocusedNodeId(nodeId ?? null);
  }, []);

  const clearFocusedNode = useCallback(() => {
    setFocusedNodeId(null);
  }, []);

  const triggerNodesRefresh = useCallback(() => {
    setNodesRefreshToken((n) => n + 1);
  }, []);

  const dispatchTerminalAction = useCallback((action: Omit<TerminalCommandAction, "id">) => {
    setTerminalCollapsed(false);
    setZenMode(false);
    setTerminalAction({ ...action, id: crypto.randomUUID() });
  }, []);

  const clearTerminalAction = useCallback(() => {
    setTerminalAction(null);
  }, []);

  const requestPipelineLaunch = useCallback((req: Omit<PipelineLaunchRequest, "id">) => {
    setActiveActivity("pipelines");
    setSidebarCollapsed(false);
    setZenMode(false);
    setPipelineLaunchRequest({ ...req, id: crypto.randomUUID() });
  }, []);

  const clearPipelineLaunch = useCallback(() => {
    setPipelineLaunchRequest(null);
  }, []);

  const activeFile = useMemo(
    () => openFiles.find((f) => f.id === activeFileId) ?? null,
    [openFiles, activeFileId],
  );

  const value = useMemo<WorkspaceState>(
    () => ({
      openFiles,
      activeFileId,
      activeFile,
      setActiveFile,
      openFile,
      openFileAtLine,
      pendingEditorJump,
      clearPendingEditorJump,
      pendingAssistantDraft,
      dispatchToAssistant,
      clearAssistantDraft,
      updateFileContent,
      markFileLoaded,
      reloadOpenFile,
      setFileDirty,
      closeFile,
      closeOthers,
      closeAllFiles,
      renameOpenPaths,
      registerEditorBridge,
      insertAtCursor,
      editorSelection,
      setEditorSelection,
      terminalSessions,
      activeTerminalId,
      addTerminal,
      removeTerminal,
      setActiveTerminal,
      setTerminalSize,
      registerTerminalReader,
      unregisterTerminalReader,
      getActiveTerminalContext,
      terminalContexts,
      updateTerminalMeta,
      workspaceFiles,
      refreshWorkspaceFiles,
      mergeWorkspaceEntries,
      sidebarWidth,
      setSidebarWidth: setSidebarWidthV,
      terminalHeight,
      setTerminalHeight: setTerminalHeightV,
      assistantWidth,
      setAssistantWidth: setAssistantWidthV,
      assistantVisible,
      setAssistantVisible,
      sidebarCollapsed,
      setSidebarCollapsed,
      terminalCollapsed,
      setTerminalCollapsed,
      zenMode,
      toggleZenMode,
      resetPaneSize,
      theme,
      setTheme,
      pushToast,
      dismissToast,
      setCommandPaletteOpen,
      focusedNodeId,
      focusNodeSettings,
      clearFocusedNode,
      nodesRefreshToken,
      triggerNodesRefresh,
      terminalTabsSnapshot,
      setTerminalTabsSnapshot,
      terminalAction,
      dispatchTerminalAction,
      clearTerminalAction,
      pipelineLaunchRequest,
      requestPipelineLaunch,
      clearPipelineLaunch,
      activeActivity,
      setActiveActivity,
      explorerView,
      setExplorerView,
      requestExplorerSearch,
      agentTouched,
      noteAgentTouch,
      clearAgentTouched,
      pendingChatAttachment,
      queueChatAttachment,
      clearChatAttachment,
      centerView,
      setCenterView,
      centerTab,
      setCenterTab,
      chatUnread,
      markChatUnread,
      clearChatUnread,
      diagnoseRequest,
      requestDiagnosis,
      clearDiagnosisRequest,
      openPipeline,
      nodeGridVisible,
      setNodeGridVisible,
      traceDrawer,
      openTrace,
      openTraceDrawer,
      closeTrace,
      recentTraceIds,
      noteTrace,
      assimilateOpen,
      setAssimilateOpen,
      memoryDrawer,
      openMemoryDrawer,
      closeMemoryDrawer,
      memoryWorkspace,
      setMemoryWorkspace,
      memoryRefreshToken,
      bumpMemoryRefresh,
    }),
    [
      openFiles,
      activeFileId,
      activeFile,
      setActiveFile,
      openFile,
      openFileAtLine,
      pendingEditorJump,
      clearPendingEditorJump,
      pendingAssistantDraft,
      dispatchToAssistant,
      clearAssistantDraft,
      updateFileContent,
      markFileLoaded,
      reloadOpenFile,
      setFileDirty,
      closeFile,
      closeOthers,
      closeAllFiles,
      renameOpenPaths,
      registerEditorBridge,
      insertAtCursor,
      editorSelection,
      setEditorSelection,
      terminalSessions,
      activeTerminalId,
      addTerminal,
      removeTerminal,
      setActiveTerminal,
      setTerminalSize,
      registerTerminalReader,
      unregisterTerminalReader,
      getActiveTerminalContext,
      terminalContexts,
      updateTerminalMeta,
      workspaceFiles,
      refreshWorkspaceFiles,
      mergeWorkspaceEntries,
      sidebarWidth,
      setSidebarWidthV,
      terminalHeight,
      setTerminalHeightV,
      assistantWidth,
      setAssistantWidthV,
      assistantVisible,
      sidebarCollapsed,
      terminalCollapsed,
      zenMode,
      toggleZenMode,
      resetPaneSize,
      theme,
      setTheme,
      pushToast,
      dismissToast,
      setCommandPaletteOpen,
      focusedNodeId,
      focusNodeSettings,
      clearFocusedNode,
      nodesRefreshToken,
      triggerNodesRefresh,
      terminalTabsSnapshot,
      terminalAction,
      dispatchTerminalAction,
      clearTerminalAction,
      pipelineLaunchRequest,
      requestPipelineLaunch,
      clearPipelineLaunch,
      activeActivity,
      explorerView,
      requestExplorerSearch,
      agentTouched,
      pendingChatAttachment,
      centerView,
      nodeGridVisible,
      traceDrawer,
      openTrace,
      openTraceDrawer,
      closeTrace,
      recentTraceIds,
      noteTrace,
      assimilateOpen,
      memoryDrawer,
      openMemoryDrawer,
      closeMemoryDrawer,
      memoryWorkspace,
      setMemoryWorkspace,
      memoryRefreshToken,
      bumpMemoryRefresh,
    ],
  );

  const toastValue = useMemo(
    () => ({ toasts, dismissToast }),
    [toasts, dismissToast],
  );
  const paletteValue = useMemo(
    () => ({ commandPaletteOpen, setCommandPaletteOpen }),
    [commandPaletteOpen],
  );

  return (
    <Context.Provider value={value}>
      <PaletteContext.Provider value={paletteValue}>
        <ToastContext.Provider value={toastValue}>{children}</ToastContext.Provider>
      </PaletteContext.Provider>
    </Context.Provider>
  );
}
