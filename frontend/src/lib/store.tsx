// IDE workspace state. Kept intentionally small and derived from the real
// filesystem/backend APIs; nothing here is simulated.
import {
  createContext,
  useCallback,
  useContext,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react";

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

interface WorkspaceState {
  openFiles: OpenFile[];
  activeFileId: string | null;
  activeFile: OpenFile | null;
  setActiveFile: (id: string | null) => void;
  openFile: (path: string) => void;
  updateFileContent: (id: string, content: string, dirty?: boolean) => void;
  markFileLoaded: (id: string) => void;
  reloadOpenFile: (path: string, content: string, markClean?: boolean) => void;
  setFileDirty: (id: string, dirty: boolean) => void;
  closeFile: (id: string) => void;
  closeOthers: (id: string) => void;
  registerEditorBridge: (bridge: EditorBridge | null) => void;
  insertAtCursor: (text: string) => InsertAtCursorResult;
  terminalSessions: TerminalSession[];
  activeTerminalId: string | null;
  addTerminal: () => void;
  removeTerminal: (id: string) => void;
  setActiveTerminal: (id: string | null) => void;
  setTerminalSize: (id: string, cols: number, rows: number) => void;
  sidebarWidth: number;
  setSidebarWidth: (v: number) => void;
  terminalHeight: number;
  setTerminalHeight: (v: number) => void;
  assistantWidth: number;
  setAssistantWidth: (v: number) => void;
  assistantVisible: boolean;
  setAssistantVisible: (v: boolean) => void;
  activeActivity: "explorer" | "nodes" | "pipelines";
  setActiveActivity: (a: "explorer" | "nodes" | "pipelines") => void;
  nodeGridVisible: boolean;
  setNodeGridVisible: (v: boolean) => void;
}

const Context = createContext<WorkspaceState | null>(null);

export function useWorkspace(): WorkspaceState {
  const store = useContext(Context);
  if (!store) throw new Error("useWorkspace must be used inside a WorkspaceProvider");
  return store;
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
  const [terminalSessions, setTerminalSessions] = useState<TerminalSession[]>([]);
  const [activeTerminalId, setActiveTerminalId] = useState<string | null>(null);
  const [sidebarWidth, setSidebarWidth] = useState(25);
  const [terminalHeight, setTerminalHeight] = useState(30);
  const [assistantWidth, setAssistantWidth] = useState(25);
  const [assistantVisible, setAssistantVisible] = useState(true);
  const [activeActivity, setActiveActivity] = useState<"explorer" | "nodes" | "pipelines">("explorer");
  const [nodeGridVisible, setNodeGridVisible] = useState(true);
  const openFilesRef = useRef(openFiles);
  openFilesRef.current = openFiles;
  const activeFileIdRef = useRef(activeFileId);
  activeFileIdRef.current = activeFileId;
  const editorBridgeRef = useRef<EditorBridge | null>(null);
  const terminalSessionsRef = useRef(terminalSessions);
  terminalSessionsRef.current = terminalSessions;
  const nextTerminalNumberRef = useRef(1);

  const openFile = useCallback((path: string) => {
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

  const setSidebarWidthV = useCallback((v: number) => setSidebarWidth(Math.max(15, Math.min(50, v))), []);
  const setTerminalHeightV = useCallback((v: number) => setTerminalHeight(Math.max(15, Math.min(60, v))), []);
  const setAssistantWidthV = useCallback((v: number) => setAssistantWidth(Math.max(15, Math.min(50, v))), []);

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
      updateFileContent,
      markFileLoaded,
      reloadOpenFile,
      setFileDirty,
      closeFile,
      closeOthers,
      registerEditorBridge,
      insertAtCursor,
      terminalSessions,
      activeTerminalId,
      addTerminal,
      removeTerminal,
      setActiveTerminal,
      setTerminalSize,
      sidebarWidth,
      setSidebarWidth: setSidebarWidthV,
      terminalHeight,
      setTerminalHeight: setTerminalHeightV,
      assistantWidth,
      setAssistantWidth: setAssistantWidthV,
      assistantVisible,
      setAssistantVisible,
      activeActivity,
      setActiveActivity,
      nodeGridVisible,
      setNodeGridVisible,
    }),
    [
      openFiles,
      activeFileId,
      activeFile,
      setActiveFile,
      openFile,
      updateFileContent,
      markFileLoaded,
      reloadOpenFile,
      setFileDirty,
      closeFile,
      closeOthers,
      registerEditorBridge,
      insertAtCursor,
      terminalSessions,
      activeTerminalId,
      addTerminal,
      removeTerminal,
      setActiveTerminal,
      setTerminalSize,
      sidebarWidth,
      setSidebarWidthV,
      terminalHeight,
      setTerminalHeightV,
      assistantWidth,
      setAssistantWidthV,
      assistantVisible,
      activeActivity,
      nodeGridVisible,
    ],
  );

  return (
    <Context.Provider value={value}>{children}</Context.Provider>
  );
}
