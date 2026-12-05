import { useEffect, useMemo, useRef, useState } from "react";
import { fsFiles, type FsIndexedFile } from "../lib/api";
import { useCommandPalette, useWorkspace } from "../lib/store";

function matchIndexes(path: string, query: string): number[] | null {
  const needle = query.trim().toLowerCase();
  if (!needle) return [];
  const hay = path.toLowerCase();
  const direct = hay.indexOf(needle);
  if (direct !== -1) return Array.from({ length: needle.length }, (_, index) => direct + index);
  const marks: number[] = [];
  let qi = 0;
  for (let i = 0; i < hay.length && qi < needle.length; i += 1) {
    if (hay[i] === needle[qi]) {
      marks.push(i);
      qi += 1;
    }
  }
  return qi === needle.length ? marks : null;
}

function HighlightedPath({ path, marks }: { path: string; marks: number[] }) {
  const marked = new Set(marks);
  return (
    <span className="truncate font-mono">
      {Array.from(path).map((char, index) =>
        marked.has(index) ? (
          <mark key={`${index}-${char}`} className="bg-transparent text-accent font-semibold">
            {char}
          </mark>
        ) : (
          <span key={`${index}-${char}`}>{char}</span>
        ),
      )}
    </span>
  );
}

export function QuickOpen() {
  const { openFile } = useWorkspace();
  const { commandPaletteOpen } = useCommandPalette();
  const paletteRef = useRef(commandPaletteOpen);
  paletteRef.current = commandPaletteOpen;
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const [files, setFiles] = useState<FsIndexedFile[]>([]);
  const [active, setActive] = useState(0);
  const [error, setError] = useState("");
  const inputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (paletteRef.current) return;
      const key = event.key.toLowerCase();
      if ((event.ctrlKey || event.metaKey) && !event.shiftKey && !event.altKey && key === "p") {
        event.preventDefault();
        setOpen(true);
        setQuery("");
        setActive(0);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  useEffect(() => {
    if (!open) return;
    let cancelled = false;
    void fsFiles(false)
      .then((body) => {
        if (!cancelled) {
          setFiles(body.files.filter((file) => !file.ignored));
          setError("");
        }
      })
      .catch((err: unknown) => {
        if (!cancelled) setError(err instanceof Error ? err.message : String(err));
      });
    const focus = window.setTimeout(() => inputRef.current?.focus(), 0);
    return () => {
      cancelled = true;
      window.clearTimeout(focus);
    };
  }, [open]);

  const results = useMemo(() => {
    const scored = files
      .map((file) => {
        const marks = matchIndexes(file.path, query);
        if (!marks) return null;
        const base = file.path.split("/").pop() || file.path;
        const bonus = base.toLowerCase().startsWith(query.trim().toLowerCase()) ? 1000 : marks.length * 10;
        return { file, marks, score: bonus - file.path.length };
      })
      .filter((item): item is { file: FsIndexedFile; marks: number[]; score: number } => item !== null);
    scored.sort((a, b) => b.score - a.score || a.file.path.localeCompare(b.file.path));
    return scored.slice(0, 50);
  }, [files, query]);

  useEffect(() => {
    setActive(0);
  }, [query]);

  const choose = (index: number) => {
    const hit = results[index];
    if (!hit) return;
    openFile(hit.file.path);
    setOpen(false);
  };

  if (!open) return null;

  return (
    <div className="fixed inset-0 z-50 flex items-start justify-center bg-black/50 pt-[12vh]" onMouseDown={() => setOpen(false)}>
      <div
        className="w-[min(40rem,92vw)] rounded-md border border-border bg-panel shadow-xl"
        onMouseDown={(event) => event.stopPropagation()}
      >
        <input
          ref={inputRef}
          value={query}
          onChange={(event) => setQuery(event.target.value)}
          onKeyDown={(event) => {
            if (event.key === "Escape") {
              event.preventDefault();
              setOpen(false);
            } else if (event.key === "ArrowDown") {
              event.preventDefault();
              setActive((current) => Math.min(current + 1, Math.max(results.length - 1, 0)));
            } else if (event.key === "ArrowUp") {
              event.preventDefault();
              setActive((current) => Math.max(current - 1, 0));
            } else if (event.key === "Enter") {
              event.preventDefault();
              choose(active);
            }
          }}
          placeholder="Quick Open — type a file name"
          className="field w-full rounded-t-md border-0 border-b border-border px-3 py-2 text-sm"
          aria-label="Quick open"
        />
        <div className="max-h-80 overflow-y-auto py-1">
          {error && <div className="px-3 py-2 text-xs text-destructive">{error}</div>}
          {!error && results.length === 0 && (
            <div className="px-3 py-3 text-xs text-muted">No matching files</div>
          )}
          {results.map((item, index) => (
            <button
              key={item.file.path}
              type="button"
              onMouseEnter={() => setActive(index)}
              onClick={() => choose(index)}
              className={`flex w-full items-center px-3 py-1.5 text-left text-xs ${
                index === active ? "bg-elevated text-foreground" : "text-muted hover:bg-elevated/60"
              }`}
            >
              <HighlightedPath path={item.file.path} marks={item.marks} />
            </button>
          ))}
        </div>
      </div>
    </div>
  );
}
