import { isValidElement, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";
import hljs from "highlight.js/lib/core";
import bash from "highlight.js/lib/languages/bash";
import css from "highlight.js/lib/languages/css";
import go from "highlight.js/lib/languages/go";
import javascript from "highlight.js/lib/languages/javascript";
import json from "highlight.js/lib/languages/json";
import markdown from "highlight.js/lib/languages/markdown";
import python from "highlight.js/lib/languages/python";
import rust from "highlight.js/lib/languages/rust";
import sql from "highlight.js/lib/languages/sql";
import typescript from "highlight.js/lib/languages/typescript";
import xml from "highlight.js/lib/languages/xml";
import yaml from "highlight.js/lib/languages/yaml";

// Register only the languages the console actually renders. The full bundle
// is ~950 kB; this set is a fraction of it, and unknown languages stay plain.
for (const [name, language] of Object.entries({
  bash,
  css,
  go,
  javascript,
  json,
  markdown,
  python,
  rust,
  sql,
  typescript,
  xml,
  yaml,
})) {
  hljs.registerLanguage(name, language);
}
hljs.registerAliases(["sh", "shell", "zsh"], { languageName: "bash" });
hljs.registerAliases(["js", "jsx"], { languageName: "javascript" });
hljs.registerAliases(["ts", "tsx"], { languageName: "typescript" });
hljs.registerAliases(["py"], { languageName: "python" });
hljs.registerAliases(["html", "htm", "svg"], { languageName: "xml" });
hljs.registerAliases(["yml"], { languageName: "yaml" });
hljs.registerAliases(["md"], { languageName: "markdown" });
import { parseThinking } from "../lib/thinking";
import { useWorkspace } from "../lib/store";
import { ThinkingBlock } from "./ThinkingBlock";

interface MarkdownMessageProps {
  content: string;
  streaming?: boolean;
  thinkingDurationMs?: number;
  thinkingStartedAt?: number;
}

function extractText(node: ReactNode): string {
  if (typeof node === "string") return node;
  if (typeof node === "number") return String(node);
  if (Array.isArray(node)) return node.map(extractText).join("");
  if (isValidElement(node)) {
    const props = node.props as { children?: ReactNode };
    return extractText(props.children);
  }
  return "";
}

async function copyTextToClipboard(text: string): Promise<boolean> {
  if (typeof navigator !== "undefined" && navigator.clipboard?.writeText) {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch {
      // Fall through to execCommand fallback
    }
  }
  try {
    const el = document.createElement("textarea");
    el.value = text;
    el.setAttribute("readonly", "");
    el.style.position = "fixed";
    el.style.opacity = "0";
    document.body.appendChild(el);
    el.select();
    const ok = document.execCommand("copy");
    document.body.removeChild(el);
    return ok;
  } catch {
    return false;
  }
}

interface CodeBlockProps {
  code: string;
  languageHint?: string;
}

function CodeBlock({ code, languageHint }: CodeBlockProps) {
  const { insertAtCursor, activeFile } = useWorkspace();
  const [copyState, setCopyState] = useState<"idle" | "copied" | "error">("idle");
  const [insertFeedback, setInsertFeedback] = useState<{ ok: boolean; message: string } | null>(null);
  const timerRef = useRef<number | null>(null);
  const insertTimerRef = useRef<number | null>(null);

  useEffect(() => {
    return () => {
      if (timerRef.current !== null) window.clearTimeout(timerRef.current);
      if (insertTimerRef.current !== null) window.clearTimeout(insertTimerRef.current);
    };
  }, []);

  const highlighted = useMemo(() => {
    const cleanHint = languageHint?.trim().toLowerCase() || "";
    try {
      if (cleanHint) {
        if (hljs.getLanguage(cleanHint)) {
          const res = hljs.highlight(code, { language: cleanHint, ignoreIllegals: true });
          return { html: res.value, language: cleanHint };
        }
        // A language we did not register stays plain text, never guessed.
        return { html: null, language: cleanHint };
      }
      if (code.trim().length > 0) {
        const auto = hljs.highlightAuto(code);
        return {
          html: auto.value,
          language: auto.language || "text",
        };
      }
    } catch {
      // Fall back to unhighlighted plain text
    }
    return { html: null, language: cleanHint || "text" };
  }, [code, languageHint]);

  const handleCopy = async () => {
    const ok = await copyTextToClipboard(code);
    setCopyState(ok ? "copied" : "error");
    if (timerRef.current !== null) window.clearTimeout(timerRef.current);
    timerRef.current = window.setTimeout(() => setCopyState("idle"), 1800);
  };

  const handleInsert = () => {
    const res = insertAtCursor(code);
    if (res.ok) {
      const name = res.filePath ? res.filePath.split("/").pop() || res.filePath : "editor";
      setInsertFeedback({ ok: true, message: `Inserted into ${name}` });
    } else {
      setInsertFeedback({ ok: false, message: res.error || "Insert failed" });
    }
    if (insertTimerRef.current !== null) window.clearTimeout(insertTimerRef.current);
    insertTimerRef.current = window.setTimeout(() => setInsertFeedback(null), 2400);
  };

  return (
    <div className="my-2 rounded-md border border-border bg-[#0c0c0f] overflow-hidden">
      <div className="flex flex-wrap items-center gap-1.5 px-2.5 py-1 border-b border-border bg-raised/80 text-[10px]">
        <span className="uppercase tracking-wider font-mono text-muted">{highlighted.language}</span>
        {insertFeedback && (
          <span
            className={`ml-1 truncate max-w-[14rem] ${insertFeedback.ok ? "text-emerald-400" : "text-red-400"}`}
            title={insertFeedback.message}
          >
            {insertFeedback.message}
          </span>
        )}
        <div className="ml-auto flex items-center gap-1">
          <button
            type="button"
            onClick={handleInsert}
            className="btn px-1.5 py-0.5 text-[10px] text-foreground hover:border-accent"
            title={activeFile ? `Insert at cursor in ${activeFile.name}` : "Open a file in the editor to insert"}
          >
            Insert at Cursor
          </button>
          <button
            type="button"
            onClick={() => void handleCopy()}
            className="btn px-1.5 py-0.5 text-[10px] text-muted hover:text-foreground"
            title="Copy code to clipboard"
          >
            {copyState === "copied" ? "Copied" : copyState === "error" ? "Copy failed" : "Copy"}
          </button>
        </div>
      </div>
      <pre className="p-2.5 overflow-x-auto text-[11px] leading-relaxed font-mono m-0">
        {highlighted.html !== null ? (
          <code
            className={`hljs language-${highlighted.language}`}
            dangerouslySetInnerHTML={{ __html: highlighted.html }}
          />
        ) : (
          <code className="hljs">{code}</code>
        )}
      </pre>
    </div>
  );
}

export function MarkdownMessage({
  content,
  streaming = false,
  thinkingDurationMs,
  thinkingStartedAt,
}: MarkdownMessageProps) {
  const parsed = useMemo(() => parseThinking(content), [content]);

  return (
    <div className="space-y-1.5">
      {parsed.segments.map((seg, idx) => {
        if (seg.type === "think") {
          return (
            <ThinkingBlock
              key={`think-${idx}`}
              content={seg.content}
              closed={seg.closed}
              streaming={streaming}
              durationMs={thinkingDurationMs}
              startedAt={thinkingStartedAt}
            />
          );
        }
        const trimmed = seg.content;
        if (!trimmed.trim()) return null;
        return (
          <div key={`md-${idx}`} className="md-prose">
            <ReactMarkdown
              remarkPlugins={[remarkGfm]}
              components={{
                pre({ children }) {
                  if (isValidElement(children)) {
                    const childProps = children.props as { className?: string; children?: ReactNode };
                    const match = /language-([^\s]+)/.exec(childProps.className || "");
                    const rawCode = extractText(childProps.children).replace(/\n$/, "");
                    return <CodeBlock code={rawCode} languageHint={match?.[1]} />;
                  }
                  const rawCode = extractText(children).replace(/\n$/, "");
                  return <CodeBlock code={rawCode} />;
                },
                code({ className, children, ...props }) {
                  return (
                    <code className={className ? `${className} md-inline-code` : "md-inline-code"} {...props}>
                      {children}
                    </code>
                  );
                },
                a({ href, children, ...props }) {
                  return (
                    <a href={href} target="_blank" rel="noopener noreferrer" {...props}>
                      {children}
                    </a>
                  );
                },
              }}
            >
              {trimmed}
            </ReactMarkdown>
          </div>
        );
      })}
    </div>
  );
}
