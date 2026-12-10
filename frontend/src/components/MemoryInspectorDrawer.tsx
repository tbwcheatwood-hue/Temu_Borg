// Repo-memory inspector: workspace memories, the `.temu-borg/memory.md` ledger
// and the bounded AGENTS.md digest. Every control calls a real endpoint.
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { fsWorkspace } from "../lib/api";
import {
  createMemory,
  deleteMemory,
  listMemories,
  memorySyncStatus,
  setMemorySyncConfig,
  syncMemories,
  updateMemory,
  type MemoryKind,
  type MemoryRecord,
  type SyncStatus,
} from "../lib/memoryApi";
import {
  describeSyncReport,
  isLockdownError,
  memoryErrorMessage,
  pendingHint,
  relativeSyncTime,
  shouldApplyResult,
  syncStateLabel,
  syncStateTone,
  toggleFailureMessage,
  type SyncOutcome,
} from "../lib/memorySyncHelpers";
import { useCommandPalette, useWorkspace } from "../lib/store";
import { TactileSwitch } from "./TactileSwitch";

const KIND_ORDER: MemoryKind[] = ["pinned", "procedural", "semantic", "episodic"];

const KIND_LABEL: Record<MemoryKind, string> = {
  pinned: "Pinned",
  procedural: "Procedural",
  semantic: "Semantic",
  episodic: "Episodic",
};

function conflictPath(workspace: string): string {
  return `${workspace.replace(/\/+$/, "")}/.temu-borg/memory.conflicts.md`;
}

