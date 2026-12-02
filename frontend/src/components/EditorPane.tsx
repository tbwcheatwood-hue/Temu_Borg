// Real code editor backed by CodeMirror 6. Syntax highlighting, line numbers,
// language modes, undo history, and keybindings all come from CodeMirror
// running in the browser; nothing is simulated.
import { useCallback, useEffect, useMemo, useRef } from "react";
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
  const onChangeRef = useRef(onChange);
  onChangeRef.current = onChange;

  // Extensions only change when language/readOnly change. onChange is read
  // through a ref so a new callback prop does not recreate the editor state
  // (which would destroy the cursor on every keystroke).
  const extensions = useMemo(() => {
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
          onChangeRef.current(update.state.doc.toString());
        }
      }),
      EditorView.editable.of(!readOnly),
      lang ? [lang] : [],
    ];
  }, [language, readOnly]);

  useEffect(() => {
    if (!ref.current) return;
    const view = new EditorView({
      state: EditorState.create({ doc: value, extensions }),
      parent: ref.current,
    });
    viewRef.current = view;
    return () => {
      view.destroy();
      viewRef.current = null;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // Recreate state only when extensions actually change (language/readOnly),
  // preserving the current document text.
  useEffect(() => {
    const view = viewRef.current;
    if (!view) return;
    view.setState(EditorState.create({ doc: view.state.doc.toString(), extensions }));
  }, [extensions]);

  // Update the doc from an external value change without touching cursor/selection.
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
