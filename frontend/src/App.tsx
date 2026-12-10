// Temu Borg IDE shell.
// Layout: header | [activity sidebar | editor+terminal | assistant dock] | status bar.
// Panes are drag-resizable (double-click divider to reset), collapsible, and persisted.
import { useCallback, useEffect, useRef, useState } from "react";
import { useCommandPalette, useWorkspace } from "./lib/store";
import { getAdminKey, getApiKey } from "./lib/api";
import { FileExplorer } from "./components/FileExplorer";
import { NodeManagement } from "./components/NodeManagement";
import { PipelineRunner } from "./components/PipelineRunner";
import { EditorArea } from "./components/EditorArea";
import { SwarmTopologyView } from "./components/SwarmTopologyView";
import { TerminalPanel } from "./components/TerminalPanel";
import { AssistantPanel } from "./components/AssistantPanel";
import { TelemetryHeader } from "./components/TelemetryHeader";
import { CommandPalette } from "./components/CommandPalette";
import { QuickOpen } from "./components/QuickOpen";
import { ToastStack } from "./components/ToastStack";
import { TraceWaterfallDrawer } from "./components/TraceWaterfallDrawer";
import { MemoryInspectorDrawer } from "./components/MemoryInspectorDrawer";
import { AssimilateModal } from "./components/AssimilateModal";
import { OnboardingGuide } from "./components/OnboardingGuide";
import { HandoffDialog } from "./components/HandoffDialog";
import { ADVANCED_KEY, ONBOARDING_KEY } from "./lib/onboardingHelpers";
import { getChatSnapshot, subscribeChat } from "./lib/chatRuntime";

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
    let pointerId: number | null = null;
    let container: Rect | null = null;
    let page0 = 0;
    let size0 = 0;
    let resizeRaf: number | null = null;

    const scheduleResize = () => {
      if (resizeRaf !== null) window.cancelAnimationFrame(resizeRaf);
      resizeRaf = window.requestAnimationFrame(() => {
        resizeRaf = null;
        window.dispatchEvent(new Event("resize"));
      });
    };

    const cleanupDrag = () => {
      if (!active) return;
      active = false;
      if (pointerId !== null) {
        try {
          if (el.hasPointerCapture(pointerId)) el.releasePointerCapture(pointerId);
        } catch {
          // ignore
        }
      }
      pointerId = null;
      document.body.style.cursor = "";
      scheduleResize();
    };

    const onMove = (ev: PointerEvent) => {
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

    const onStart = (e: PointerEvent) => {
      if (e.button !== 0) return;
      e.preventDefault();
      active = true;
      pointerId = e.pointerId;
      page0 = axis === "x" ? e.clientX : e.clientY;
      size0 = getSizeRef.current();
      container = getContainerRef.current();
      try {
        el.setPointerCapture(e.pointerId);
      } catch {
        // ignore if unsupported
      }
      document.body.style.cursor = axis === "x" ? "ew-resize" : "ns-resize";
    };

    el.addEventListener("pointerdown", onStart);
    el.addEventListener("pointermove", onMove);
    el.addEventListener("pointerup", cleanupDrag);
    el.addEventListener("pointercancel", cleanupDrag);
    window.addEventListener("pointerup", cleanupDrag);
    window.addEventListener("blur", cleanupDrag);
    return () => {
      el.removeEventListener("pointerdown", onStart);
      el.removeEventListener("pointermove", onMove);
      el.removeEventListener("pointerup", cleanupDrag);
      el.removeEventListener("pointercancel", cleanupDrag);
      window.removeEventListener("pointerup", cleanupDrag);
      window.removeEventListener("blur", cleanupDrag);
      if (resizeRaf !== null) window.cancelAnimationFrame(resizeRaf);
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
    sidebarCollapsed,
    setSidebarCollapsed,
    terminalCollapsed,
    setTerminalCollapsed,
    zenMode,
    toggleZenMode,
    resetPaneSize,
    theme,
    activeActivity,
    setActiveActivity,
    triggerNodesRefresh,
    centerView,
    requestExplorerSearch,
    openTrace,
    openTraceDrawer,
    closeTrace,
    traceDrawer,
    recentTraceIds,
    centerTab,
    setCenterTab,
    markChatUnread,
    clearChatUnread,
  } = useWorkspace();
  const { commandPaletteOpen, setCommandPaletteOpen } = useCommandPalette();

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

  // One unread badge per completed reply, only while another tab is active.
  const lastChatCount = useRef(getChatSnapshot().messages.length);
  useEffect(() => {
    return subscribeChat(() => {
      const snap = getChatSnapshot();
      if (snap.messages.length > lastChatCount.current && centerTab.kind !== "chat") {
        markChatUnread();
      }
      lastChatCount.current = snap.messages.length;
    });
  }, [centerTab, markChatUnread]);
  useEffect(() => {
    if (centerTab.kind === "chat") clearChatUnread();
  }, [centerTab, clearChatUnread]);

  // Global keyboard shortcuts (Command Palette, Sidebar, Terminal, Zen Focus)
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      const key = e.key.toLowerCase();
      if ((e.ctrlKey || e.metaKey) && e.shiftKey && key === "p") {
        e.preventDefault();
        setCommandPaletteOpen(!commandPaletteOpen);
        return;
      }
      if (e.altKey && !e.ctrlKey && !e.metaKey && key === "k") {
        e.preventDefault();
        setCommandPaletteOpen(!commandPaletteOpen);
        return;
      }
      if ((e.ctrlKey || e.metaKey) && e.shiftKey && key === "o") {
        e.preventDefault();
        setCenterTab({ kind: "chat" });
        return;
      }
      if ((e.ctrlKey || e.metaKey) && e.shiftKey && key === "d") {
        e.preventDefault();
        setCenterTab({ kind: "triage" });
        return;
      }
      if ((e.ctrlKey || e.metaKey) && e.shiftKey && key === "f") {
        e.preventDefault();
        requestExplorerSearch();
        return;
      }
      if (e.altKey && !e.ctrlKey && !e.metaKey && key === "t") {
        e.preventDefault();
        if (traceDrawer.open) {
          closeTrace();
        } else if (recentTraceIds[0]) {
          openTrace(recentTraceIds[0]);
        } else {
          // No trace yet: open the drawer on its empty state instead of
          // swallowing the shortcut.
          openTraceDrawer();
        }
        return;
      }
      if (commandPaletteOpen) return;
      if ((e.ctrlKey || e.metaKey) && e.shiftKey && key === "z") {
        e.preventDefault();
        toggleZenMode();
        return;
      }
      if ((e.ctrlKey || e.metaKey) && !e.shiftKey && e.key === "`") {
        e.preventDefault();
        setTerminalCollapsed(!terminalCollapsed);
        return;
      }
      if ((e.ctrlKey || e.metaKey) && !e.shiftKey && key === "b") {
        const target = e.target as HTMLElement | null;
        if (target?.closest(".xterm")) return;
        e.preventDefault();
        setSidebarCollapsed(!sidebarCollapsed);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [
    commandPaletteOpen,
    setCommandPaletteOpen,
    requestExplorerSearch,
    sidebarCollapsed,
    setSidebarCollapsed,
    terminalCollapsed,
    setTerminalCollapsed,
    toggleZenMode,
    traceDrawer.open,
    closeTrace,
    openTrace,
    recentTraceIds,
    setCenterTab,
  ]);

  const [keyFlags, setKeyFlags] = useState(() => ({
    hasApiKey: Boolean(getApiKey()),
    hasAdminKey: Boolean(getAdminKey()),
  }));
  const [onboardingDone, setOnboardingDone] = useState(
    () => window.localStorage.getItem(ONBOARDING_KEY) === "1",
  );
  const [guideOpen, setGuideOpen] = useState(
    () => window.localStorage.getItem(ONBOARDING_KEY) !== "1",
  );
  const [advanced, setAdvanced] = useState(
    () => window.localStorage.getItem(ADVANCED_KEY) === "1",
  );
  const [handoffOpen, setHandoffOpen] = useState(false);
  // Advanced panes stay mounted but collapsed until the guide is done or the
  // person explicitly unlocks them.
  const advancedLocked = !onboardingDone && !advanced;
  type SidebarTab = "explorer" | "nodes" | "pipelines";
  const sidebarTabs: readonly SidebarTab[] = advancedLocked
    ? ["explorer", "nodes"]
    : ["explorer", "nodes", "pipelines"];
  useEffect(() => {
    if (advancedLocked && activeActivity === "pipelines") setActiveActivity("explorer");
  }, [advancedLocked, activeActivity, setActiveActivity]);
  // The command palette can reopen both guided flows.
  useEffect(() => {
    const openGuide = () => setGuideOpen(true);
    const openHandoff = () => setHandoffOpen(true);
    window.addEventListener("lm-swarm:open-guide", openGuide);
    window.addEventListener("lm-swarm:open-handoff", openHandoff);
    return () => {
      window.removeEventListener("lm-swarm:open-guide", openGuide);
      window.removeEventListener("lm-swarm:open-handoff", openHandoff);
    };
  }, []);

  const handleKeysChange = useCallback((hasApiKey: boolean, hasAdminKey: boolean) => {
    setKeyFlags((prev) =>
      prev.hasApiKey === hasApiKey && prev.hasAdminKey === hasAdminKey ? prev : { hasApiKey, hasAdminKey },
    );
  }, []);

  return (
    <div className="h-screen overflow-hidden flex flex-col text-sm bg-canvas text-foreground">
      <TelemetryHeader onKeysChange={handleKeysChange} />

      <div ref={mainRef} className="flex-1 flex overflow-hidden min-h-0">
        {/* Left Activity Sidebar (collapsible) */}
        {!sidebarCollapsed ? (
          <>
            <aside
              className="flex flex-col min-w-0 border-r border-border bg-panel"
              style={{ width: `${sidebarWidth}%` }}
            >
              <div className="flex items-center gap-1 px-2 py-1.5 border-b border-border bg-elevated/60 shrink-0">
                {sidebarTabs.map((tab) => (
                  <button
                    key={tab}
                    type="button"
                    onClick={() => setActiveActivity(tab)}
                    className={`px-2 py-1 rounded text-xs capitalize transition-colors ${
                      activeActivity === tab
                        ? "bg-accent text-accent-ink font-semibold"
                        : "text-muted hover:text-foreground hover:bg-elevated/70"
                    }`}
                  >
                    {tab}
                  </button>
                ))}
                {advancedLocked && (
                  <button
                    type="button"
                    onClick={() => {
                      setAdvanced(true);
                      window.localStorage.setItem(ADVANCED_KEY, "1");
                    }}
                    className="btn px-1.5 py-0.5 text-[10px] text-muted hover:text-foreground"
                    title="Show terminals, pipelines and memory controls"
                  >
                    Show advanced
                  </button>
                )}
                <button
                  type="button"
                  onClick={() => setGuideOpen(true)}
                  className="btn px-1.5 py-0.5 text-[10px] text-muted hover:text-foreground"
                  title="Reopen the two-node setup guide"
                >
                  Guide
                </button>
                <button
                  type="button"
                  onClick={() => setHandoffOpen(true)}
                  className="btn px-1.5 py-0.5 text-[10px] text-muted hover:text-foreground"
                  title="Guided coordinator handoff"
                >
                  Handoff
                </button>
                <button
                  type="button"
                  onClick={() => setSidebarCollapsed(true)}
                  className="ml-auto btn px-1.5 py-0.5 text-[10px] text-muted hover:text-foreground"
                  title="Collapse sidebar (Ctrl+B)"
                  aria-label="Collapse sidebar"
                >
                  〈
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
            <div
              className="divider-x cursor-ew-resize select-none"
              ref={sidebarRef}
              onDoubleClick={() => resetPaneSize("sidebar")}
              title="Drag to resize sidebar · Double-click to reset"
            />
          </>
        ) : (
          <div className="flex flex-col items-center gap-1.5 border-r border-border bg-panel py-2 px-1 shrink-0">
            <button
              type="button"
              onClick={() => setSidebarCollapsed(false)}
              className="btn px-1.5 py-1.5 text-[10px] text-muted hover:text-foreground"
              title="Expand sidebar (Ctrl+B)"
              aria-label="Expand sidebar"
            >
              〉
            </button>
            {sidebarTabs.map((item) => (
              <button
                key={item}
                type="button"
                onClick={() => {
                  setActiveActivity(item);
                  setSidebarCollapsed(false);
                }}
                className={`w-6 h-6 rounded text-[10px] font-semibold flex items-center justify-center border capitalize ${
                  activeActivity === item
                    ? "border-accent/60 bg-accent/15 text-accent"
                    : "border-transparent text-muted hover:text-foreground hover:bg-elevated"
                }`}
                title={item}
              >
                {item[0]}
              </button>
            ))}
          </div>
        )}

        {/* Center: Editor or Live Swarm Topology + Persistent Terminal Drawer */}
        <div ref={centerRef} className="flex-1 flex flex-col min-w-0 min-h-0 overflow-hidden">
          <div className="flex-1 min-h-0 bg-panel overflow-hidden relative">
            {centerView === "topology" ? <SwarmTopologyView /> : <EditorArea />}
          </div>

          {!terminalCollapsed && !advancedLocked && (
            <div
              className="divider-y cursor-ns-resize select-none"
              ref={terminalRef}
              onDoubleClick={() => resetPaneSize("terminal")}
              title="Drag to resize terminal · Double-click to reset"
            />
          )}

          {/* Keep TerminalPanel mounted even when collapsed so PTY sessions & tail streams persist */}
          <div
            style={terminalCollapsed ? undefined : { height: `${terminalHeight}%` }}
            className={
              terminalCollapsed || advancedLocked
                ? "hidden"
                : "border-t border-border bg-panel overflow-hidden min-h-0 shrink-0"
            }
          >
            <TerminalPanel />
          </div>

          {terminalCollapsed && !advancedLocked && (
            <div className="flex items-center justify-between px-3 py-1 border-t border-border bg-elevated/60 text-[11px] shrink-0">
              <span className="text-muted">Terminal drawer collapsed (PTY sessions remain active)</span>
              <button
                type="button"
                onClick={() => setTerminalCollapsed(false)}
                className="btn px-2 py-0.5 text-[10px] inline-flex items-center gap-1"
              >
                <span>Expand Terminal</span>
                <kbd className="kbd-cap">Ctrl+`</kbd>
              </button>
            </div>
          )}
        </div>

        {/* Right Assistant Dock */}
        {assistantVisible ? (
          <>
            <div
              className="divider-x cursor-ew-resize select-none"
              ref={assistantRef}
              onDoubleClick={() => resetPaneSize("assistant")}
              title="Drag to resize assistant · Double-click to reset"
            />
            <aside
              className="flex flex-col border-l border-border bg-panel overflow-hidden min-w-0"
              style={{ width: `${assistantWidth}%` }}
            >
              <AssistantPanel />
            </aside>
          </>
        ) : (
          <div className="flex flex-col items-center border-l border-border bg-panel py-2 px-1 shrink-0">
            <button
              type="button"
              onClick={() => setAssistantVisible(true)}
              className="btn px-1.5 py-2 text-[10px] text-muted hover:text-foreground"
              title="Open assistant panel"
              aria-label="Open assistant panel"
            >
              〈
            </button>
          </div>
        )}
      </div>

      <footer className="border-t border-border bg-panel/90 px-3 py-1 text-[10px] text-muted flex items-center justify-between gap-2 shrink-0">
        <div className="flex items-center gap-2">
          <span className="font-medium text-foreground">Temu Borg IDE</span>
          <span className="pill px-1.5 py-0 text-[9px]">{theme}</span>
          {zenMode && (
            <button
              type="button"
              onClick={toggleZenMode}
              className="pill px-1.5 py-0 text-[9px] border-accent/60 text-accent"
            >
              ZEN FOCUS · click to exit
            </button>
          )}
        </div>
        <div className="flex items-center gap-3 metric-num">
          <span className="hidden sm:inline">
            <kbd className="kbd-cap">Ctrl+Shift+P</kbd> palette · <kbd className="kbd-cap">Ctrl+K</kbd> ai cmd ·{" "}
            <kbd className="kbd-cap">Ctrl+`</kbd> terminal
          </span>
          <span>
            {keyFlags.hasApiKey ? "gateway key set" : "no gateway key"} ·{" "}
            {keyFlags.hasAdminKey ? "admin key set" : "no admin key"}
          </span>
        </div>
      </footer>

      <TraceWaterfallDrawer />
      {!advancedLocked && <MemoryInspectorDrawer />}
      <AssimilateModal />
      {guideOpen && (
        <OnboardingGuide
          onOpenNodes={() => {
            setActiveActivity("nodes");
            setSidebarCollapsed(false);
          }}
          onDone={() => {
            window.localStorage.setItem(ONBOARDING_KEY, "1");
            setOnboardingDone(true);
            setGuideOpen(false);
          }}
        />
      )}
      {handoffOpen && (
        <HandoffDialog
          onClose={() => setHandoffOpen(false)}
          onRefreshNodes={() => triggerNodesRefresh()}
        />
      )}
      <CommandPalette />
      <QuickOpen />
      <ToastStack />
    </div>
  );
}
