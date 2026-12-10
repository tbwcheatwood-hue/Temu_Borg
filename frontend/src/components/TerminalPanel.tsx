// Lazy entry point for the xterm terminal. The implementation (and the
// vendor-xterm chunk) loads only when this panel first renders.
import { Component, Suspense, lazy, type ReactNode } from "react";

const TerminalPanelImpl = lazy(() =>
  import("./TerminalPanelImpl").then((module) => ({ default: module.TerminalPanel })),
);

class TerminalBoundary extends Component<{ children: ReactNode }, { failed: boolean }> {
  state = { failed: false };

  static getDerivedStateFromError() {
    return { failed: true };
  }

  render() {
    if (this.state.failed) {
      return (
        <div className="lazy-panel lazy-panel-error">
          <span>The terminal failed to load.</span>
          <button type="button" className="btn px-2 py-0.5 text-[10px]" onClick={() => window.location.reload()}>
            Retry
          </button>
        </div>
      );
    }
    return this.props.children;
  }
}

export function TerminalPanel() {
  return (
    <TerminalBoundary>
      <Suspense
        fallback={
          <div className="lazy-panel" role="status" aria-live="polite">
            Loading terminal…
          </div>
        }
      >
        <TerminalPanelImpl />
      </Suspense>
    </TerminalBoundary>
  );
}
