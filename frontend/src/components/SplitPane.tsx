// Resizable split pane. Persists sizes in localStorage under `key`.
import { useCallback, useEffect, useRef, useState } from "react";

type Direction = "horizontal" | "vertical";

interface SplitPaneProps {
  key: string;
  direction?: Direction;
  defaultSize: number;
  min: number;
  max: number;
  children: (size: number, setSize: (v: number) => void, ref: React.RefObject<HTMLDivElement>) => JSX.Element;
}

export function SplitPane({
  key: storageKey,
  direction = "vertical",
  defaultSize,
  min,
  max,
  children,
}: SplitPaneProps) {
  const [size, setSizeState] = useState(() => {
    try {
      const v = localStorage.getItem(storageKey);
      if (v) {
        const parsed = Number(v);
        if (Number.isFinite(parsed)) return Math.max(min, Math.min(max, parsed));
      }
    } catch {
      // ignore storage errors
    }
    return defaultSize;
  });
  const ref = useRef<HTMLDivElement>(null);
  const dragging = useRef(false);

  const setSize = useCallback(
    (v: number) => {
      const next = Math.max(min, Math.min(max, v));
      setSizeState(next);
      try {
        localStorage.setItem(storageKey, String(next));
      } catch {}
    },
    [min, max, storageKey],
  );

  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    const onMove = (event: MouseEvent) => {
      if (!dragging.current) return;
      const rect = el.getBoundingClientRect();
      const next = direction === "vertical" ? event.clientY - rect.top : event.clientX - rect.left;
      setSize(next);
    };
    const onUp = () => {
      dragging.current = false;
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
      document.body.style.cursor = "";
    };
    const onDown = () => {
      dragging.current = true;
      window.addEventListener("mousemove", onMove);
      window.addEventListener("mouseup", onUp);
      document.body.style.cursor = direction === "vertical" ? "ns-resize" : "ew-resize";
    };
    const onLeave = () => {
      if (dragging.current) onUp();
    };
    el.addEventListener("mousedown", onDown);
    el.addEventListener("mouseup", onUp);
    el.addEventListener("mouseleave", onLeave);
    window.addEventListener("blur", onUp);
    return () => {
      el.removeEventListener("mousedown", onDown);
      el.removeEventListener("mouseup", onUp);
      el.removeEventListener("mouseleave", onLeave);
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
      window.removeEventListener("blur", onUp);
      document.body.style.cursor = "";
    };
  }, [direction, setSize]);

  return (
    <div className="ide-split" ref={ref} style={{ flexDirection: direction === "vertical" ? "column" : "row" }}>
      {children(size, setSize, ref)}
    </div>
  );
}