export function MemoryInspectorDrawer() {
  const {
    memoryDrawer,
    closeMemoryDrawer,
    memoryWorkspace,
    setMemoryWorkspace,
    memoryRefreshToken,
    bumpMemoryRefresh,
    pushToast,
  } = useWorkspace();
  const { commandPaletteOpen } = useCommandPalette();
  const { open } = memoryDrawer;

  const [memories, setMemories] = useState<MemoryRecord[]>([]);
  const [total, setTotal] = useState(0);
  const [status, setStatus] = useState<SyncStatus | null>(null);
  const [loading, setLoading] = useState(false);
  const [resolvingPath, setResolvingPath] = useState(false);
  const [error, setError] = useState("");
  const [query, setQuery] = useState("");
  const [draftPath, setDraftPath] = useState("");
  const [syncing, setSyncing] = useState(false);
  const [busyId, setBusyId] = useState("");
  const [outcome, setOutcome] = useState<SyncOutcome | null>(null);
  const [lockdown, setLockdown] = useState(false);
  // Optimistic overrides for the two config toggles. A rejected PATCH drops the
  // key again, so the switch falls back to the stored value.
  const [configOverride, setConfigOverride] = useState<{
    auto_sync_enabled?: boolean;
    agents_md_enabled?: boolean;
  }>({});

  // Workspace + request guards: a late answer for another workspace, or for a
  // request a newer one replaced, must never touch what is on screen.
  const currentWs = useRef<string | null>(memoryWorkspace);
  currentWs.current = memoryWorkspace;
  const listToken = useRef(0);
  const statusToken = useRef(0);
  const syncToken = useRef(0);

  const [formOpen, setFormOpen] = useState(false);
  const [draftKind, setDraftKind] = useState<MemoryKind>("semantic");
  const [draftTitle, setDraftTitle] = useState("");
  const [draftBody, setDraftBody] = useState("");
  const [draftTags, setDraftTags] = useState("");
  const [draftPinned, setDraftPinned] = useState(false);

  // Fill the workspace from the daemon's active IDE root the first time.
  useEffect(() => {
    if (!open || memoryWorkspace) return;
    let active = true;
    setResolvingPath(true);
    fsWorkspace()
      .then((info) => {
        if (!active) return;
        setMemoryWorkspace(info.path);
      })
      .catch((err) => {
        if (active) setError(memoryErrorMessage(err));
      })
      .finally(() => {
        if (active) setResolvingPath(false);
      });
    return () => {
      active = false;
    };
  }, [open, memoryWorkspace, setMemoryWorkspace]);

  useEffect(() => {
    setDraftPath(memoryWorkspace ?? "");
  }, [memoryWorkspace]);

  // Memory list, debounced while the search box is in use.
  useEffect(() => {
    if (!open || !memoryWorkspace) return;
    const ws = memoryWorkspace;
    const token = ++listToken.current;
    let active = true;
    setLoading(true);
    const timer = window.setTimeout(
      () => {
        listMemories(ws, { limit: 200, query: query.trim() || undefined })
          .then((res) => {
            if (!active || !shouldApplyResult(ws, currentWs.current, token, listToken.current)) return;
            setMemories(res.memories);
            setTotal(res.total);
            setError("");
            setLockdown(false);
          })
          .catch((err) => {
            if (!active || !shouldApplyResult(ws, currentWs.current, token, listToken.current)) return;
            setLockdown(isLockdownError(err));
            setError(memoryErrorMessage(err));
          })
          .finally(() => {
            if (active && shouldApplyResult(ws, currentWs.current, token, listToken.current)) {
              setLoading(false);
            }
          });
      },
      query.trim() ? 250 : 0,
    );
    return () => {
      active = false;
      window.clearTimeout(timer);
    };
  }, [open, memoryWorkspace, query, memoryRefreshToken]);

  // Sync status: once on open, every 15 s while the drawer stays open, and on
  // every refresh token bump.
  useEffect(() => {
    if (!open || !memoryWorkspace) return;
    const ws = memoryWorkspace;
    let active = true;
    const load = () => {
      const token = ++statusToken.current;
      memorySyncStatus(ws)
        .then((next) => {
          if (!active || !shouldApplyResult(ws, currentWs.current, token, statusToken.current)) return;
          setStatus(next);
          setLockdown(next.state === "locked");
        })
        .catch((err) => {
          if (!active || !shouldApplyResult(ws, currentWs.current, token, statusToken.current)) return;
          setLockdown(isLockdownError(err));
          setError(memoryErrorMessage(err));
        });
    };
    load();
    const timer = window.setInterval(load, 15_000);
    return () => {
      active = false;
      window.clearInterval(timer);
    };
  }, [open, memoryWorkspace, memoryRefreshToken]);

  useEffect(() => {
    if (!open || commandPaletteOpen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        closeMemoryDrawer();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [open, commandPaletteOpen, closeMemoryDrawer]);

  // One refresh path: the token bump re-runs both the status and the list
  // effects, so a late answer cannot overwrite a newer workspace.
  const refreshAll = useCallback(() => {
    bumpMemoryRefresh();
  }, [bumpMemoryRefresh]);

  const applyPath = useCallback(() => {
    const next = draftPath.trim();
    if (!next) return;
    // Drop every in-flight answer from the previous workspace.
    listToken.current += 1;
    statusToken.current += 1;
    syncToken.current += 1;
    setSyncing(false);
    setMemoryWorkspace(next);
    setStatus(null);
    setMemories([]);
    setTotal(0);
    setError("");
    setOutcome(null);
    setConfigOverride({});
    setQuery("");
  }, [draftPath, setMemoryWorkspace]);

  // The single manual-sync entry point: Sync Now calls this, and the palette
  // action only opens the drawer and bumps `memoryRefreshToken`, so both paths
  // read the same status and land in the same backend route.
  const runSync = useCallback(async () => {
    if (!memoryWorkspace || syncing) return;
    const ws = memoryWorkspace;
    const token = ++syncToken.current;
    setSyncing(true);
    setError("");
    setOutcome(null);
    try {
      const report = await syncMemories({ workspace: ws, direction: "both" });
      if (!shouldApplyResult(ws, currentWs.current, token, syncToken.current)) return;
      const next = describeSyncReport(report);
      setOutcome(next);
      setLockdown(false);
      pushToast({
        tone: next.tone === "ok" ? "success" : next.tone === "warn" ? "warning" : "danger",
        title: next.tone === "ok" ? "Workspace memory synced" : "Workspace memory phase finished",
        detail: next.message,
      });
      refreshAll();
    } catch (err) {
      if (!shouldApplyResult(ws, currentWs.current, token, syncToken.current)) return;
      const locked = isLockdownError(err);
      const message = memoryErrorMessage(err);
      setLockdown(locked);
      setError(message);
      pushToast({
        tone: "danger",
        title: locked ? "Read-only lockdown is on" : "Workspace memory sync failed",
        detail: message,
      });
    } finally {
      setSyncing(false);
    }
  }, [memoryWorkspace, syncing, pushToast, refreshAll]);

  const patchConfig = useCallback(
    async (patch: { auto_sync_enabled?: boolean; agents_md_enabled?: boolean }) => {
      if (!memoryWorkspace) return;
      const ws = memoryWorkspace;
      const clearOverride = () =>
        setConfigOverride((prev) => {
          const next = { ...prev };
          if ("auto_sync_enabled" in patch) delete next.auto_sync_enabled;
          if ("agents_md_enabled" in patch) delete next.agents_md_enabled;
          return next;
        });
      // Flip at once, then reconcile with the daemon.
      setConfigOverride((prev) => ({ ...prev, ...patch }));
      setBusyId("config");
      try {
        const next = await setMemorySyncConfig(ws, patch);
        if (currentWs.current !== ws) return;
        setStatus(next);
        clearOverride();
        setError("");
        setLockdown(false);
        pushToast({ tone: "success", title: "Sync setting saved", detail: `/${ws}` });
        refreshAll();
      } catch (err) {
        if (currentWs.current !== ws) return;
        // Rejected: restore the stored value and say why.
        clearOverride();
        const locked = isLockdownError(err);
        const message = toggleFailureMessage(err);
        setLockdown(locked);
        setError(message);
        pushToast({
          tone: "danger",
          title: locked ? "Read-only lockdown is on" : "Sync setting rejected",
          detail: message,
        });
      } finally {
        setBusyId("");
      }
    },
    [memoryWorkspace, pushToast, refreshAll],
  );

  const submitDraft = useCallback(async () => {
    if (!memoryWorkspace) return;
    const title = draftTitle.trim();
    if (!title) {
      setError("A memory needs a title.");
      return;
    }
    setBusyId("create");
    try {
      await createMemory({
        workspace: memoryWorkspace,
        kind: draftKind,
        title,
        body: draftBody,
        tags: draftTags
          .split(",")
          .map((t) => t.trim())
          .filter(Boolean),
        pinned: draftPinned,
      });
      setDraftTitle("");
      setDraftBody("");
      setDraftTags("");
      setDraftPinned(false);
      setFormOpen(false);
      setError("");
      pushToast({ tone: "success", title: "Memory saved", detail: title });
      refreshAll();
    } catch (err) {
      const message = memoryErrorMessage(err);
      setError(message);
      pushToast({ tone: "danger", title: "Memory save failed", detail: message });
    } finally {
      setBusyId("");
    }
  }, [memoryWorkspace, draftKind, draftTitle, draftBody, draftTags, draftPinned, pushToast, refreshAll]);

  const removeMemory = useCallback(
    async (memory: MemoryRecord) => {
      setBusyId(memory.id);
      try {
        await deleteMemory(memory.id);
        pushToast({ tone: "info", title: "Memory deleted", detail: memory.title });
        refreshAll();
      } catch (err) {
        const message = memoryErrorMessage(err);
        setError(message);
        pushToast({ tone: "danger", title: "Memory delete failed", detail: message });
      } finally {
        setBusyId("");
      }
    },
    [pushToast, refreshAll],
  );

  const togglePin = useCallback(
    async (memory: MemoryRecord) => {
      setBusyId(memory.id);
      try {
        await updateMemory(memory.id, { pinned: !memory.pinned });
        refreshAll();
      } catch (err) {
        const message = memoryErrorMessage(err);
        setError(message);
        pushToast({ tone: "danger", title: "Memory update failed", detail: message });
      } finally {
        setBusyId("");
      }
    },
    [pushToast, refreshAll],
  );

  const grouped = useMemo(
    () =>
      KIND_ORDER.map((kind) => ({
        kind,
        items: memories.filter((memory) => memory.kind === kind),
      })).filter((group) => group.items.length > 0),
    [memories],
  );

  if (!open) return null;

  const state = status?.state ?? "uninitialized";
  const lockedNow = lockdown || state === "locked";
  const shownState = lockedNow ? "locked" : state;
  const autoSync = configOverride.auto_sync_enabled ?? status?.auto_sync_enabled ?? false;
  const agentsDigest = configOverride.agents_md_enabled ?? status?.agents_md_enabled ?? false;
  const pending = pendingHint(status);

  return (
    <aside
      className="absolute top-12 right-3 z-30 w-[30rem] max-w-[calc(100%-1.5rem)] max-h-[calc(100%-4rem)] flex flex-col rounded-lg border border-border-strong bg-panel/95 backdrop-blur shadow-2xl text-xs"
      aria-label="Workspace memory inspector"
    >
      <div className="flex items-start justify-between gap-2 px-3 py-2 border-b border-border">
        <div className="min-w-0">
          <div className="flex items-center gap-1.5">
            <span className="font-semibold text-foreground">Workspace Memory</span>
            <span className={`${syncStateTone(shownState)} px-1.5 py-0 text-[9px]`}>
              {syncStateLabel(shownState)}
            </span>
          </div>
          <div className="text-[10px] text-muted metric-num truncate" title={memoryWorkspace ?? ""}>
            {memoryWorkspace ?? (resolvingPath ? "resolving workspace…" : "no workspace")} ·{" "}
            {total} memor{total === 1 ? "y" : "ies"}
          </div>
        </div>
        <button
          type="button"
          onClick={closeMemoryDrawer}
          className="btn px-1.5 py-0.5 text-[10px] text-muted hover:text-foreground"
          aria-label="Close memory inspector"
          title="Close (Esc)"
        >
          ×
        </button>
      </div>

      <form
        className="flex items-center gap-1 px-3 py-1.5 border-b border-border"
        onSubmit={(e) => {
          e.preventDefault();
          applyPath();
        }}
      >
        <input
          type="text"
          value={draftPath}
          onChange={(e) => setDraftPath(e.target.value)}
          placeholder="/path/to/workspace"
          aria-label="Workspace root for repo memory"
          className="flex-1 min-w-0 rounded border border-border bg-recessed px-2 py-0.5 text-[10px] text-foreground"
        />
        <button
          type="submit"
          className="btn px-2 py-0.5 text-[10px]"
          disabled={!draftPath.trim() || draftPath.trim() === (memoryWorkspace ?? "")}
        >
          Use
        </button>
      </form>

      <div className="px-3 py-2 border-b border-border space-y-1.5">
        <div className="flex items-center justify-between gap-2">
          <span className="text-[10px] text-muted metric-num truncate">
            {status
              ? `${syncStateLabel(shownState).toLowerCase()} ${relativeSyncTime(status.last_synced_at)} · ${status.pending_exports} pending`
              : "sync status unavailable"}
          </span>
          <div className="flex items-center gap-1 shrink-0">
            <button
              type="button"
              onClick={() => void runSync()}
              disabled={!memoryWorkspace || syncing || lockedNow}
              title={
                lockedNow
                  ? "Refused while the read-only MCP lockdown is engaged"
                  : "Export and import workspace memory"
              }
              className="btn btn-primary px-2 py-0.5 text-[10px]"
            >
              {syncing ? "Syncing…" : "Sync Now"}
            </button>
            <button
              type="button"
              onClick={refreshAll}
              className="btn px-1.5 py-0.5 text-[10px] text-muted hover:text-foreground"
              title="Refresh status and list"
              aria-label="Refresh memory status"
            >
              ⟳
            </button>
          </div>
        </div>
        <div className="flex items-center gap-1.5">
          <TactileSwitch
            pressed={autoSync}
            onClick={() => void patchConfig({ auto_sync_enabled: !autoSync })}
            disabled={!memoryWorkspace || busyId === "config" || lockedNow}
            label="Auto-Sync"
            title="Export workspace memories to .temu-borg/memory.md after each change"
          />
          <TactileSwitch
            pressed={agentsDigest}
            onClick={() => void patchConfig({ agents_md_enabled: !agentsDigest })}
            disabled={!memoryWorkspace || busyId === "config" || lockedNow}
            label="Update AGENTS.md"
            title="Keep the bounded digest block in AGENTS.md current"
          />
        </div>
      </div>

      {pending && !lockedNow && (
        <p className="mx-3 mt-2 text-[10px] text-warning">{pending}</p>
      )}

      {lockedNow && (
        <div className="mx-3 mt-2 rounded border border-border-strong bg-recessed px-2 py-1.5 text-[10px] text-muted" role="status">
          <div className="font-semibold text-foreground">Read-only lockdown is on</div>
          <div className="mt-0.5">
            Sync and the two toggles are refused until the operator disarms the lockdown.
          </div>
        </div>
      )}

      {outcome && outcome.tone !== "ok" && (
        <div
          className="mx-3 mt-2 rounded border border-warning/50 bg-warning/10 px-2 py-1 text-[10px] text-warning"
          role="status"
        >
          {outcome.message}
        </div>
      )}

      {status && status.conflict_count > 0 && memoryWorkspace && (
        <div className="mx-3 mt-2 rounded border border-warning/50 bg-warning/10 px-2 py-1.5 text-[10px] text-warning">
          <div className="font-semibold">
            {status.conflict_count} conflict{status.conflict_count === 1 ? "" : "s"} kept; the
            database version stays active
          </div>
          <div className="mt-0.5 break-all text-muted" title={conflictPath(memoryWorkspace)}>
            {conflictPath(memoryWorkspace)}
          </div>
        </div>
      )}

      {error && (
        <p className="mx-3 mt-2 rounded border border-destructive/40 bg-destructive/10 px-2 py-1 text-[10px] text-destructive break-words">
          {error}
        </p>
      )}

      <div className="flex items-center gap-1 px-3 py-2">
        <input
          type="search"
          value={query}
          onChange={(e) => setQuery(e.target.value)}
          placeholder="Search memories…"
          aria-label="Search workspace memories"
          className="flex-1 min-w-0 rounded border border-border bg-recessed px-2 py-0.5 text-[10px] text-foreground"
        />
        <button
          type="button"
          onClick={() => setFormOpen((v) => !v)}
          className="btn px-2 py-0.5 text-[10px]"
          disabled={!memoryWorkspace}
        >
          {formOpen ? "Cancel" : "+ New"}
        </button>
      </div>

      {formOpen && (
        <div className="mx-3 mb-2 rounded border border-border bg-recessed/60 px-2 py-1.5 space-y-1">
          <div className="flex items-center gap-1">
            <select
              value={draftKind}
              onChange={(e) => setDraftKind(e.target.value as MemoryKind)}
              aria-label="Memory kind"
              className="rounded border border-border bg-panel px-1 py-0.5 text-[10px] text-foreground"
            >
              {KIND_ORDER.map((kind) => (
                <option key={kind} value={kind}>
                  {KIND_LABEL[kind]}
                </option>
              ))}
            </select>
            <input
              type="text"
              value={draftTitle}
              onChange={(e) => setDraftTitle(e.target.value)}
              placeholder="Title"
              aria-label="Memory title"
              className="flex-1 min-w-0 rounded border border-border bg-panel px-2 py-0.5 text-[10px] text-foreground"
            />
          </div>
          <textarea
            value={draftBody}
            onChange={(e) => setDraftBody(e.target.value)}
            placeholder="Body (Markdown)"
            aria-label="Memory body"
            rows={3}
            className="w-full rounded border border-border bg-panel px-2 py-1 text-[10px] text-foreground"
          />
          <div className="flex items-center gap-1">
            <input
              type="text"
              value={draftTags}
              onChange={(e) => setDraftTags(e.target.value)}
              placeholder="tags, comma, separated"
              aria-label="Memory tags"
              className="flex-1 min-w-0 rounded border border-border bg-panel px-2 py-0.5 text-[10px] text-foreground"
            />
            <TactileSwitch
              pressed={draftPinned}
              onClick={() => setDraftPinned((v) => !v)}
              label="Pin"
            />
            <button
              type="button"
              onClick={() => void submitDraft()}
              disabled={busyId === "create" || !draftTitle.trim()}
              className="btn btn-primary px-2 py-0.5 text-[10px]"
            >
              Save
            </button>
          </div>
        </div>
      )}

      <div className="flex-1 min-h-0 overflow-y-auto px-2 pb-2">
        {loading && <p className="px-1 py-2 text-[10px] text-muted">Loading memories…</p>}
        {!loading && grouped.length === 0 && (
          <p className="px-1 py-2 text-[10px] text-muted">
            {query.trim()
              ? "No memory matches this search."
              : "No workspace memories yet. Save one here or create one over MCP."}
          </p>
        )}
        {!loading &&
          grouped.map((group) => (
            <section key={group.kind} className="mt-1">
              <h3 className="px-1 py-1 text-[9px] uppercase tracking-wider text-muted">
                {KIND_LABEL[group.kind]} · {group.items.length}
              </h3>
              <ul className="space-y-1">
                {group.items.map((memory) => (
                  <li
                    key={memory.id}
                    className="rounded border border-border/60 bg-recessed/50 px-2 py-1.5"
                  >
                    <div className="flex items-start justify-between gap-2">
                      <span className="text-[11px] text-foreground truncate" title={memory.title}>
                        {memory.pinned ? "★ " : ""}
                        {memory.title}
                      </span>
                      <div className="flex items-center gap-1 shrink-0">
                        <button
                          type="button"
                          onClick={() => void togglePin(memory)}
                          disabled={busyId === memory.id}
                          className={`btn px-1 py-0 text-[9px] ${memory.pinned ? "text-accent" : "text-muted"}`}
                          aria-pressed={memory.pinned}
                          title={memory.pinned ? "Unpin" : "Pin to the AGENTS.md digest"}
                        >
                          {memory.pinned ? "Pinned" : "Pin"}
                        </button>
                        <button
                          type="button"
                          onClick={() => void removeMemory(memory)}
                          disabled={busyId === memory.id}
                          className="btn px-1 py-0 text-[10px] text-muted hover:text-destructive"
                          aria-label={`Delete memory ${memory.title}`}
                          title="Delete memory"
                        >
                          ×
                        </button>
                      </div>
                    </div>
                    {memory.tags.length > 0 && (
                      <div className="mt-0.5 flex flex-wrap gap-1">
                        {memory.tags.map((tag) => (
                          <span key={tag} className="pill px-1 py-0 text-[9px]">
                            {tag}
                          </span>
                        ))}
                      </div>
                    )}
                    <details className="mt-1">
                      <summary className="cursor-pointer text-[10px] text-muted">
                        Body · {memory.sync_source} · {relativeSyncTime(memory.updated_at)}
                      </summary>
                      <pre className="mt-1 whitespace-pre-wrap break-words text-[10px] text-foreground/90">
                        {memory.body}
                      </pre>
                    </details>
                  </li>
                ))}
              </ul>
            </section>
          ))}
      </div>

      <div className="px-3 py-1.5 border-t border-border text-[10px] text-muted space-y-0.5">
        <div className="truncate" title={status?.ledger_path ?? undefined}>
          ledger · {status?.ledger_path ?? "—"}
        </div>
        <div className="flex items-center justify-between gap-2">
          <span className="truncate" title={status?.agents_md_path ?? undefined}>
            digest · {status?.agents_md_path ?? "—"}
          </span>
          <span>Esc closes</span>
        </div>
      </div>
    </aside>
  );
}
