// Temu Borg IDE shell.
// Layout: header | [activity sidebar | editor+terminal | assistant dock] | status bar.
// Panes are resizable and backed by real daemon endpoints (fs, terminal, gateway).
import { useCallback, useEffect, useRef, useState } from "react";
import { useWorkspace } from "./lib/store";
import { getAdminKey, getApiKey } from "./lib/api";
import { FileExplorer } from "./components/FileExplorer";
import { NodeManagement } from "./components/NodeManagement";
import { PipelineRunner } from "./components/PipelineRunner";
import { EditorArea } from "./components/EditorArea";
import { TerminalPanel } from "./components/TerminalPanel";
import { AssistantPanel } from "./components/AssistantPanel";
import { TelemetryHeader } from "./components/TelemetryHeader";

const SIDEBAR_MIN = 15;
const SIDEBAR_MAX = 50;
const TERMINAL_MIN = 15;
const TERMINAL_MAX = 60;
const ASSISTANT_MIN = 15;
const ASSISTANT_MAX = 50;

type Rect = { width: number; height: number };

function useResizable(
  ref: React.RefObject<HTMLDivElement>,
  axis: "x" | "y",
  getSize: () => number,
  setSize: (v: number) => void,
  min: number,
  max: number,
  getContainer: () => Rect | null,
  invert = false,
) {
  const getSizeRef = useRef(getSize);
  const setSizeRef = useRef(setSize);
  const getContainerRef = useRef(getContainer);
  getSizeRef.current = getSize;
  setSizeRef.current = setSize;
  getContainerRef.current = getContainer;

  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    let active = false;
    let onMove: ((e: MouseEvent) => void) | null = null;
    let onUp: (() => void) | null = null;
    let container: Rect | null = null;
    const start = (e: MouseEvent) => {
      e.preventDefault();
      active = true;
      const page0 = axis === "x" ? e.clientX : e.clientY;
      const size0 = getSizeRef.current();
      container = getContainerRef.current();
      onMove = (ev: MouseEvent) => {
        if (!active) return;
        const c = getContainerRef.current();
        if (c) container = c;
        if (!container) return;
        const rawDelta = (axis === "x" ? ev.clientX : ev.clientY) - page0;
        const delta = invert ? -rawDelta : rawDelta;
        const span = axis === "x" ? container.width : container.height;
        const deltaPct = span > 0 ? (delta / span) * 100 : 0;
        setSizeRef.current(Math.max(min, Math.min(max, size0 + deltaPct)));
      };
      onUp = () => {
        active = false;
        if (onMove) window.removeEventListener("mousemove", onMove);
        if (onUp) window.removeEventListener("mouseup", onUp);
        document.body.style.cursor = "";
        onMove = null;
        onUp = null;
      };
      window.addEventListener("mousemove", onMove);
      window.addEventListener("mouseup", onUp);
      document.body.style.cursor = axis === "x" ? "ew-resize" : "ns-resize";
    };
    el.addEventListener("mousedown", start);
    return () => {
      el.removeEventListener("mousedown", start);
      if (onMove) window.removeEventListener("mousemove", onMove);
      if (onUp) window.removeEventListener("mouseup", onUp);
      document.body.style.cursor = "";
    };
  }, [ref, axis, min, max, invert]);
}

