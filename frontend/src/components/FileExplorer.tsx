// File explorer backed by the daemon /api/fs endpoints. Real files, no mocks.
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useWorkspace } from "../lib/store";
import { useTelemetrySocket } from "../lib/telemetrySocket";
import {
  fsCreateFile,
  fsDelete,
  fsDuplicate,
  fsGit,
  fsList,
  fsMkdir,
  fsRename,
  fsSearch,
  fsSetWorkspace,
  fsWorkspace,
  getApiKey,
  listNodes,
  setActiveFsNode,
  type FsEntry,
  type FsSearchHit,
  type NodeInfo,
} from "../lib/api";

type CreateMode = { parent: string; kind: "file" | "dir" } | { path: string; kind: "rename" };

function joinPath(dir: string, name: string): string {
  if (!dir || dir === ".") return name;
  return `${dir.replace(/\/$/, "")}/${name}`;
}

function parentPath(path: string): string {
  const parts = path.split("/");
  parts.pop();
  return parts.join("/");
}

function iconFor(entry: FsEntry): { label: string; className: string } {
  if (entry.type === "dir") return { label: "DIR", className: "text-accent" };
  const ext = entry.name.includes(".") ? entry.name.split(".").pop()?.toLowerCase() || "" : "";
  if (ext === "rs") return { label: "RS", className: "text-orange-300" };
  if (ext === "ts" || ext === "tsx") return { label: "TS", className: "text-sky-300" };
  if (ext === "js" || ext === "jsx") return { label: "JS", className: "text-yellow-300" };
  if (ext === "json") return { label: "JSON", className: "text-amber-200" };
  if (ext === "md") return { label: "MD", className: "text-emerald-300" };
  if (ext === "css") return { label: "CSS", className: "text-pink-300" };
  if (ext === "toml" || ext === "yml" || ext === "yaml") return { label: "CFG", className: "text-violet-300" };
  if (ext === "py") return { label: "PY", className: "text-lime-300" };
  return { label: "FILE", className: "text-muted" };
}

