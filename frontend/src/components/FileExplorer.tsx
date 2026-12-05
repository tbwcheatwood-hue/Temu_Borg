// File explorer backed by the daemon /api/fs endpoints. Real files, no mocks.
import { useCallback, useEffect, useState } from "react";
import { useWorkspace } from "../lib/store";
import { fsList, fsMkdir, fsWrite, fsDelete, type FsEntry } from "../lib/api";

export function FileExplorer() {
  const { openFile, activeActivity, mergeWorkspaceEntries, refreshWorkspaceFiles, pushToast } =
    useWorkspace();
  const [path, setPath] = useState("");
  const [entries, setEntries] = useState<FsEntry[]>([]);
  const [tree, setTree] = useState<Map<string, FsEntry[]>>(new Map());
  const [openDirs, setOpenDirs] = useState<Set<string>>(new Set([""]));
  const [newName, setNewName] = useState("");
  const [creating, setCreating] = useState<"file" | "dir" | null>(null);

  const load = useCallback(
    async (p: string) => {
      try {
        const { entries: nextEntries } = await fsList(p);
        setEntries(nextEntries);
        mergeWorkspaceEntries(p, nextEntries);
      } catch {
        setEntries([]);
      }
    },
    [mergeWorkspaceEntries],
  );

  useEffect(() => {
    if (activeActivity !== "explorer") return;
    void load(path);
  }, [path, activeActivity, load]);

  const toggleDir = async (full: string) => {
    const currentlyOpen = openDirs.has(full);
    setOpenDirs((prev) => {
      const next = new Set(prev);
      if (next.has(full)) next.delete(full);
      else next.add(full);
      return next;
    });
    if (currentlyOpen) return;
    if (!tree.has(full)) {
      try {
        const { entries: children } = await fsList(full);
        setTree((prev) => new Map(prev).set(full, children));
        mergeWorkspaceEntries(full, children);
      } catch {
        // ignore unreadable dir
      }
    }
  };

  const handleCreate = async () => {
    if (!newName.trim()) return;
    const target = path ? `${path}/${newName.trim()}` : newName.trim();
    try {
      if (creating === "dir") await fsMkdir(target);
      else await fsWrite(target, "");
      setCreating(null);
      setNewName("");
      void load(path);
      void refreshWorkspaceFiles(true);
      pushToast({ tone: "success", title: `Created ${target}` });
    } catch (e) {
      pushToast({
        tone: "danger",
        title: `Failed to create ${creating}`,
        detail: e instanceof Error ? e.message : String(e),
      });
    }
  };

  const handleDelete = async (full: string, entry: FsEntry) => {
    if (!window.confirm(`Delete ${entry.name}?`)) return;
    try {
      await fsDelete(full, entry.type === "dir");
      void load(path);
      void refreshWorkspaceFiles(true);
      pushToast({ tone: "info", title: `Deleted ${entry.name}` });
    } catch (e) {
      pushToast({
        tone: "danger",
        title: "Delete failed",
        detail: e instanceof Error ? e.message : String(e),
      });
    }
  };

  return (
    <div className="flex flex-col h-full min-h-0 bg-panel">
      <div className="sticky top-0 z-10 flex items-center gap-2 px-3 py-2 border-b border-border bg-elevated/80 backdrop-blur-sm shrink-0">
        <h2 className="text-[11px] uppercase tracking-wider text-muted shrink-0">Explorer</h2>
        <button
          type="button"
          onClick={() => setPath((p) => p.split("/").slice(0, -1).join("/"))}
          className="ml-auto btn px-1.5 py-0.5 text-[10px] text-muted hover:text-foreground"
          disabled={path === ""}
          title="Parent directory"
        >
          ..
        </button>
      </div>
      <div className="flex items-center gap-1 px-2 py-1.5 border-b border-border bg-recessed/40 shrink-0">
        <label className="text-[10px] text-muted shrink-0 whitespace-nowrap">root</label>
        <input
          value={path}
          onChange={(e) => setPath(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter") {
              e.preventDefault();
              void load(path);
            }
            if (e.key === "Escape") setPath("");
          }}
          placeholder="workspace path"
          className="field flex-1 px-1.5 py-0.5 text-[10px] font-mono"
          title="IDE workspace root — set ide.workspace_dir in lm-swarm.toml"
        />
      </div>
      <div className="flex-1 overflow-y-auto min-h-0 p-1">
        {entries.length === 0 && (
          <div className="px-2 py-3 text-[11px] text-muted text-center">
            {path ? "(empty directory)" : "No workspace files"}
          </div>
        )}
        {renderEntries(entries, path, 0)}
        {creating && (
          <div className="px-2 py-1 flex gap-1">
            <input
              autoFocus
              value={newName}
              onChange={(e) => setNewName(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter") void handleCreate();
                if (e.key === "Escape") setCreating(null);
              }}
              placeholder={creating === "dir" ? "folder name" : "file name"}
              className="field flex-1 px-1.5 py-0.5 text-[10px]"
            />
            <button
              type="button"
              onClick={() => void handleCreate()}
              className="btn btn-primary px-1.5 py-0.5 text-[10px]"
            >
              create
            </button>
            <button
              type="button"
              onClick={() => setCreating(null)}
              className="btn px-1.5 py-0.5 text-[10px]"
            >
              cancel
            </button>
          </div>
        )}
      </div>
      <div className="flex gap-1 px-2 py-1.5 border-t border-border bg-elevated/40 shrink-0">
        <button
          type="button"
          onClick={() => setCreating("dir")}
          className="btn flex-1 text-[10px] py-1"
        >
          + Folder
        </button>
        <button
          type="button"
          onClick={() => setCreating("file")}
          className="btn flex-1 text-[10px] py-1"
        >
          + File
        </button>
      </div>
    </div>
  );

  function renderEntries(list: FsEntry[], dir: string, depth: number) {
    return list.map((entry) => {
      const full = dir ? `${dir}/${entry.name}` : entry.name;
      const expanded = openDirs.has(full);
      const children = tree.get(full);
      return (
        <div key={full}>
          <div
            style={{ paddingLeft: `${depth * 10 + 6}px` }}
            className="group flex items-center gap-1 pr-1 py-0.5 rounded text-xs select-none hover:bg-elevated/60"
          >
            <button
              type="button"
              onClick={() => {
                if (entry.type === "dir") void toggleDir(full);
                else openFile(full);
              }}
              className="flex items-center gap-1.5 flex-1 min-w-0 text-left py-0.5"
            >
              <span className="text-[10px] text-muted w-3 shrink-0">
                {entry.type === "dir" ? (expanded ? "▾" : "▸") : "•"}
              </span>
              <span
                className={`truncate ${entry.type === "dir" ? "text-muted font-medium" : "text-foreground"}`}
                title={full}
              >
                {entry.name}
              </span>
            </button>
            <button
              type="button"
              onClick={(e) => {
                e.stopPropagation();
                void handleDelete(full, entry);
              }}
              className="opacity-0 group-hover:opacity-100 px-1 text-[10px] text-muted hover:text-destructive shrink-0"
              title="delete"
            >
              ×
            </button>
          </div>
          {entry.type === "dir" && expanded && children && renderEntries(children, full, depth + 1)}
        </div>
      );
    });
  }
}
