import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useCommandPalette, useWorkspace } from "../lib/store";
import {
  ApiError,
  assimilateStatus,
  discoverTailscalePeers,
  fsWorkspace,
  getAdminKey,
  getNodeRole,
  listMcpUpstreams,
  listNodes,
  listSlowTraces,
  refreshMcpUpstream,
  releaseAssimilate,
  setNodeRole,
  testMultiNodeFanout,
  toggleNodeDrain,
  updateNodeSettings,
  type AssimilateStatus,
  type NodeInfo,
  type TraceSummary,
} from "../lib/api";
import { syncMemories } from "../lib/memoryApi";
import { memoryErrorMessage } from "../lib/memorySyncHelpers";
import { describeRoleConflict, nextMode, roleLabel } from "../lib/roleHelpers";

interface PaletteItem {
  id: string;
  category: string;
  label: string;
  hint?: string;
  keywords?: string;
  run: () => void | Promise<void>;
}

function fuzzyScore(query: string, text: string): number {
  const q = query.trim().toLowerCase();
  if (!q) return 1;
  const hay = text.toLowerCase();
  if (hay.includes(q)) {
    return 100 - hay.indexOf(q) * 0.1;
  }
  let qi = 0;
  let score = 0;
  let streak = 0;
  for (let i = 0; i < hay.length && qi < q.length; i += 1) {
    if (hay[i] === q[qi]) {
      qi += 1;
      streak += 1;
      score += 2 + streak;
    } else {
      streak = 0;
    }
  }
  return qi === q.length ? score : -1;
}