export function FileExplorer() {
  const {
    openFile,
    openFileAtLine,
    activeFile,
    activeActivity,
    mergeWorkspaceEntries,
    refreshWorkspaceFiles,
    pushToast,
    explorerView,
    setExplorerView,
    renameOpenPaths,
    setTerminalCollapsed,
    dispatchTerminalAction,
    agentTouched,
    queueChatAttachment,
    closeAllFiles,
    openFiles,
  } = useWorkspace();
  const [fsNode, setFsNode] = useState("");
  const [nodes, setNodes] = useState<NodeInfo[]>([]);
  const [workspaceInfo, setWorkspaceInfo] = useState<{ path: string; recent: string[] }>({ path: "", recent: [] });
  const [workspaceDraft, setWorkspaceDraft] = useState("");
  const [path, setPath] = useState("");
  const [entries, setEntries] = useState<FsEntry[]>([]);
  const [tree, setTree] = useState<Map<string, FsEntry[]>>(new Map());
  const [openDirs, setOpenDirs] = useState<Set<string>>(new Set());
  const [selected, setSelected] = useState("");
  const [creating, setCreating] = useState<CreateMode | null>(null);
  const [draft, setDraft] = useState("");
  const [showIgnored, setShowIgnored] = useState(false);
  const [autoReveal, setAutoReveal] = useState(false);
  const [menu, setMenu] = useState<{ x: number; y: number; path: string; entry: FsEntry } | null>(null);
  const [dropTarget, setDropTarget] = useState("");
  const [searchQuery, setSearchQuery] = useState("");
  const [searchRegex, setSearchRegex] = useState(false);
  const [searchHits, setSearchHits] = useState<FsSearchHit[]>([]);
  const [searchError, setSearchError] = useState("");
  const [searching, setSearching] = useState(false);
  const [collapsedGroups, setCollapsedGroups] = useState<Set<string>>(new Set());
  const [gitStatus, setGitStatus] = useState<Map<string, string>>(new Map());
  const scrollerRef = useRef<HTMLDivElement>(null);
  const openDirsRef = useRef(openDirs);
  openDirsRef.current = openDirs;
  const showIgnoredRef = useRef(showIgnored);
  showIgnoredRef.current = showIgnored;
  const listingRoot = path.trim() || ".";

  const loadDir = useCallback(
    async (dir: string) => {
      const body = await fsList(dir || ".", showIgnoredRef.current);
      return body.entries;
    },
    [],
  );

  const refreshTree = useCallback(async () => {
    const scroller = scrollerRef.current;
    const top = scroller?.scrollTop ?? 0;
    try {
      const rootEntries = await loadDir(listingRoot);
      setEntries(rootEntries);
      mergeWorkspaceEntries(listingRoot === "." ? "" : listingRoot, rootEntries);
      const next = new Map<string, FsEntry[]>();
      for (const dir of openDirsRef.current) {
        try {
          const children = await loadDir(dir);
          next.set(dir, children);
          mergeWorkspaceEntries(dir, children);
        } catch {
          // leave a directory that disappeared out of the open set
        }
      }
      setTree(next);
      try {
        const git = await fsGit();
        setGitStatus(new Map(git.files.map((file) => [file.path, file.status])));
      } catch {
        setGitStatus(new Map());
      }
    } catch {
      setEntries([]);
    }
    requestAnimationFrame(() => {
      if (scrollerRef.current) scrollerRef.current.scrollTop = top;
    });
  }, [listingRoot, loadDir, mergeWorkspaceEntries, fsNode]);

  useEffect(() => {
    let cancelled = false;
    const tick = () => {
      void listNodes()
        .then((list) => {
          if (!cancelled) setNodes(list);
        })
        .catch(() => undefined);
    };
    tick();
    const timer = window.setInterval(tick, 5000);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, []);

  useEffect(() => {
    setActiveFsNode(fsNode || null);
    let cancelled = false;
    void fsWorkspace()
      .then((body) => {
        if (cancelled) return;
        setWorkspaceInfo(body);
        setWorkspaceDraft(body.path);
      })
      .catch(() => undefined);
    return () => {
      cancelled = true;
    };
  }, [fsNode]);

  useEffect(() => {
    if (activeActivity !== "explorer") return;
    void refreshTree();
  }, [activeActivity, refreshTree, showIgnored]);

  const confirmDiscardDirty = (action: string): boolean => {
    const dirty = openFiles.filter((file) => file.dirty);
    if (dirty.length === 0) return true;
    const names = dirty.slice(0, 3).map((file) => file.name).join(", ");
    return window.confirm(
      `${dirty.length} open file${dirty.length === 1 ? " has" : "s have"} unsaved changes (${names}). ${action} and discard them?`,
    );
  };

  const chooseNode = (nodeId: string) => {
    if (nodeId === fsNode) return;
    if (!confirmDiscardDirty("Switch node")) return;
    setActiveFsNode(nodeId || null);
    closeAllFiles();
    setOpenDirs(new Set());
    setTree(new Map());
    setSelected("");
    setPath("");
    setFsNode(nodeId);
  };

  const switchWorkspace = async (nextPath: string) => {
    const trimmed = nextPath.trim();
    if (!trimmed) return;
    if (!confirmDiscardDirty("Switch workspace")) return;
    try {
      const body = await fsSetWorkspace(trimmed);
      setWorkspaceInfo(body);
      setWorkspaceDraft(body.path);
      closeAllFiles();
      setOpenDirs(new Set());
      setTree(new Map());
      setSelected("");
      setPath("");
      await refreshTree();
      pushToast({ tone: "success", title: "Workspace switched", detail: body.path });
    } catch (err) {
      pushToast({
        tone: "danger",
        title: "Workspace switch failed",
        detail: err instanceof Error ? err.message : String(err),
      });
    }
  };

  useTelemetrySocket((data) => {
    try {
      const frame = JSON.parse(data) as { type?: string };
      if (frame.type === "fs_changed") {
        const git = (frame as { git?: { path: string; status: string }[] }).git;
        if (Array.isArray(git)) setGitStatus(new Map(git.map((file) => [file.path, file.status])));
        void refreshTree();
      }
    } catch {
      // hardware samples are ignored here
    }
  }, getApiKey() || "explorer");

  const runSearch = useCallback(async () => {
    const q = searchQuery.trim();
    if (!q) {
      setSearchHits([]);
      setSearchError("");
      return;
    }
    setSearching(true);
    try {
      const body = await fsSearch(q, searchRegex, showIgnored);
      setSearchHits(body.matches);
      setSearchError(body.truncated ? "Results capped. Narrow the query." : "");
    } catch (err) {
      setSearchHits([]);
      setSearchError(err instanceof Error ? err.message : String(err));
    } finally {
      setSearching(false);
    }
  }, [searchQuery, searchRegex, showIgnored]);

  const groups = useMemo(() => {
    const map = new Map<string, FsSearchHit[]>();
    for (const hit of searchHits) {
      const list = map.get(hit.path) ?? [];
      list.push(hit);
      map.set(hit.path, list);
    }
    return Array.from(map.entries());
  }, [searchHits]);

  const revealFile = useCallback(
    async (filePath: string) => {
      const parts = filePath.split("/");
      const dirs: string[] = [];
      for (let i = 0; i < parts.length - 1; i += 1) dirs.push(parts.slice(0, i + 1).join("/"));
      setOpenDirs((prev) => {
        const next = new Set(prev);
        for (const dir of dirs) next.add(dir);
        return next;
      });
      const next = new Map(tree);
      for (const dir of dirs) {
        if (!next.has(dir)) {
          try {
            const children = await loadDir(dir);
            next.set(dir, children);
          } catch {
            // skip unreadable parents
          }
        }
      }
      setTree(next);
      setSelected(filePath);
      requestAnimationFrame(() => {
        scrollerRef.current?.querySelector(`[data-path="${CSS.escape(filePath)}"]`)?.scrollIntoView({ block: "nearest" });
      });
    },
    [loadDir, tree],
  );

  useEffect(() => {
    if (!autoReveal || !activeFile) return;
    void revealFile(activeFile.path);
    // Reveal follows the active path only. `revealFile` closes over the tree.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [autoReveal, activeFile?.path]);

  const submitDraft = async () => {
    if (!creating) return;
    const name = draft.trim();
    if (!name) return;
    try {
      if (creating.kind === "rename") {
        const next = joinPath(parentPath(creating.path), name);
        await fsRename(creating.path, next);
        renameOpenPaths(creating.path, next);
        setSelected(next);
        pushToast({ tone: "success", title: `Renamed to ${name}` });
      } else {
        const target = joinPath(creating.parent, name);
        if (creating.kind === "dir") await fsMkdir(target);
        else await fsCreateFile(target);
        setOpenDirs((prev) => new Set(prev).add(creating.parent));
        pushToast({ tone: "success", title: `Created ${target}` });
      }
      setCreating(null);
      setDraft("");
      await refreshTree();
      void refreshWorkspaceFiles(true);
    } catch (err) {
      pushToast({
        tone: "danger",
        title: "File action failed",
        detail: err instanceof Error ? err.message : String(err),
      });
    }
  };

  const removeEntry = async (full: string, entry: FsEntry) => {
    if (!window.confirm(`Delete ${entry.name}?`)) return;
    try {
      await fsDelete(full, entry.type === "dir");
      if (selected === full || selected.startsWith(`${full}/`)) setSelected("");
      await refreshTree();
      void refreshWorkspaceFiles(true);
      pushToast({ tone: "info", title: `Deleted ${entry.name}` });
    } catch (err) {
      pushToast({
        tone: "danger",
        title: "Delete failed",
        detail: err instanceof Error ? err.message : String(err),
      });
    }
  };

  const duplicateEntry = async (full: string) => {
    try {
      const copied = await fsDuplicate(full);
      await refreshTree();
      pushToast({ tone: "success", title: `Duplicated to ${copied.path}` });
    } catch (err) {
      pushToast({
        tone: "danger",
        title: "Duplicate failed",
        detail: err instanceof Error ? err.message : String(err),
      });
    }
  };

  const revealInTerminal = (full: string, entry: FsEntry) => {
    const cwd = entry.type === "dir" ? full : parentPath(full) || ".";
    setTerminalCollapsed(false);
    dispatchTerminalAction({ kind: "reveal", cwd });
  };

  const moveEntry = async (from: string, destDir: string) => {
    if (!from || from === destDir || destDir.startsWith(`${from}/`)) return;
    const name = from.split("/").pop() || from;
    const to = joinPath(destDir === "." ? "" : destDir, name);
    if (to === from) return;
    try {
      await fsRename(from, to);
      renameOpenPaths(from, to);
      setSelected(to);
      await refreshTree();
      pushToast({ tone: "success", title: `Moved to ${to}` });
    } catch (err) {
      pushToast({
        tone: "danger",
        title: "Move failed",
        detail: err instanceof Error ? err.message : String(err),
      });
    }
  };

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      const target = event.target as HTMLElement | null;
      if (target && (target.tagName === "INPUT" || target.tagName === "TEXTAREA" || target.isContentEditable)) return;
      if (!selected) return;
      if (event.key === "F2") {
        event.preventDefault();
        setCreating({ kind: "rename", path: selected });
        setDraft(selected.split("/").pop() || selected);
      } else if (event.key === "Delete") {
        event.preventDefault();
        const name = selected.split("/").pop() || selected;
        const entry = findEntry(entries, tree, selected);
        if (entry) void removeEntry(selected, entry);
        else void removeEntry(selected, { name, type: "file", size: 0, modified: null });
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [entries, selected, tree]);

  useEffect(() => {
    if (!menu) return;
    const close = () => setMenu(null);
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") setMenu(null);
    };
    window.addEventListener("click", close);
    window.addEventListener("keydown", onKey);
    return () => {
      window.removeEventListener("click", close);
      window.removeEventListener("keydown", onKey);
    };
  }, [menu]);

  const beginCreate = (kind: "file" | "dir", parent = selected && !selected.includes(".") ? selected : parentPath(selected)) => {
    const folder = parent || (listingRoot === "." ? "" : listingRoot);
    setCreating({ kind, parent: folder });
    setDraft("");
    setMenu(null);
  };

  return (
    <div className="flex flex-col h-full min-h-0 bg-panel">
      <NodeWorkspaceBar
        nodes={nodes}
        fsNode={fsNode}
        workspacePath={workspaceInfo.path}
        recent={workspaceInfo.recent}
        draft={workspaceDraft}
        onDraft={setWorkspaceDraft}
        onNode={chooseNode}
        onWorkspace={(next) => void switchWorkspace(next)}
      />
      <div className="sticky top-0 z-10 flex items-center gap-1 px-2 py-2 border-b border-border bg-elevated/80 shrink-0">
        <h2 className="text-[11px] uppercase tracking-wider text-muted shrink-0">Explorer</h2>
        <button type="button" onClick={() => setExplorerView("files")} className={`btn px-1.5 py-0.5 text-[10px] ${explorerView === "files" ? "text-foreground" : "text-muted"}`}>Files</button>
        <button type="button" onClick={() => setExplorerView("search")} className={`btn px-1.5 py-0.5 text-[10px] ${explorerView === "search" ? "text-foreground" : "text-muted"}`} title="Search workspace (Ctrl+Shift+F)">Search</button>
      </div>
      {explorerView === "search" ? (
        <div className="flex flex-col flex-1 min-h-0">
          <form className="flex items-center gap-1 px-2 py-1.5 border-b border-border" onSubmit={(event) => { event.preventDefault(); void runSearch(); }}>
            <input autoFocus value={searchQuery} onChange={(event) => setSearchQuery(event.target.value)} placeholder={searchRegex ? "regex" : "search text"} className="field flex-1 px-1.5 py-0.5 text-[11px]" aria-label="Workspace search" />
            <label className="flex items-center gap-1 text-[10px] text-muted shrink-0">
              <input type="checkbox" checked={searchRegex} onChange={(event) => setSearchRegex(event.target.checked)} />
              .*
            </label>
            <button type="submit" className="btn px-1.5 py-0.5 text-[10px]" disabled={searching}>{searching ? "…" : "Find"}</button>
          </form>
          <div className="flex-1 overflow-y-auto min-h-0 p-1">
            {searchError && <div className="px-2 py-1 text-[10px] text-muted">{searchError}</div>}
            {groups.map(([file, hits]) => {
              const collapsed = collapsedGroups.has(file);
              return (
                <div key={file} className="mb-1">
                  <button type="button" className="w-full text-left px-2 py-0.5 text-[11px] font-mono text-foreground hover:bg-elevated/60 rounded" onClick={() => setCollapsedGroups((prev) => { const next = new Set(prev); if (next.has(file)) next.delete(file); else next.add(file); return next; })}>
                    {collapsed ? "▸" : "▾"} {file}<span className="text-muted"> {hits.length}</span>
                  </button>
                  {!collapsed && hits.map((hit) => (
                    <button key={`${hit.path}:${hit.line}:${hit.column}:${hit.preview}`} type="button" className="block w-full text-left pl-5 pr-2 py-0.5 text-[10px] text-muted hover:bg-elevated/60 hover:text-foreground rounded" onClick={() => openFileAtLine(hit.path, hit.line, hit.column)}>
                      <span className="text-accent">{hit.line}:{hit.column}</span> {hit.preview}
                    </button>
                  ))}
                </div>
              );
            })}
          </div>
        </div>
      ) : (
        <>
          <div className="flex items-center gap-1 px-2 py-1 border-b border-border shrink-0">
            <button type="button" className="btn px-1.5 py-0.5 text-[10px]" onClick={() => setOpenDirs(new Set())} title="Collapse all">Collapse</button>
            <button type="button" className={`btn px-1.5 py-0.5 text-[10px] ${autoReveal ? "text-accent" : "text-muted"}`} onClick={() => { setAutoReveal((value) => !value); if (activeFile) void revealFile(activeFile.path); }} title="Reveal the active editor file">Reveal</button>
            <label className="ml-auto flex items-center gap-1 text-[10px] text-muted">
              <input type="checkbox" checked={showIgnored} onChange={(event) => setShowIgnored(event.target.checked)} />
              Ignored
            </label>
          </div>
          <div ref={scrollerRef} className="flex-1 overflow-y-auto min-h-0 p-1" onClick={() => setMenu(null)}>
            {entries.length === 0 && <div className="px-2 py-3 text-[11px] text-muted text-center">No workspace files</div>}
            {renderEntries(entries, listingRoot === "." ? "" : listingRoot, 0)}
          </div>
          <div className="flex gap-1 px-2 py-1.5 border-t border-border bg-elevated/40 shrink-0">
            <button type="button" onClick={() => beginCreate("dir", listingRoot === "." ? "" : listingRoot)} className="btn flex-1 text-[10px] py-1">+ Folder</button>
            <button type="button" onClick={() => beginCreate("file", listingRoot === "." ? "" : listingRoot)} className="btn flex-1 text-[10px] py-1">+ File</button>
          </div>
        </>
      )}
      {menu && (
        <div className="fixed z-50 min-w-40 rounded border border-border bg-panel py-1 shadow-lg" style={{ left: menu.x, top: menu.y }} onClick={(event) => event.stopPropagation()}>
          {menu.entry.type === "dir" && (
            <>
              <MenuButton label="New File" onClick={() => beginCreate("file", menu.path)} />
              <MenuButton label="New Folder" onClick={() => beginCreate("dir", menu.path)} />
            </>
          )}
          <MenuButton label="Rename" onClick={() => { setCreating({ kind: "rename", path: menu.path }); setDraft(menu.entry.name); setMenu(null); }} />
          <MenuButton label="Duplicate" onClick={() => { setMenu(null); void duplicateEntry(menu.path); }} />
          <MenuButton label="Delete" onClick={() => { setMenu(null); void removeEntry(menu.path, menu.entry); }} />
          <MenuButton label="Copy Relative Path" onClick={() => { void navigator.clipboard.writeText(menu.path); pushToast({ tone: "success", title: "Copied relative path" }); setMenu(null); }} />
          <MenuButton label="Reveal in Terminal" onClick={() => { revealInTerminal(menu.path, menu.entry); setMenu(null); }} />
          <MenuButton label="Add to Chat" onClick={() => { queueChatAttachment({ kind: menu.entry.type === "dir" ? "folder" : "file", path: menu.path, name: menu.entry.name }); setMenu(null); }} />
        </div>
      )}
    </div>
  );

  function renderEntries(list: FsEntry[], dir: string, depth: number) {
    const rows = list.map((entry) => {
      const full = joinPath(dir, entry.name);
      const expanded = openDirs.has(full);
      const children = tree.get(full);
      const icon = iconFor(entry);
      return (
        <div key={full}>
          <div
            data-path={full}
            style={{ paddingLeft: `${depth * 12 + 4}px` }}
            className={`group flex items-center gap-1 pr-1 py-0.5 rounded text-xs select-none ${agentTouched.includes(full) ? "bg-accent/15" : selected === full ? "bg-elevated" : "hover:bg-elevated/60"} ${dropTarget === full ? "ring-1 ring-accent" : ""} ${entry.ignored ? "opacity-45" : ""} ${gitStatus.get(full) === "D" ? "line-through" : ""}`}
            draggable
            onDragStart={(event) => {
              event.dataTransfer.setData("text/plain", full);
              event.dataTransfer.effectAllowed = "move";
            }}
            onDragOver={(event) => {
              if (entry.type !== "dir") return;
              event.preventDefault();
              setDropTarget(full);
            }}
            onDragLeave={() => setDropTarget((current) => (current === full ? "" : current))}
            onDrop={(event) => {
              event.preventDefault();
              setDropTarget("");
              const from = event.dataTransfer.getData("text/plain");
              if (entry.type === "dir") void moveEntry(from, full);
            }}
            onContextMenu={(event) => {
              event.preventDefault();
              setSelected(full);
              setMenu({ x: event.clientX, y: event.clientY, path: full, entry });
            }}
          >
            <button
              type="button"
              onClick={() => {
                setSelected(full);
                if (entry.type === "dir") {
                  setOpenDirs((prev) => {
                    const next = new Set(prev);
                    if (next.has(full)) next.delete(full);
                    else next.add(full);
                    return next;
                  });
                  if (!tree.has(full)) {
                    void loadDir(full).then((children) => {
                      setTree((prev) => new Map(prev).set(full, children));
                      mergeWorkspaceEntries(full, children);
                    }).catch(() => undefined);
                  }
                } else openFile(full);
              }}
              className="flex items-center gap-1.5 flex-1 min-w-0 text-left py-0.5"
            >
              <span className="text-[10px] text-muted w-3 shrink-0">{entry.type === "dir" ? (expanded ? "▾" : "▸") : ""}</span>
              <span className={`w-7 shrink-0 text-[8px] font-semibold tracking-wide ${icon.className}`}>{icon.label}</span>
              <span className={`truncate ${statusClass(gitStatus.get(full))} ${entry.type === "dir" ? "font-medium" : ""}`} title={full}>{entry.name}</span>
              {entry.type === "dir" && directoryDirty(full, gitStatus) && <span className="h-1.5 w-1.5 rounded-full bg-amber-300 shrink-0" title="modified inside" />}
              {entry.type !== "dir" && gitStatus.get(full) && (
                <span className={`text-[9px] font-semibold shrink-0 ${statusClass(gitStatus.get(full))}`}>{gitStatus.get(full)}</span>
              )}
            </button>
            <button
              type="button"
              title="Add to Chat"
              className="opacity-0 group-hover:opacity-100 px-1 text-[11px] text-muted hover:text-accent shrink-0"
              onClick={(event) => {
                event.stopPropagation();
                queueChatAttachment({ kind: entry.type === "dir" ? "folder" : "file", path: full, name: entry.name });
              }}
            >
              +
            </button>
          </div>
          {creating?.kind === "rename" && creating.path === full && (
            <InlineDraft value={draft} onChange={setDraft} onSubmit={() => void submitDraft()} onCancel={() => setCreating(null)} />
          )}
          {entry.type === "dir" && expanded && children && renderEntries(children, full, depth + 1)}
          {creating && creating.kind !== "rename" && creating.parent === full && expanded && (
            <InlineDraft value={draft} onChange={setDraft} onSubmit={() => void submitDraft()} onCancel={() => setCreating(null)} />
          )}
        </div>
      );
    });
    if (creating && creating.kind !== "rename" && creating.parent === dir) {
      rows.unshift(
        <InlineDraft key="draft" value={draft} onChange={setDraft} onSubmit={() => void submitDraft()} onCancel={() => setCreating(null)} />,
      );
    }
    return rows;
  }
}

function NodeWorkspaceBar({
  nodes,
  fsNode,
  workspacePath,
  recent,
  draft,
  onDraft,
  onNode,
  onWorkspace,
}: {
  nodes: NodeInfo[];
  fsNode: string;
  workspacePath: string;
  recent: string[];
  draft: string;
  onDraft: (value: string) => void;
  onNode: (nodeId: string) => void;
  onWorkspace: (path: string) => void;
}) {
  const local = nodes.find((node) => node.self);
  const peers = nodes.filter(
    (node) => !node.self && (node.online || node.connection_state === "connected" || node.connection_state === "reconnecting"),
  );
  const active = fsNode ? nodes.find((node) => node.node_id === fsNode) : local;
  const label = active?.name || (fsNode ? fsNode.slice(0, 8) : "This machine");
  const remote = Boolean(fsNode);
  const choices = Array.from(new Set([workspacePath, ...recent].filter(Boolean)));
  return (
    <div className="flex flex-col gap-1 px-2 py-1.5 border-b border-border bg-recessed/50 shrink-0">
      <div className="flex items-center gap-1">
        <span className={`rounded px-1.5 py-0.5 text-[9px] font-semibold uppercase tracking-wide ${remote ? "bg-sky-400/15 text-sky-200" : "bg-accent/15 text-accent"}`}>
          {remote ? "remote" : "local"}
        </span>
        <span className="truncate text-[10px] text-foreground" title={label}>{label}</span>
        <select
          aria-label="Filesystem node"
          value={fsNode}
          onChange={(event) => onNode(event.target.value)}
          className="field ml-auto max-w-[9rem] px-1 py-0.5 text-[10px]"
        >
          <option value="">{local?.name || "This machine"}</option>
          {peers.map((node) => (
            <option key={node.node_id} value={node.node_id}>
              {node.name || node.node_id.slice(0, 8)}
            </option>
          ))}
        </select>
      </div>
      <form
        className="flex items-center gap-1"
        onSubmit={(event) => {
          event.preventDefault();
          onWorkspace(draft);
        }}
      >
        <select
          aria-label="Recent workspaces"
          value={workspacePath}
          onChange={(event) => onWorkspace(event.target.value)}
          className="field max-w-[7rem] px-1 py-0.5 text-[10px]"
          title="Recent workspace roots"
        >
          {choices.length === 0 && <option value="">workspace</option>}
          {choices.map((item) => (
            <option key={item} value={item}>
              {item.split("/").pop() || item}
            </option>
          ))}
        </select>
        <input
          value={draft}
          onChange={(event) => onDraft(event.target.value)}
          className="field min-w-0 flex-1 px-1.5 py-0.5 text-[10px] font-mono"
          aria-label="Workspace root"
          spellCheck={false}
        />
      </form>
    </div>
  );
}

function statusClass(status: string | undefined): string {
  if (status === "M" || status === "R") return "text-amber-200";
  if (status === "U" || status === "A") return "text-emerald-200";
  if (status === "D") return "text-red-300";
  return "text-foreground";
}

function directoryDirty(dir: string, git: Map<string, string>): boolean {
  for (const path of git.keys()) {
    if (path === dir || path.startsWith(`${dir}/`)) return true;
  }
  return false;
}

function findEntry(entries: FsEntry[], tree: Map<string, FsEntry[]>, path: string): FsEntry | null {
  const name = path.split("/").pop();
  const walk = (list: FsEntry[], dir: string): FsEntry | null => {
    for (const entry of list) {
      const full = joinPath(dir, entry.name);
      if (full === path || entry.name === name && full === path) return entry;
      const children = tree.get(full);
      if (children) {
        const found = walk(children, full);
        if (found) return found;
      }
    }
    return null;
  };
  return walk(entries, "");
}

function InlineDraft({ value, onChange, onSubmit, onCancel }: { value: string; onChange: (value: string) => void; onSubmit: () => void; onCancel: () => void }) {
  const cancelled = useRef(false);
  return (
    <div className="px-2 py-0.5">
      <input
        autoFocus
        value={value}
        onChange={(event) => onChange(event.target.value)}
        onKeyDown={(event) => {
          if (event.key === "Enter") {
            event.preventDefault();
            onSubmit();
          }
          if (event.key === "Escape") {
            event.preventDefault();
            cancelled.current = true;
            onCancel();
          }
        }}
        onBlur={() => {
          if (cancelled.current) return;
          onSubmit();
        }}
        className="field w-full px-1.5 py-0.5 text-[11px]"
        aria-label="Name"
      />
    </div>
  );
}

function MenuButton({ label, onClick }: { label: string; onClick: () => void }) {
  return (
    <button type="button" className="block w-full px-3 py-1 text-left text-[11px] text-foreground hover:bg-elevated" onClick={onClick}>
      {label}
    </button>
  );
}
