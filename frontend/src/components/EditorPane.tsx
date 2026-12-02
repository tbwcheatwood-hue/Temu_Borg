// Real code editor backed by CodeMirror 6. Syntax highlighting, line numbers,
// language modes, undo history, and keybindings all come from CodeMirror
// running in the browser; nothing is simulated.
import { useEffect, useRef, useCallback } from "react";
import { EditorView, basicSetup } from "codemirror";
import { keymap, lineNumbers, highlightActiveLineGutter } from "@codemirror/view";
import { EditorState } from "@codemirror/state";
import { defaultKeymap, history, historyKeymap } from "@codemirror/commands";
import { searchKeymap, highlightSelectionMatches } from "@codemirror/search";
import { indentOnInput, bracketMatching, foldGutter, foldKeymap } from "@codemirror/language";
import { oneDark } from "@codemirror/theme-one-dark";
import { javascript } from "@codemirror/lang-javascript";
import { json } from "@codemirror/lang-json";
import { python } from "@codemirror/lang-python";

const langByName: Record<string, unknown> = {
  javascript: javascript(),
  typescript: javascript(),
  js: javascript(),
  ts: javascript(),
  json: json(),
  python: python(),
};

interface CodeEditorProps {
  value: string;
  language: string;
  onChange: (value: string) => void;
  readOnly?: boolean;
}

export function CodeEditor({ value, language, onChange, readOnly = false }: CodeEditorProps) {
  const ref = useRef<HTMLDivElement>(null);
  const viewRef = useRef<EditorView | null>(null);

  const buildExtensions = useCallback(() => {
    const lang = langByName[language] || undefined;
    return [
      basicSetup,
      lineNumbers(),
      highlightActiveLineGutter(),
      highlightSelectionMatches(),
      keymap.of([...defaultKeymap, ...historyKeymap, ...searchKeymap, ...foldKeymap]),
      history(),
      indentOnInput(),
      bracketMatching(),
      foldGutter(),
      oneDark,
      EditorView.updateListener.of((update) => {
        if (update.docChanged) {
          onChange(update.state.doc.toString());
        }
      }),
      EditorView.editable.of(!readOnly),
      lang ? [lang] : [],
    ];
  }, [language, onChange, readOnly]);

  useEffect(() => {
    if (!ref.current) return;
    const view = new EditorView({ state: EditorState.create({ doc: value, extensions: buildExtensions() }), parent: ref.current });
    viewRef.current = view;
    return () => {
      view.destroy();
      viewRef.current = null;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    const view = viewRef.current;
    if (!view) return;
    view.setState(EditorState.create({ doc: value, extensions: buildExtensions() }));
  }, [value, buildExtensions]);

  useEffect(() => {
    const view = viewRef.current;
    if (!view) return;
    if (view.state.doc.toString() !== value) {
      view.dispatch({
        changes: { from: 0, to: view.state.doc.length, insert: value },
      });
    }
  }, [value]);

  return <div className="ide-editor-host" ref={ref} />;
}