export function CommandPalette() {
  const {
    openFiles,
    workspaceFiles,
    refreshWorkspaceFiles,
    openFile,
    terminalTabsSnapshot,
    dispatchTerminalAction,
    requestPipelineLaunch,
    focusNodeSettings,
    triggerNodesRefresh,
    theme,
    setTheme,
    sidebarCollapsed,
    setSidebarCollapsed,
    terminalCollapsed,
    setTerminalCollapsed,
    assistantVisible,
    setAssistantVisible,
    zenMode,
    toggleZenMode,
    centerView,
    setCenterView,
    pushToast,
    openTrace,
    recentTraceIds,
    setAssimilateOpen,
    openMemoryDrawer,
    memoryWorkspace,
    setMemoryWorkspace,
    bumpMemoryRefresh,
    setCenterTab,
    requestDiagnosis,
    focusedNodeId,
  } = useWorkspace();
  const { commandPaletteOpen, setCommandPaletteOpen } = useCommandPalette();

  const [query, setQuery] = useState("");
  const [selectedIndex, setSelectedIndex] = useState(0);
  const [nodes, setNodes] = useState<NodeInfo[]>([]);
  const [slowTraces, setSlowTraces] = useState<TraceSummary[]>([]);
  const [assimilateState, setAssimilateState] = useState<AssimilateStatus["state"]>("idle");
  const [runningAction, setRunningAction] = useState(false);

  const modalRef = useRef<HTMLDivElement>(null);
  const inputRef = useRef<HTMLInputElement>(null);
  const previousFocusRef = useRef<HTMLElement | null>(null);

  useEffect(() => {
    if (!commandPaletteOpen) return;
    previousFocusRef.current = document.activeElement as HTMLElement | null;
    setQuery("");
    setSelectedIndex(0);
    void refreshWorkspaceFiles();
    if (getAdminKey()) {
      void listNodes()
        .then((list) => setNodes(list))
        .catch(() => setNodes([]));
      void listSlowTraces(10)
        .then((res) => setSlowTraces(res.traces))
        .catch(() => setSlowTraces([]));
      void assimilateStatus()
        .then((s) => setAssimilateState(s.state))
        .catch(() => setAssimilateState("idle"));
    }
    const raf = requestAnimationFrame(() => inputRef.current?.focus());
    return () => {
      cancelAnimationFrame(raf);
      previousFocusRef.current?.focus?.();
    };
  }, [commandPaletteOpen, refreshWorkspaceFiles]);

  const close = useCallback(() => {
    setCommandPaletteOpen(false);
  }, [setCommandPaletteOpen]);

  useEffect(() => {
    if (!commandPaletteOpen) return;
    const onEscape = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        close();
      }
    };
    window.addEventListener("keydown", onEscape, { capture: true });
    return () => window.removeEventListener("keydown", onEscape, { capture: true });
  }, [commandPaletteOpen, close]);

  const items = useMemo<PaletteItem[]>(() => {
    const list: PaletteItem[] = [
      {
        id: "center:chat-output",
        category: "Center",
        label: "Open Chat Output",
        hint: "Ctrl+Shift+O",
        keywords: "chat transcript conversation reply streaming output",
        run: () => setCenterTab({ kind: "chat" }),
      },
      {
        id: "center:triage",
        category: "Center",
        label: "Open Triage",
        hint: "Ctrl+Shift+D",
        keywords: "diagnose diagnostics checks evidence blocker route",
        run: () => setCenterTab({ kind: "triage" }),
      },
      {
        id: "swarm:diagnose-selected",
        category: "Swarm",
        label: "Diagnose Selected Node",
        hint: focusedNodeId ? "selected node" : "this node",
        keywords: "diagnose why not taking jobs refused unreachable model vram",
        run: () => requestDiagnosis({ nodeId: focusedNodeId ?? undefined }),
      },
      {
        id: "swarm:open-topology",
        category: "Swarm",
        label: centerView === "topology" ? "Switch to Code Editor" : "Open Swarm Topology",
        hint: centerView === "topology" ? "editor" : "live graph",
        keywords: "topology graph mesh map nodes tailscale visual network",
        run: () => {
          setCenterView(centerView === "topology" ? "editor" : "topology");
        },
      },
      {
        id: "swarm:toggle-role",
        category: "Swarm",
        label: "Toggle Coordinator / Worker Mode",
        hint: "node role",
        keywords: "role coordinator worker mode toggle promote demote",
        run: async () => {
          const role = await getNodeRole();
          const next = nextMode(role.mode);
          try {
            const state = await setNodeRole(next);
            pushToast({
              tone: "success",
              title: `Node mode: ${roleLabel(state.mode)}`,
              detail: state.persisted ? undefined : "Runtime only; the config file was not updated.",
            });
          } catch (e) {
            if (e instanceof ApiError && e.status === 409) {
              pushToast({
                tone: "warning",
                title: "Role change needs confirmation",
                detail: `${describeRoleConflict(e.body)} Open the top-bar switch to force.`,
              });
              return;
            }
            throw e;
          }
        },
      },
      {
        id: "swarm:discover-tailscale",
        category: "Swarm",
        label: "Discover Tailscale Peers",
        hint: "Probe tailnet",
        keywords: "tailscale discover peers network mesh",
        run: async () => {
          const res = await discoverTailscalePeers();
          triggerNodesRefresh();
          pushToast({
            tone: res.available ? "success" : "warning",
            title: res.available ? "Tailscale discovery complete" : "Tailscale unavailable",
            detail: res.available
              ? `${res.discovered.length} newly discovered (${res.total_candidates} probed)`
              : res.error ?? undefined,
          });
        },
      },
      {
        id: "swarm:test-fanout",
        category: "Swarm",
        label: "Test Multi-Node Fan-Out",
        hint: "Probe all active nodes",
        keywords: "fanout test inference nodes benchmark",
        run: async () => {
          const res = await testMultiNodeFanout("Reply with OK and your hostname.");
          const passed = res.results.filter((r) => r.ok).length;
          pushToast({
            tone: passed === res.tested_nodes && passed > 0 ? "success" : "warning",
            title: `Fan-out complete (${passed}/${res.tested_nodes} passed)`,
            detail: res.results.map((r) => `${r.node_name}: ${r.ok ? `${r.latency_ms}ms` : "fail"}`).join(" · "),
          });
        },
      },
      {
        id: "pipeline:launch-preset",
        category: "Pipeline",
        label: "Launch Architect -> Coder -> Critic Pipeline",
        hint: "Open pipeline runner",
        keywords: "pipeline architect coder critic run workflow",
        run: () => {
          requestPipelineLaunch({});
        },
      },
      {
        id: "trace:open-last",
        category: "Trace",
        label: "Open Trace Waterfall",
        hint: recentTraceIds[0] ? recentTraceIds[0].slice(0, 12) : "no trace yet",
        keywords: "trace waterfall span gantt latency timing",
        run: () => {
          const id = recentTraceIds[0];
          if (!id) {
            pushToast({
              tone: "info",
              title: "No trace yet",
              detail: "Run a chat turn or a pipeline first.",
            });
            return;
          }
          openTrace(id);
        },
      },
      {
        id: "assimilate:open",
        category: "Swarm",
        label: "Assimilate Cluster…",
        hint: "llama.cpp RPC",
        keywords: "assimilate rpc cluster pooled vram borg pool workers",
        run: () => setAssimilateOpen(true),
      },
      {
        id: "memory:sync-workspace",
        category: "Memory",
        label: "Sync Workspace Memory (AGENTS.md / .temu-borg/memory.md)",
        hint: "export + import",
        keywords: "sync memory agents ledger repo markdown handoff",
        run: async () => {
          openMemoryDrawer();
          try {
            let workspace = memoryWorkspace;
            if (!workspace) {
              const info = await fsWorkspace();
              workspace = info.path;
              setMemoryWorkspace(info.path);
            }
            const report = await syncMemories({ workspace, direction: "both" });
            pushToast({
              tone: report.conflicts > 0 ? "warning" : "success",
              title: report.skipped ? "Workspace memory sync skipped" : "Workspace memory synced",
              detail: report.skipped
                ? (report.reason ?? "nothing to do")
                : `${report.exported} exported · ${report.imported} imported · ${report.conflicts} conflict(s)`,
            });
            bumpMemoryRefresh();
          } catch (err) {
            pushToast({
              tone: "danger",
              title: "Workspace memory sync failed",
              detail: memoryErrorMessage(err),
            });
          }
        },
      },
      {
        id: "memory:open-inspector",
        category: "Memory",
        label: "Open Memory Inspector",
        hint: memoryWorkspace ?? "workspace ledger",
        keywords: "memory inspector drawer ledger repo agents",
        run: () => openMemoryDrawer(),
      },
      {
        id: "terminal:open-tail",
        category: "Terminal",
        label: "Open Swarm / MCP Tail",
        hint: "Live SSE stream",
        keywords: "mcp tail sse stream logs pipeline",
        run: () => {
          dispatchTerminalAction({ kind: "open-tail" });
        },
      },
      {
        id: "theme:copper-slate",
        category: "Theme",
        label: "Switch Theme: Copper-Slate",
        hint: theme === "copper-slate" ? "active" : "dark slate + copper",
        keywords: "theme copper slate dark palette",
        run: () => {
          setTheme("copper-slate");
          pushToast({ tone: "info", title: "Theme switched to Copper-Slate" });
        },
      },
      {
        id: "theme:lavender-olive",
        category: "Theme",
        label: "Switch Theme: Lavender-Olive",
        hint: theme === "lavender-olive" ? "active" : "lavender + olive",
        keywords: "theme lavender olive dark palette",
        run: () => {
          setTheme("lavender-olive");
          pushToast({ tone: "info", title: "Theme switched to Lavender-Olive" });
        },
      },
      {
        id: "view:toggle-sidebar",
        category: "Layout",
        label: sidebarCollapsed ? "Expand Sidebar" : "Collapse Sidebar",
        hint: "Ctrl+B",
        keywords: "sidebar panel layout toggle",
        run: () => setSidebarCollapsed(!sidebarCollapsed),
      },
      {
        id: "view:toggle-terminal",
        category: "Layout",
        label: terminalCollapsed ? "Expand Terminal Drawer" : "Collapse Terminal Drawer",
        hint: "Ctrl+`",
        keywords: "terminal drawer bottom layout toggle",
        run: () => setTerminalCollapsed(!terminalCollapsed),
      },
      {
        id: "view:toggle-assistant",
        category: "Layout",
        label: assistantVisible ? "Hide Assistant Panel" : "Show Assistant Panel",
        hint: "dock",
        keywords: "assistant chat panel toggle",
        run: () => setAssistantVisible(!assistantVisible),
      },
      {
        id: "view:toggle-zen",
        category: "Layout",
        label: zenMode ? "Exit Zen Focus" : "Enter Zen Focus",
        hint: "Ctrl+Shift+Z",
        keywords: "zen focus maximize editor",
        run: () => toggleZenMode(),
      },
    ];

    for (const tab of terminalTabsSnapshot) {
      list.push({
        id: `term-tab:${tab.id}`,
        category: "Terminal",
        label: `Focus Terminal: ${tab.name}`,
        hint: `${tab.nodeName} (${tab.os})`,
        keywords: `terminal tab ${tab.name} ${tab.nodeName} ${tab.os}`,
        run: () => dispatchTerminalAction({ kind: "focus-tab", tabId: tab.id }),
      });
    }

    for (const node of nodes) {
      const host = node.hostname || node.name || node.node_id.slice(0, 8);
      const os = node.os || "linux";
      const tsIp = node.tailscale_ip || node.tailscale_ips?.[0] || node.address;
      list.push({
        id: `node-term:${node.node_id}`,
        category: "Terminal",
        label: `New Terminal on ${host}`,
        hint: `${os} · ${tsIp}`,
        keywords: `terminal ssh shell ${host} ${os} ${tsIp}`,
        run: () => dispatchTerminalAction({ kind: "new-tab", nodeId: node.node_id }),
      });
      list.push({
        id: `node-drain:${node.node_id}`,
        category: "Node",
        label: `${node.draining ? "Resume" : "Drain / Pause"} Node: ${host}`,
        hint: node.draining ? "currently draining" : "active",
        keywords: `drain pause resume node ${host} ${tsIp}`,
        run: async () => {
          const next = !node.draining;
          await toggleNodeDrain(node.node_id, next);
          triggerNodesRefresh();
          pushToast({
            tone: next ? "warning" : "success",
            title: `${host}: ${next ? "Draining enabled" : "Resumed"}`,
          });
        },
      });
      list.push({
        id: `node-lock:${node.node_id}`,
        category: "Node",
        label: `${node.lock_loaded_model ? "Unlock" : "Lock"} Model on ${host}`,
        hint: node.lock_loaded_model ? "model locked" : "unlocked",
        keywords: `lock model vram pin ${host}`,
        run: async () => {
          const next = !node.lock_loaded_model;
          await updateNodeSettings(node.node_id, { lock_loaded_model: next });
          triggerNodesRefresh();
          pushToast({
            tone: "info",
            title: `${host}: Model ${next ? "locked" : "unlocked"}`,
          });
        },
      });
      list.push({
        id: `node-inspect:${node.node_id}`,
        category: "Node",
        label: `Inspect Node Settings: ${host}`,
        hint: tsIp,
        keywords: `inspect settings node ${host} ${tsIp}`,
        run: () => focusNodeSettings(node.node_id),
      });
    }

    list.push({
      id: "onboarding:guide",
      category: "Swarm",
      label: "Open Two-Node Setup Guide",
      hint: "backend, model, peer approval, first prompt",
      keywords: "onboarding first run setup guide two node",
      run: () => {
        window.dispatchEvent(new CustomEvent("lm-swarm:open-guide"));
      },
    });

    list.push({
      id: "swarm:handoff",
      category: "Swarm",
      label: "Guided Coordinator Handoff",
      hint: "drain, demote, promote and verify a worker",
      keywords: "coordinator worker handoff transfer promote demote drain",
      run: () => {
        window.dispatchEvent(new CustomEvent("lm-swarm:open-handoff"));
      },
    });

    list.push({
      id: "mcp:refresh-upstreams",
      category: "MCP",
      label: "Refresh External MCP Upstreams",
      hint: "re-probe every configured upstream",
      keywords: "mcp upstream external refresh reprobe health",
      run: async () => {
        const { upstreams } = await listMcpUpstreams();
        const enabled = upstreams.filter((u) => u.enabled);
        const results = await Promise.all(
          enabled.map((u) =>
            refreshMcpUpstream(u.name)
              .then((r) => r.upstream)
              .catch(() => null),
          ),
        );
        const healthy = results.filter((r) => r?.state === "healthy").length;
        pushToast({
          tone: healthy === enabled.length ? "success" : "warning",
          title: `MCP upstreams refreshed: ${healthy}/${enabled.length} healthy`,
        });
      },
    });

    if (assimilateState === "active") {
      list.push({
        id: "assimilate:release",
        category: "Swarm",
        label: "Release RPC Cluster",
        hint: "worker rpc-servers + llama-server",
        keywords: "release stop teardown rpc cluster assimilate",
        run: async () => {
          const next = await releaseAssimilate();
          setAssimilateState(next.state);
          pushToast({ tone: "info", title: "RPC cluster released" });
        },
      });
    }

    for (const trace of slowTraces) {
      list.push({
        id: `trace-slow:${trace.trace_id}`,
        category: "Trace",
        label: `Open Slow Trace: ${trace.root_name || trace.trace_id.slice(0, 8)}`,
        hint: `${trace.trace_id.slice(0, 12)} · ${trace.duration_ms}ms · ${trace.span_count} spans`,
        keywords: `trace slow latency ${trace.trace_id} ${trace.root_name}`,
        run: () => openTrace(trace.trace_id),
      });
    }

    const seenPaths = new Set<string>();
    for (const f of openFiles) {
      seenPaths.add(f.path);
      list.push({
        id: `open-file:${f.path}`,
        category: "File",
        label: f.name,
        hint: `open · ${f.path}`,
        keywords: f.path,
        run: () => openFile(f.path),
      });
    }
    for (const wf of workspaceFiles) {
      if (seenPaths.has(wf.path)) continue;
      list.push({
        id: `ws-file:${wf.path}`,
        category: "File",
        label: wf.name,
        hint: wf.path,
        keywords: wf.path,
        run: () => openFile(wf.path),
      });
    }

    return list;
  }, [
    nodes,
    slowTraces,
    assimilateState,
    recentTraceIds,
    openTrace,
    setAssimilateOpen,
    openMemoryDrawer,
    memoryWorkspace,
    setMemoryWorkspace,
    bumpMemoryRefresh,
    openFiles,
    workspaceFiles,
    terminalTabsSnapshot,
    theme,
    sidebarCollapsed,
    terminalCollapsed,
    assistantVisible,
    zenMode,
    setTheme,
    setSidebarCollapsed,
    setTerminalCollapsed,
    setAssistantVisible,
    toggleZenMode,
    dispatchTerminalAction,
    requestPipelineLaunch,
    focusNodeSettings,
    triggerNodesRefresh,
    openFile,
    centerView,
    setCenterView,
    pushToast,
  ]);

  const filtered = useMemo(() => {
    if (!query.trim()) return items.slice(0, 40);
    return items
      .map((item) => ({
        item,
        score: fuzzyScore(query, `${item.category} ${item.label} ${item.hint ?? ""} ${item.keywords ?? ""}`),
      }))
      .filter((x) => x.score > 0)
      .sort((a, b) => b.score - a.score)
      .slice(0, 40)
      .map((x) => x.item);
  }, [items, query]);

  useEffect(() => {
    setSelectedIndex((idx) => (filtered.length === 0 ? 0 : Math.min(idx, filtered.length - 1)));
  }, [filtered.length]);

  const execute = useCallback(
    async (item: PaletteItem | undefined) => {
      if (!item || runningAction) return;
      setRunningAction(true);
      close();
      try {
        await item.run();
      } catch (e) {
        pushToast({
          tone: "danger",
          title: `${item.label} failed`,
          detail: e instanceof Error ? e.message : String(e),
        });
      } finally {
        setRunningAction(false);
      }
    },
    [close, pushToast, runningAction],
  );

  if (!commandPaletteOpen) return null;

  const handleModalKeyDown = (e: React.KeyboardEvent<HTMLDivElement>) => {
    e.stopPropagation();
    if (e.key === "Escape") {
      e.preventDefault();
      close();
      return;
    }
    if (e.key === "ArrowDown") {
      e.preventDefault();
      if (filtered.length > 0) setSelectedIndex((i) => (i + 1) % filtered.length);
      return;
    }
    if (e.key === "ArrowUp") {
      e.preventDefault();
      if (filtered.length > 0) setSelectedIndex((i) => (i - 1 + filtered.length) % filtered.length);
      return;
    }
    if (e.key === "Enter") {
      e.preventDefault();
      void execute(filtered[selectedIndex]);
      return;
    }
    if (e.key === "Tab" && modalRef.current) {
      const focusable = Array.from(
        modalRef.current.querySelectorAll<HTMLElement>(
          'button:not([disabled]), input:not([disabled]), [tabindex]:not([tabindex="-1"])',
        ),
      );
      if (focusable.length === 0) return;
      const first = focusable[0];
      const last = focusable[focusable.length - 1];
      if (e.shiftKey && document.activeElement === first) {
        e.preventDefault();
        last.focus();
      } else if (!e.shiftKey && document.activeElement === last) {
        e.preventDefault();
        first.focus();
      }
    }
  };

  return (
    <div
      className="fixed inset-0 z-50 bg-black/65 backdrop-blur-[2px] flex items-start justify-center pt-[12vh] px-4"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget) close();
      }}
    >
      <div
        ref={modalRef}
        role="dialog"
        aria-modal="true"
        aria-label="Swarm Command Palette"
        onKeyDown={handleModalKeyDown}
        className="w-full max-w-xl rounded-lg border border-border-strong bg-panel shadow-2xl overflow-hidden flex flex-col max-h-[70vh]"
      >
        <div className="flex items-center gap-2 px-3 py-2.5 border-b border-border bg-elevated/70">
          <span className="text-xs text-accent font-mono">&gt;</span>
          <input
            ref={inputRef}
            type="text"
            value={query}
            onChange={(e) => {
              setQuery(e.target.value);
              setSelectedIndex(0);
            }}
            placeholder="Jump to file, switch terminal, drain/lock node, run pipeline, switch theme…"
            className="flex-1 bg-transparent text-xs text-foreground placeholder:text-muted outline-none"
          />
          <kbd className="kbd-cap">Esc</kbd>
        </div>

        <div className="flex-1 overflow-y-auto p-1.5 space-y-0.5">
          {filtered.length === 0 ? (
            <div className="px-3 py-6 text-center text-xs text-muted">
              No matching commands, nodes, or files.
            </div>
          ) : (
            filtered.map((item, idx) => {
              const active = idx === selectedIndex;
              return (
                <button
                  key={item.id}
                  type="button"
                  onMouseEnter={() => setSelectedIndex(idx)}
                  onClick={() => void execute(item)}
                  className={`w-full flex items-center gap-2 px-2.5 py-1.5 rounded text-left text-xs transition-colors ${
                    active
                      ? "bg-accent/15 border border-accent/50 text-foreground"
                      : "border border-transparent text-muted hover:text-foreground hover:bg-elevated/50"
                  }`}
                >
                  <span className="pill px-1.5 py-0 text-[9px] uppercase tracking-wider shrink-0">
                    {item.category}
                  </span>
                  <span className="truncate font-medium text-foreground flex-1">{item.label}</span>
                  {item.hint && (
                    <span className="text-[10px] text-muted truncate max-w-[14rem] font-mono">
                      {item.hint}
                    </span>
                  )}
                </button>
              );
            })
          )}
        </div>

        <div className="flex items-center justify-between px-3 py-1.5 border-t border-border bg-recessed/70 text-[10px] text-muted">
          <div className="flex items-center gap-2">
            <span><kbd className="kbd-cap">↑↓</kbd> navigate</span>
            <span><kbd className="kbd-cap">Enter</kbd> run</span>
            <span><kbd className="kbd-cap">Esc</kbd> close</span>
          </div>
          <span className="metric-num">{filtered.length} commands</span>
        </div>
      </div>
    </div>
  );
}
