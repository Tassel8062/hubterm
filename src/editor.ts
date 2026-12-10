// Code editor used for editing remote files (CodeMirror 6).
import { EditorView, basicSetup } from "codemirror";
import { Compartment, EditorState, Prec } from "@codemirror/state";
import { keymap } from "@codemirror/view";
import { LanguageDescription } from "@codemirror/language";
import { languages } from "@codemirror/language-data";
import { oneDark } from "@codemirror/theme-one-dark";

export interface CodeEditor {
  view: EditorView;
  getText(): string;
  focus(): void;
  destroy(): void;
  /** Marks the current text as saved (clears the dirty state). */
  markClean(): void;
  isDirty(): boolean;
}

export function createEditor(
  parent: HTMLElement,
  text: string,
  filename: string,
  hooks: { onSave: () => void; onDirtyChange: (dirty: boolean) => void },
): CodeEditor {
  const lang = new Compartment();
  let clean = text;
  let dirty = false;
  const theme = EditorView.theme({
    "&": { height: "100%", fontSize: "14px", backgroundColor: "#0b0e13" },
    ".cm-scroller": { fontFamily: '"Cascadia Mono", Consolas, monospace' },
    ".cm-gutters": { backgroundColor: "#0f1218", borderRight: "1px solid #262e3b" },
  });
  const view = new EditorView({
    parent,
    state: EditorState.create({
      doc: text,
      extensions: [
        Prec.highest(
          keymap.of([
            {
              key: "Mod-s",
              preventDefault: true,
              run: () => {
                hooks.onSave();
                return true;
              },
            },
          ]),
        ),
        basicSetup,
        oneDark,
        theme,
        lang.of([]),
        EditorView.updateListener.of((u) => {
          if (!u.docChanged) return;
          const now = u.state.doc.toString() !== clean;
          if (now !== dirty) {
            dirty = now;
            hooks.onDirtyChange(dirty);
          }
        }),
      ],
    }),
  });

  let destroyed = false;
  // Syntax highlighting by file name (nginx.conf, Dockerfile, *.yml, *.sh, …), loaded on demand.
  const desc = LanguageDescription.matchFilename(languages, filename) ?? guessByName(filename);
  if (desc) {
    desc
      .load()
      .then((support) => {
        if (!destroyed) view.dispatch({ effects: lang.reconfigure(support) });
      })
      .catch(() => {});
  }

  return {
    view,
    getText: () => view.state.doc.toString(),
    focus: () => view.focus(),
    destroy: () => {
      destroyed = true;
      view.destroy();
    },
    markClean: () => {
      clean = view.state.doc.toString();
      if (dirty) {
        dirty = false;
        hooks.onDirtyChange(false);
      }
    },
    isDirty: () => dirty,
  };
}

function guessByName(name: string): LanguageDescription | null {
  const lower = name.toLowerCase();
  const pick = (n: string) => languages.find((l) => l.name.toLowerCase() === n) ?? null;
  if (/^\.?(bashrc|bash_profile|profile|zshrc|env)$/.test(lower) || lower.endsWith(".env")) return pick("shell");
  if (lower.endsWith(".conf") || lower.endsWith(".cfg") || lower.endsWith(".ini")) return pick("properties files");
  if (lower === "crontab" || lower.endsWith(".service") || lower.endsWith(".timer")) return pick("properties files");
  return null;
}
