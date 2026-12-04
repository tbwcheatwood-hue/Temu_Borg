// Real code editor backed by CodeMirror 6. Syntax highlighting, line numbers,
// language modes, undo history, and keybindings all come from CodeMirror
// running in the browser; nothing is simulated.
import { useEffect, useRef } from "react";
import { EditorView, basicSetup } from "codemirror";
import { keymap } from "@codemirror/view";
import { Compartment, EditorState, type Extension } from "@codemirror/state";
import { oneDark } from "@codemirror/theme-one-dark";
import { javascript } from "@codemirror/lang-javascript";
import { json } from "@codemirror/lang-json";
import { python } from "@codemirror/lang-python";
import { useWorkspace } from "../lib/store";

function languageExtension(language: string): Extension {
  switch (language) {
    case "javascript":
    case "js":
      return javascript();
    case "jsx":
      return javascript({ jsx: true });
    case "typescript":
    case "ts":
      return javascript({ typescript: true });
    case "tsx":
      return javascript({ typescript: true, jsx: true });
    case "json":
      return json();
    case "python":
    case "py":
      return python();
    default:
      return [];
  }
}

interface CodeEditorProps {
  fileId?: string;
  filePath?: string;
  value: string;
  language: string;
  onChange: (value: string) => void;
  onSave?: () => void;
  readOnly?: boolean;
}

export function CodeEditor({
  fileId = "",
  filePath = "",
  value,
  language,
  onChange,
  onSave,
  readOnly = false,
}: CodeEditorProps) {
  const { registerEditorBridge, setEditorSelection } = useWorkspace();
  const ref = useRef<HTMLDivElement>(null);
  const viewRef = useRef<EditorView | null>(null);
  const onChangeRef = useRef(onChange);
  const onSaveRef = useRef(onSave);
  const filePathRef = useRef(filePath);
  const languageRef = useRef(language);
  const selectionTimerRef = useRef<number | null>(null);
  const langCompartment = useRef(new Compartment());
  const readOnlyCompartment = useRef(new Compartment());

  useEffect(() => {
    onChangeRef.current = onChange;
  }, [onChange]);

  useEffect(() => {
    onSaveRef.current = onSave;
  }, [onSave]);

  useEffect(() => {
    filePathRef.current = filePath;
  }, [filePath]);

  useEffect(() => {
    languageRef.current = language;
  }, [language]);

  const publishSelection = useRef((view: EditorView) => {
    const path = filePathRef.current;
    if (!path) return;
    const sel = view.state.selection.main;
    const doc = view.state.doc;
    const fromLine = doc.lineAt(sel.from);
    const toLine = doc.lineAt(sel.to);
    const headLine = doc.lineAt(sel.head);
    const hasSelection = sel.from !== sel.to;
    const text = hasSelection ? doc.sliceString(sel.from, sel.to) : "";
    setEditorSelection({
      filePath: path,
      fileName: path.split("/").pop() || path,
      language: languageRef.current,
      text,
      startLine: fromLine.number,
      endLine: toLine.number,
      cursorLine: headLine.number,
      cursorCol: sel.head - headLine.from + 1,
      hasSelection,
    });
  });

  useEffect(() => {
    if (!ref.current) return;
    const state = EditorState.create({
      doc: value,
      extensions: [
        basicSetup,
        oneDark,
        keymap.of([
          {
            key: "Mod-s",
            run: () => {
              onSaveRef.current?.();
              return true;
            },
          },
        ]),
        langCompartment.current.of(languageExtension(language)),
        readOnlyCompartment.current.of([
          EditorView.editable.of(!readOnly),
          EditorState.readOnly.of(readOnly),
        ]),
        EditorView.updateListener.of((update) => {
          if (update.docChanged) {
            onChangeRef.current(update.state.doc.toString());
          }
          if (update.selectionSet || update.docChanged) {
            if (selectionTimerRef.current !== null) {
              window.clearTimeout(selectionTimerRef.current);
            }
            const view = update.view;
            selectionTimerRef.current = window.setTimeout(() => {
              selectionTimerRef.current = null;
              publishSelection.current(view);
            }, 100);
          }
        }),
      ],
    });
    const view = new EditorView({ state, parent: ref.current });
    viewRef.current = view;
    publishSelection.current(view);
    return () => {
      if (selectionTimerRef.current !== null) {
        window.clearTimeout(selectionTimerRef.current);
        selectionTimerRef.current = null;
      }
      registerEditorBridge(null);
      setEditorSelection(null);
      view.destroy();
      viewRef.current = null;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    if (!fileId) {
      registerEditorBridge(null);
      return;
    }
    registerEditorBridge({
      fileId,
      filePath,
      insertAtCursor: (text: string) => {
        const view = viewRef.current;
        if (!view || view.state.readOnly) return false;
        const sel = view.state.selection.main;
        view.dispatch({
          changes: { from: sel.from, to: sel.to, insert: text },
          selection: { anchor: sel.from + text.length },
          scrollIntoView: true,
          userEvent: "input.insert",
        });
        view.focus();
        return true;
      },
    });
    return () => {
      registerEditorBridge(null);
    };
  }, [fileId, filePath, registerEditorBridge]);

  useEffect(() => {
    const view = viewRef.current;
    if (!view) return;
    view.dispatch({
      effects: langCompartment.current.reconfigure(languageExtension(language)),
    });
  }, [language]);

  useEffect(() => {
    const view = viewRef.current;
    if (!view) return;
    view.dispatch({
      effects: readOnlyCompartment.current.reconfigure([
        EditorView.editable.of(!readOnly),
        EditorState.readOnly.of(readOnly),
      ]),
    });
  }, [readOnly]);

  useEffect(() => {
    const view = viewRef.current;
    if (!view) return;
    if (view.state.doc.toString() !== value) {
      const anchor = Math.min(view.state.selection.main.anchor, value.length);
      view.dispatch({
        changes: { from: 0, to: view.state.doc.length, insert: value },
        selection: { anchor },
      });
    }
  }, [value]);

  return <div className="ide-editor-host" ref={ref} />;
}
