// Center-panel chat transcript. The right dock owns the composer and the run;
// this view only mirrors the same conversation and run state.
import { useEffect, useRef } from "react";
import { useWorkspace } from "../lib/store";
import { useChatRuntime } from "../lib/chatRuntime";
import { useDiagnostics, selectDiagnosis } from "../lib/diagnostics";
import { MarkdownMessage } from "./MarkdownMessage";
import { ToolCard } from "./ToolCard";
import { TelemetryFooter } from "./TelemetryFooter";

export function ChatOutput() {
  const { setCenterTab, openTrace, setAssistantVisible, openFile } = useWorkspace();
  const chat = useChatRuntime();
  const diagnostics = useDiagnostics();
  const scroller = useRef<HTMLDivElement | null>(null);
  const stick = useRef(true);

  useEffect(() => {
    const el = scroller.current;
    if (!el || !stick.current) return;
    el.scrollTop = el.scrollHeight;
  }, [chat.messages.length, chat.output, chat.busy]);

  const openTriage = (runId: string) => {
    selectDiagnosis(runId);
    setCenterTab({ kind: "triage" });
  };

  return (
    <section className="flex flex-col h-full min-h-0 bg-canvas" aria-label="Chat Output">
      <div className="flex items-center gap-2 px-3 py-2 border-b border-border bg-raised/60 shrink-0">
        <span className="text-xs font-semibold text-foreground truncate">
          {chat.conversationTitle || "Chat"}
        </span>
        {chat.busy && (
          <span className="pill px-1.5 py-0 text-[10px] border-accent/50 text-accent" aria-live="polite">
            streaming
          </span>
        )}
        <span className="ml-auto text-[10px] text-muted">
          {chat.messages.length} message{chat.messages.length === 1 ? "" : "s"}
        </span>
        <button
          type="button"
          onClick={() => setAssistantVisible(true)}
          className="btn px-2 py-0.5 text-[10px] text-muted hover:text-foreground"
          title="Show the conversation picker and composer"
        >
          Composer
        </button>
      </div>

      <div
        ref={scroller}
        onScroll={() => {
          const el = scroller.current;
          if (!el) return;
          stick.current = el.scrollHeight - el.scrollTop - el.clientHeight < 48;
        }}
        className="flex-1 min-h-0 overflow-y-auto px-4 py-4 space-y-3"
      >
        {chat.messages.length === 0 && !chat.output && !chat.busy && (
          <div className="max-w-lg mx-auto mt-10 text-center space-y-2">
            <h2 className="text-sm font-semibold text-foreground">No messages in this conversation</h2>
            <p className="text-xs text-muted">
              Ask in the composer, or select a node and choose Diagnose this node.
            </p>
          </div>
        )}

        {chat.messages.map((message, index) => {
          const isUser = message.role === "user";
          return (
            <article
              key={`${message.role}-${index}`}
              className={`rounded-md border px-3 py-2 ${
                message.isCompactionSummary
                  ? "border-accent/40 bg-accent/5"
                  : isUser
                    ? "border-border bg-raised/50 ml-6"
                    : "border-border/70 bg-panel/60"
              }`}
            >
              <div className="text-[10px] uppercase tracking-wide text-muted mb-1">
                {message.isCompactionSummary ? "compacted history" : message.role}
              </div>
              {isUser && message.attachments && message.attachments.length > 0 && (
                <div className="flex flex-wrap gap-1 mb-1.5">
                  {message.attachments.map((att, attIdx) => (
                    <button
                      key={`${att.kind}-${att.label}-${attIdx}`}
                      type="button"
                      onClick={() => {
                        if (att.path) openFile(att.path);
                      }}
                      disabled={!att.path}
                      className="pill px-1.5 py-0.5 text-[10px] inline-flex items-center gap-1"
                      title={att.error || att.path || att.label}
                    >
                      <span className="text-accent">@{att.kind}</span>
                      <span className="truncate max-w-[12rem]">{att.label}</span>
                      {att.dirty && <span className="text-accent">●</span>}
                    </button>
                  ))}
                </div>
              )}
              {isUser ? (
                <div className="text-xs whitespace-pre-wrap break-words leading-relaxed">{message.content}</div>
              ) : (
                <>
                  {message.toolCards && message.toolCards.length > 0 && (
                    <div className="mb-2 space-y-1.5">
                      {message.toolCards.map((card) => (
                        <ToolCard key={card.id} item={card} />
                      ))}
                    </div>
                  )}
                  <MarkdownMessage content={message.content} thinkingDurationMs={message.thinkingDurationMs} />
                  <TelemetryFooter telemetry={message.telemetry} />
                  <div className="flex flex-wrap items-center gap-2 mt-2">
                    {message.diagnosisRunId && (
                      <button
                        type="button"
                        onClick={() => openTriage(message.diagnosisRunId as string)}
                        className="btn px-2 py-0.5 text-[11px] border-accent/50 text-accent"
                      >
                        Open Triage
                      </button>
                    )}
                    {message.telemetry?.traceId && (
                      <button
                        type="button"
                        onClick={() => {
                          const id = message.telemetry?.traceId;
                          if (id) openTrace(id);
                        }}
                        className="btn px-2 py-0.5 text-[11px] text-muted hover:text-accent"
                      >
                        Open trace
                      </button>
                    )}
                  </div>
                </>
              )}
              {message.images?.map((src) => (
                <img key={src.slice(0, 64)} src={src} alt="generated" className="mt-2 h-40 w-40 bg-white p-2 rounded" />
              ))}
            </article>
          );
        })}

        {(chat.output || chat.busy || chat.toolCards.length > 0) && (
          <article className="rounded-md border border-accent/40 bg-panel/70 px-3 py-2" aria-live="polite">
            <div className="text-[10px] uppercase tracking-wide text-accent mb-1">
              assistant{chat.busy ? " · streaming" : ""}
            </div>
            {chat.toolCards.length > 0 && (
              <div className="mb-2 space-y-1.5">
                {chat.toolCards.map((card) => (
                  <ToolCard key={card.id} item={card} />
                ))}
              </div>
            )}
            {chat.output ? (
              <MarkdownMessage content={chat.output} streaming={chat.busy} />
            ) : (
              <div className="text-xs text-muted">Waiting for the first token…</div>
            )}
            {chat.timeline.length > 0 && (
              <ol className="mt-2 space-y-0.5 text-[10px] text-muted">
                {chat.timeline.slice(-6).map((step) => (
                  <li key={step.id} className="truncate">
                    {step.pending ? "…" : "✓"} {step.label}
                    {step.ms ? ` · ${Math.round(step.ms)} ms` : ""}
                  </li>
                ))}
              </ol>
            )}
          </article>
        )}

        {chat.error && (
          <div className="rounded border border-destructive/50 bg-destructive/10 px-3 py-2 text-xs text-destructive" role="alert">
            {chat.error}
          </div>
        )}

        {diagnostics.error && (
          <div className="rounded border border-amber-500/40 bg-amber-500/10 px-3 py-2 text-xs text-amber-300" role="alert">
            Diagnosis: {diagnostics.error}
          </div>
        )}
      </div>
    </section>
  );
}