export default function App() {
  const {
    sidebarWidth,
    setSidebarWidth,
    terminalHeight,
    setTerminalHeight,
    assistantWidth,
    setAssistantWidth,
    assistantVisible,
    setAssistantVisible,
    activeActivity,
    setActiveActivity,
  } = useWorkspace();
  const sidebarRef = useRef<HTMLDivElement>(null);
  const terminalRef = useRef<HTMLDivElement>(null);
  const assistantRef = useRef<HTMLDivElement>(null);
  const mainRef = useRef<HTMLDivElement>(null);
  const centerRef = useRef<HTMLDivElement>(null);

  const mainRect = useCallback(() => {
    const el = mainRef.current;
    return el ? { width: el.clientWidth, height: el.clientHeight } : null;
  }, []);
  const centerRect = useCallback(() => {
    const el = centerRef.current;
    return el ? { width: el.clientWidth, height: el.clientHeight } : null;
  }, []);

  useResizable(sidebarRef, "x", () => sidebarWidth, setSidebarWidth, SIDEBAR_MIN, SIDEBAR_MAX, mainRect);
  useResizable(terminalRef, "y", () => terminalHeight, setTerminalHeight, TERMINAL_MIN, TERMINAL_MAX, centerRect, true);
  useResizable(assistantRef, "x", () => assistantWidth, setAssistantWidth, ASSISTANT_MIN, ASSISTANT_MAX, mainRect, true);

  const [keyFlags, setKeyFlags] = useState(() => ({
    hasApiKey: Boolean(getApiKey()),
    hasAdminKey: Boolean(getAdminKey()),
  }));

  const handleKeysChange = useCallback((hasApiKey: boolean, hasAdminKey: boolean) => {
    setKeyFlags((prev) =>
      prev.hasApiKey === hasApiKey && prev.hasAdminKey === hasAdminKey ? prev : { hasApiKey, hasAdminKey },
    );
  }, []);

  return (
    <div className="min-h-screen flex flex-col text-sm bg-bg">
      <TelemetryHeader onKeysChange={handleKeysChange} />

      <div ref={mainRef} className="flex-1 flex overflow-hidden min-h-0">
        {/* Activity sidebar */}
        <aside
          className="flex flex-col min-w-0 border-r border-border bg-surface"
          style={{ width: `${sidebarWidth}%` }}
        >
          <div className="flex items-center gap-1 px-2 py-2 border-b border-border bg-raised/50">
            <button
              onClick={() => setActiveActivity("explorer")}
              className={`px-2 py-1 text-xs ${activeActivity === "explorer" ? "bg-accent text-accent-ink" : "text-muted hover:text-foreground hover:bg-raised/30"}`}
            >
              explorer
            </button>
            <button
              onClick={() => setActiveActivity("nodes")}
              className={`px-2 py-1 text-xs ${activeActivity === "nodes" ? "bg-accent text-accent-ink" : "text-muted hover:text-foreground hover:bg-raised/30"}`}
            >
              nodes
            </button>
            <button
              onClick={() => setActiveActivity("pipelines")}
              className={`px-2 py-1 text-xs ${activeActivity === "pipelines" ? "bg-accent text-accent-ink" : "text-muted hover:text-foreground hover:bg-raised/30"}`}
            >
              pipelines
            </button>
          </div>
          <div className="flex-1 overflow-hidden min-h-0">
            {activeActivity === "explorer" ? (
              <FileExplorer />
            ) : activeActivity === "nodes" ? (
              <NodeManagement />
            ) : (
              <PipelineRunner />
            )}
          </div>
        </aside>
        <div className="divider-x cursor-ew-resize select-none" ref={sidebarRef} />

        {/* Center: editor + terminal */}
        <div ref={centerRef} className="flex-1 flex flex-col min-w-0 overflow-hidden">
          <div className="flex-1 min-h-0 border-b border-border bg-surface overflow-hidden relative">
            <EditorArea />
          </div>
          <div className="divider-y cursor-ns-resize select-none" ref={terminalRef} />
          <div style={{ height: `${terminalHeight}%` }} className="border-t border-border bg-surface overflow-hidden min-h-0">
            <TerminalPanel />
          </div>
        </div>

        <div className="divider-x cursor-ew-resize select-none" ref={assistantRef} />

        {/* Assistant dock */}
        {assistantVisible ? (
          <aside
            className="flex flex-col border-l border-border bg-surface overflow-hidden min-w-0"
            style={{ width: `${assistantWidth}%`, transition: "width 0.2s ease" }}
          >
            <AssistantPanel />
          </aside>
        ) : (
          <div className="flex flex-col items-center border-l border-border bg-surface py-2 px-1">
            <button
              type="button"
              onClick={() => setAssistantVisible(true)}
              className="btn px-1.5 py-2 text-[10px] text-muted hover:text-foreground"
              title="Open assistant panel"
              aria-label="Open assistant panel"
            >
              〉
            </button>
          </div>
        )}
      </div>

      <footer className="border-t border-border bg-surface/60 px-3 py-1 text-[10px] text-muted flex items-center justify-between">
        <span>Temu Borg IDE</span>
        <span>{keyFlags.hasApiKey ? "gateway key set" : "no gateway key"} · {keyFlags.hasAdminKey ? "admin key set" : "no admin key"}</span>
      </footer>
    </div>
  );
}
