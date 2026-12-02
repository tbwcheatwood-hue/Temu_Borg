// IDE workspace state. Kept intentionally small and derived from the real
// filesystem/backend APIs; nothing here is simulated.
import {
  createContext,
  useCallback,
  useContext,
  useMemo,
  useState,
  type ReactNode,
} from "react";
import type { ChatMessage } from "../lib/api";

export interface OpenFile {
  id: string;
  path: string;
  name: string;
  language: string;
  content: string;
  dirty: boolean;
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
  setActiveFile: (id: string | null) => void;
  openFile: (path: string) => void;
  updateFileContent: (id: string, content: string, dirty?: boolean) => void;
  setFileDirty: (id: string, dirty: boolean) => void;
  closeFile: (id: string) => void;
  closeOthers: (id: string) => void;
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
  activeActivity: "explorer" | "nodes";
  setActiveActivity: (a: "explorer" | "nodes") => void;
  nodeGridVisible: boolean;
  setNodeGridVisible: (v: boolean) => void;
}

const Context = createContext<WorkspaceState | null>(null);

export function useWorkspace(): WorkspaceState {
    const store = useContext(Context);
  if (!store) throw new Error("useWorkspace must be used inside a WorkspaceProvider");
  return store;
}

export function WorkspaceProvider({ children }: { children: ReactNode }) {
  const [openFiles, setOpenFiles] = useState<OpenFile[]>([]);
  const [activeFileId, setActiveFileId] = useState<string | null>(null);
  const [terminalSessions, setTerminalSessions] = useState<TerminalSession[]>([]);
  const [activeTerminalId, setActiveTerminalId] = useState<string | null>(null);
  const [sidebarWidth, setSidebarWidth] = useState(260);
  const [terminalHeight, setTerminalHeight] = useState(260);
  const [assistantWidth, setAssistantWidth] = useState(300);
  const [assistantVisible, setAssistantVisible] = useState(true);
  const [activeActivity, setActiveActivity] = useState<"explorer" | "nodes">("explorer");
  const [nodeGridVisible, setNodeGridVisible] = useState(true);

  const languageFor = (path: string): string => {
    const ext = path.slice(path.lastIndexOf(".")).toLowerCase();
    switch (ext) {
      case ".ts":
      case ".tsx":
        return "typescript";
      case ".js":
      case ".jsx":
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
      case ".sh":
        return "shell";
      default:
        return "plaintext";
    }
  };

  const openFile = useCallback(
    (path: string) => {
      const existing = openFiles.find((f) => f.path === path);
      if (existing) {
        setActiveFileId(existing.id);
        return;
      }
      const id = crypto.randomUUID();
      const file: OpenFile = { id, path, name: path.split("/").pop() || path, language: languageFor(path), content: "", dirty: false };
      setOpenFiles((prev) => [...prev, file]);
      setActiveFileId(id);
    },
    [openFiles],
  );

  const updateFileContent = useCallback((id: string, content: string, dirty = true) => {
    setOpenFiles((prev) =>
      prev.map((f) => (f.id === id ? { ...f, content, dirty } : f)),
    );
  }, []);

  const setFileDirty = useCallback((id: string, dirty: boolean) => {
    setOpenFiles((prev) => prev.map((f) => (f.id === id ? { ...f, dirty } : f)));
  }, []);

  const closeFile = useCallback((id: string) => {
    setOpenFiles((prev) => prev.filter((f) => f.id !== id));
    setActiveFileId((current) => (current === id ? null : current));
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
    const session: TerminalSession = { id, name: `Terminal ${terminalSessions.length + 1}`, cols: 80, rows: 24 };
    setTerminalSessions((prev) => [...prev, session]);
    setActiveTerminalId(id);
  }, [terminalSessions.length]);

  const removeTerminal = useCallback((id: string) => {
    setTerminalSessions((prev) => prev.filter((t) => t.id !== id));
    setActiveTerminalId((current) => (current === id ? (terminalSessions.find((t) => t.id !== id)?.id ?? null) : current));
  }, [terminalSessions]);

  const setActiveTerminal = useCallback((id: string | null) => {
    setActiveTerminalId(id);
  }, []);

  const setTerminalSize = useCallback((id: string, cols: number, rows: number) => {
    setTerminalSessions((prev) => prev.map((t) => (t.id === id ? { ...t, cols, rows } : t)));
  }, []);

  const setSidebarWidthV = useCallback((v: number) => setSidebarWidth(Math.max(180, Math.min(420, v))), []);
  const setTerminalHeightV = useCallback((v: number) => setTerminalHeight(Math.max(120, Math.min(600, v))), []);
  const setAssistantWidthV = useCallback((v: number) => setAssistantWidth(Math.max(240, Math.min(520, v))), []);

  const value = useMemo<WorkspaceState>(
    () => ({
      openFiles,
      activeFileId,
      setActiveFile,
      openFile,
      updateFileContent,
      setFileDirty,
      closeFile,
      closeOthers,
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
      setActiveFile,
      openFile,
      updateFileContent,
      setFileDirty,
      closeFile,
      closeOthers,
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
