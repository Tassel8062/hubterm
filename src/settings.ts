// App settings: model, persistence (settings.json via the backend) and the Settings tab.
import { invoke } from "@tauri-apps/api/core";
import type { ITheme } from "@xterm/xterm";
import { renderAutoBackup } from "./autobackup";
import { el, field, inp, sel, toast } from "./ui";

export interface HighlightRule {
  text: string;
  color: string;
  regex: boolean;
}

export interface Settings {
  uiTheme: "dark" | "light";
  termTheme: string;
  fontFamily: string;
  fontSize: number;
  lineHeight: number;
  cursorStyle: "block" | "bar" | "underline";
  cursorBlink: boolean;
  scrollback: number;
  copyOnSelect: boolean;
  rightClickPaste: boolean;
  confirmCloseLive: boolean;
  defaultShell: string | null;
  highlightEnabled: boolean;
  highlightDefaults: boolean;
  highlightRules: HighlightRule[];
  autoSftp: boolean;
  /** How long passwords/passphrases that worked are kept in memory: "run" | "15m" | "never". */
  rememberSecrets: "run" | "15m" | "never";
  sftpShowHidden: boolean;
  downloadDir: string | null;
  /** Bumped when a default changes in a way existing settings files should pick up. */
  settingsVersion: number;
}

export const DEFAULTS: Settings = {
  uiTheme: "dark",
  termTheme: "hubterm",
  fontFamily: '"Cascadia Mono", Consolas, "Courier New", monospace',
  fontSize: 14,
  lineHeight: 1.0,
  cursorStyle: "block",
  cursorBlink: true,
  scrollback: 10000,
  copyOnSelect: true,
  rightClickPaste: true,
  confirmCloseLive: true,
  defaultShell: null,
  highlightEnabled: true,
  highlightDefaults: true,
  highlightRules: [],
  autoSftp: true,
  rememberSecrets: "run",
  sftpShowHidden: false,
  downloadDir: null,
  settingsVersion: 2,
};

const ansi = (a: string[]) => ({
  black: a[0], red: a[1], green: a[2], yellow: a[3], blue: a[4], magenta: a[5], cyan: a[6], white: a[7],
  brightBlack: a[8], brightRed: a[9], brightGreen: a[10], brightYellow: a[11], brightBlue: a[12], brightMagenta: a[13], brightCyan: a[14], brightWhite: a[15],
});

export const TERM_THEMES: Record<string, { label: string; theme: ITheme }> = {
  hubterm: { label: "HubTerm Dark", theme: { background: "#0b0e13", foreground: "#d6dde8", cursor: "#5eead4", selectionBackground: "#2a4a52" } },
  dracula: {
    label: "Dracula",
    theme: { background: "#282a36", foreground: "#f8f8f2", cursor: "#f8f8f2", selectionBackground: "#44475a", ...ansi(["#21222c", "#ff5555", "#50fa7b", "#f1fa8c", "#bd93f9", "#ff79c6", "#8be9fd", "#f8f8f2", "#6272a4", "#ff6e6e", "#69ff94", "#ffffa5", "#d6acff", "#ff92df", "#a4ffff", "#ffffff"]) },
  },
  onedark: {
    label: "One Dark",
    theme: { background: "#282c34", foreground: "#abb2bf", cursor: "#528bff", selectionBackground: "#3e4451", ...ansi(["#282c34", "#e06c75", "#98c379", "#e5c07b", "#61afef", "#c678dd", "#56b6c2", "#abb2bf", "#5c6370", "#e06c75", "#98c379", "#e5c07b", "#61afef", "#c678dd", "#56b6c2", "#ffffff"]) },
  },
  solarized: {
    label: "Solarized Dark",
    theme: { background: "#002b36", foreground: "#839496", cursor: "#93a1a1", selectionBackground: "#073642", ...ansi(["#073642", "#dc322f", "#859900", "#b58900", "#268bd2", "#d33682", "#2aa198", "#eee8d5", "#586e75", "#cb4b16", "#586e75", "#657b83", "#839496", "#6c71c4", "#93a1a1", "#fdf6e3"]) },
  },
  gruvbox: {
    label: "Gruvbox Dark",
    theme: { background: "#282828", foreground: "#ebdbb2", cursor: "#ebdbb2", selectionBackground: "#504945", ...ansi(["#282828", "#cc241d", "#98971a", "#d79921", "#458588", "#b16286", "#689d6a", "#a89984", "#928374", "#fb4934", "#b8bb26", "#fabd2f", "#83a598", "#d3869b", "#8ec07c", "#ebdbb2"]) },
  },
  light: {
    label: "Light",
    theme: { background: "#ffffff", foreground: "#24292f", cursor: "#0969da", selectionBackground: "#b6d7ff", ...ansi(["#24292f", "#cf222e", "#116329", "#7d4e00", "#0969da", "#8250df", "#1b7c83", "#6e7781", "#57606a", "#a40e26", "#1a7f37", "#633c01", "#218bff", "#a475f9", "#3192aa", "#8c959f"]) },
  },
};

export const RULE_COLORS: [string, string][] = [
  ["red", "Red (bold)"],
  ["yellow", "Yellow"],
  ["green", "Green"],
  ["blue", "Blue"],
  ["magenta", "Magenta"],
  ["cyan", "Cyan"],
  ["white", "White (bold)"],
];
export const SGR: Record<string, string> = { red: "1;31", yellow: "33", green: "32", blue: "34", magenta: "35", cyan: "36", white: "1;37" };

let current: Settings = { ...DEFAULTS };
const listeners: ((s: Settings) => void)[] = [];

export function settings(): Settings {
  return current;
}
export function onSettingsChange(fn: (s: Settings) => void) {
  listeners.push(fn);
}

export async function loadSettings(): Promise<Settings> {
  let stored: Partial<Settings> = {};
  try {
    stored = await invoke<Partial<Settings>>("settings_get");
  } catch {
    /* outside Tauri */
  }
  // One-time migration of earlier per-window preferences.
  const ls = (k: string) => {
    try {
      return localStorage.getItem(k);
    } catch {
      return null;
    }
  };
  if (!("highlightEnabled" in stored) && ls("hl") === "off") stored.highlightEnabled = false;
  if (!("defaultShell" in stored) && ls("shell")) stored.defaultShell = ls("shell");
  if (!("sftpShowHidden" in stored) && ls("sftp-hidden") === "on") stored.sftpShowHidden = true;
  // v0.8: copy-on-select is on by default (like MobaXterm / PuTTY). Earlier versions defaulted
  // it to off and wrote that into settings.json on any save, so switch it on once.
  let migrated = false;
  if ((stored.settingsVersion ?? 1) < 2) {
    stored.copyOnSelect = true;
    stored.settingsVersion = 2;
    migrated = Object.keys(stored).length > 2;
  }
  current = clampSettings({ ...DEFAULTS, ...stored });
  applyUiTheme();
  if (migrated) void invoke("settings_save", { settings: current }).catch(() => {});
  return current;
}

/** Keeps numbers in sane ranges and drops malformed highlight rules (settings can come from a restored backup). */
function clampSettings(s: Settings): Settings {
  const num = (v: unknown, lo: number, hi: number, d: number) => (typeof v === "number" && Number.isFinite(v) ? Math.min(hi, Math.max(lo, v)) : d);
  return {
    ...s,
    fontSize: num(s.fontSize, 6, 48, DEFAULTS.fontSize),
    lineHeight: num(s.lineHeight, 0.8, 2.5, DEFAULTS.lineHeight),
    scrollback: num(s.scrollback, 0, 200_000, DEFAULTS.scrollback),
    highlightRules: Array.isArray(s.highlightRules)
      ? s.highlightRules.filter((r) => r && typeof r.text === "string" && r.text.length <= 500 && typeof r.color === "string").slice(0, 100)
      : [],
  };
}

/** Re-reads settings.json (after a restore) and applies it everywhere. */
export async function reloadSettings() {
  await loadSettings();
  for (const fn of listeners) fn(current);
}

let saveTimer: number | undefined;
export function updateSettings(patch: Partial<Settings>) {
  current = { ...current, ...patch };
  applyUiTheme();
  for (const fn of listeners) fn(current);
  clearTimeout(saveTimer);
  saveTimer = window.setTimeout(() => void invoke("settings_save", { settings: current }).catch((e) => toast("Couldn't save settings: " + e, "error")), 300);
}

function applyUiTheme() {
  document.documentElement.dataset.theme = current.uiTheme;
  // Frame and tab colour follow the terminal theme so the card looks like one piece.
  document.documentElement.style.setProperty("--term-bg", termTheme().background ?? "#0b0e13");
}

export function termTheme(): ITheme {
  return (TERM_THEMES[current.termTheme] ?? TERM_THEMES.hubterm).theme;
}

/** Builds the output-highlighting rules from settings. Invalid custom regexes are skipped. */
export function buildRules(s: Settings): { re: RegExp; sgr: string }[] {
  const rules: { re: RegExp; sgr: string }[] = [];
  for (const r of s.highlightRules) {
    if (!r.text.trim()) continue;
    try {
      let src: string;
      if (r.regex) {
        src = r.text;
      } else {
        const escaped = r.text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
        const pre = /^\w/.test(r.text) ? "\\b" : "";
        const post = /\w$/.test(r.text) ? "\\b" : "";
        src = `${pre}${escaped}${post}`;
      }
      rules.push({ re: new RegExp(src, "gi"), sgr: SGR[r.color] ?? SGR.red });
    } catch {
      /* skip bad regex */
    }
  }
  if (s.highlightDefaults) {
    rules.push(
      { re: /\b(error|errors|fatal|failed|failure|exception|panic|denied|refused|critical|segfault)\b/gi, sgr: SGR.red },
      { re: /\b(warn|warning|deprecated|timeout|timed out)\b/gi, sgr: SGR.yellow },
      { re: /\b(success|successful|succeeded|passed|ok|done|started|listening)\b/gi, sgr: SGR.green },
    );
  }
  return rules;
}

// ------------------------------------------------------------------ Settings tab

export interface SettingsDeps {
  shells(): { id: string; name: string }[];
  version: string;
  exportSessions(): void;
  restoreBackup(): void;
  importMobaXterm(): void;
}

export class SettingsView {
  constructor(private root: HTMLElement, private deps: SettingsDeps) {
    this.render();
  }

  private section(title: string, desc?: string): HTMLElement {
    const s = el("section", "set-section");
    s.appendChild(el("h3", "", title));
    if (desc) s.appendChild(el("p", "dim", desc));
    this.root.appendChild(s);
    return s;
  }

  private check(parent: HTMLElement, label: string, key: keyof Settings, hint?: string) {
    const row = el("label", "set-check");
    const cb = document.createElement("input");
    cb.type = "checkbox";
    cb.checked = current[key] as boolean;
    cb.addEventListener("change", () => updateSettings({ [key]: cb.checked } as Partial<Settings>));
    row.append(cb, el("span", "", label));
    if (hint) row.appendChild(el("span", "dim", hint));
    parent.appendChild(row);
  }

  render() {
    this.root.replaceChildren();
    const head = el("div", "tool-head");
    const title = el("div", "tool-title");
    title.append(el("h2", "", "Settings"), el("p", "", "Changes apply straight away and are saved automatically."));
    head.appendChild(title);
    this.root.appendChild(head);

    // Appearance
    const a = this.section("Appearance");
    const ui = sel([["dark", "Dark"], ["light", "Light"]], current.uiTheme);
    ui.addEventListener("change", () => updateSettings({ uiTheme: ui.value as Settings["uiTheme"] }));
    a.appendChild(field("App theme", ui));
    const tt = sel(Object.entries(TERM_THEMES).map(([k, v]) => [k, v.label] as [string, string]), current.termTheme);
    const swatches = el("div", "theme-preview");
    const paintPreview = () => {
      const t = (TERM_THEMES[tt.value] ?? TERM_THEMES.hubterm).theme;
      swatches.style.background = t.background ?? "";
      swatches.style.color = t.foreground ?? "";
      swatches.replaceChildren();
      swatches.append(el("span", "", "admin@nas:~$ "));
      for (const c of ["red", "green", "yellow", "blue", "magenta", "cyan"] as const) {
        const s = el("span", "", "■ ");
        s.style.color = (t as Record<string, string | undefined>)[c] ?? "";
        swatches.appendChild(s);
      }
    };
    tt.addEventListener("change", () => {
      updateSettings({ termTheme: tt.value });
      paintPreview();
    });
    paintPreview();
    const ttRow = el("div", "stack");
    ttRow.append(tt, swatches);
    a.appendChild(field("Terminal colours", ttRow));
    const font = inp(current.fontFamily, "text");
    const fontList = document.createElement("datalist");
    fontList.id = "font-list";
    for (const f of ['"Cascadia Mono", Consolas, monospace', '"Cascadia Code", Consolas, monospace', "Consolas, monospace", '"JetBrains Mono", Consolas, monospace', '"Fira Code", Consolas, monospace', '"Courier New", monospace']) {
      const o = document.createElement("option");
      o.value = f;
      fontList.appendChild(o);
    }
    font.setAttribute("list", "font-list");
    font.addEventListener("change", () => updateSettings({ fontFamily: font.value.trim() || DEFAULTS.fontFamily }));
    a.append(fontList, field("Font", font));
    const size = inp(String(current.fontSize), "number");
    size.min = "8";
    size.max = "32";
    size.addEventListener("change", () => updateSettings({ fontSize: Math.max(8, Math.min(32, parseInt(size.value, 10) || 14)) }));
    a.appendChild(field("Font size", size));
    const lh = sel([["1", "Compact"], ["1.1", "Normal"], ["1.25", "Relaxed"]], String(current.lineHeight));
    lh.addEventListener("change", () => updateSettings({ lineHeight: parseFloat(lh.value) }));
    a.appendChild(field("Line spacing", lh));
    const cur = sel([["block", "Block"], ["bar", "Bar"], ["underline", "Underline"]], current.cursorStyle);
    cur.addEventListener("change", () => updateSettings({ cursorStyle: cur.value as Settings["cursorStyle"] }));
    a.appendChild(field("Cursor", cur));
    this.check(a, "Blinking cursor", "cursorBlink");

    // Terminal behaviour
    const t = this.section("Terminal");
    const shellOpts: [string, string][] = [["", "First detected"], ...this.deps.shells().map((s) => [s.id, s.name] as [string, string])];
    const sh = sel(shellOpts, current.defaultShell ?? "");
    sh.addEventListener("change", () => updateSettings({ defaultShell: sh.value || null }));
    t.appendChild(field("Default local shell", sh));
    const sb = inp(String(current.scrollback), "number");
    sb.addEventListener("change", () => updateSettings({ scrollback: Math.max(1000, Math.min(200000, parseInt(sb.value, 10) || 10000)) }));
    t.appendChild(field("Scrollback lines", sb));
    this.check(t, "Copy text as soon as it's selected", "copyOnSelect", "like MobaXterm / PuTTY");
    this.check(t, "Right-click pastes", "rightClickPaste");
    this.check(t, "Ask before closing a tab with a live SSH session", "confirmCloseLive");

    // Highlighting
    const h = this.section("Output highlighting", "Colour words in terminal output — handy for spotting problems in logs. Your rules are checked before the built-in ones.");
    this.check(h, "Highlighting on", "highlightEnabled", "also toggled by the 🖍 button");
    this.check(h, "Built-in rules (error/failed → red, warning → yellow, success/ok → green)", "highlightDefaults");
    const rules = el("div", "rules");
    const drawRules = () => {
      rules.replaceChildren();
      current.highlightRules.forEach((r, i) => {
        const row = el("div", "rule-row");
        const text = inp(r.text, "text", "word or pattern");
        const color = sel(RULE_COLORS, r.color);
        const rx = document.createElement("input");
        rx.type = "checkbox";
        rx.checked = r.regex;
        const rxl = el("label", "dim");
        rxl.append(rx, el("span", "", " regex"));
        const del = el("button", "icon", "✕");
        del.title = "Remove rule";
        const commit = () => {
          const list = [...current.highlightRules];
          list[i] = { text: text.value, color: color.value, regex: rx.checked };
          if (rx.checked) {
            try {
              new RegExp(text.value);
              text.classList.remove("bad");
            } catch {
              text.classList.add("bad");
              return;
            }
          } else {
            text.classList.remove("bad");
          }
          updateSettings({ highlightRules: list });
        };
        text.addEventListener("change", commit);
        color.addEventListener("change", commit);
        rx.addEventListener("change", commit);
        del.addEventListener("click", () => {
          updateSettings({ highlightRules: current.highlightRules.filter((_, j) => j !== i) });
          drawRules();
        });
        row.append(text, color, rxl, del);
        rules.appendChild(row);
      });
      const add = el("button", "", "＋ Add rule");
      add.addEventListener("click", () => {
        updateSettings({ highlightRules: [...current.highlightRules, { text: "", color: "red", regex: false }] });
        drawRules();
        (rules.querySelector(".rule-row:last-of-type input") as HTMLInputElement | null)?.focus();
      });
      rules.appendChild(add);
    };
    drawRules();
    h.appendChild(rules);

    // SSH & SFTP
    const s = this.section("SSH & SFTP");
    this.check(s, "Show the SFTP file browser automatically after an SSH login", "autoSftp");
    this.check(s, "Show hidden files (dotfiles) in SFTP", "sftpShowHidden");
    const dl = el("div", "pair");
    const dlLabel = el("span", "dim", current.downloadDir ?? "Windows Downloads folder");
    const dlPick = el("button", "", "Change…");
    const dlReset = el("button", "", "Reset");
    dlPick.addEventListener("click", async () => {
      // Picked through the backend, which remembers that this folder may receive downloads.
      const d = await invoke<string | null>("pick_folder", { title: "Download SFTP files to", remember: true }).catch(() => null);
      if (d) {
        updateSettings({ downloadDir: d });
        dlLabel.textContent = d;
      }
    });
    dlReset.addEventListener("click", () => {
      updateSettings({ downloadDir: null });
      dlLabel.textContent = "Windows Downloads folder";
    });
    dl.append(dlLabel, dlPick, dlReset);
    s.appendChild(field("Downloads go to", dl));

    // Security
    const sec = this.section("Security", "Passwords and passphrases are never written to disk. This controls how long ones that worked stay in memory.");
    const rem = sel(
      [
        ["run", "Until HubTerm closes"],
        ["15m", "For 15 minutes"],
        ["never", "Don't remember (ask every time)"],
      ],
      current.rememberSecrets,
    );
    rem.addEventListener("change", () => updateSettings({ rememberSecrets: rem.value as Settings["rememberSecrets"] }));
    sec.appendChild(field("Remember passwords", rem));
    sec.appendChild(el("h4", "", "Trusted servers"));
    sec.appendChild(el("p", "dim", "Servers whose identity (host key) you've accepted. Remove one to be asked again next time you connect."));
    const hostsBox = el("div", "known-hosts");
    sec.appendChild(hostsBox);
    const drawHosts = async () => {
      hostsBox.replaceChildren();
      let hosts: { host: string; port: number; fingerprint: string }[] = [];
      try {
        hosts = (await invoke<typeof hosts | null>("known_hosts_list")) ?? [];
      } catch {
        /* outside Tauri */
      }
      if (!hosts.length) hostsBox.appendChild(el("div", "dim", "None yet."));
      for (const h of hosts) {
        const row = el("div", "kh-row");
        const del = el("button", "icon", "✕");
        del.title = "Forget this server's key";
        del.addEventListener("click", async () => {
          await invoke("forget_host", { host: h.host, port: h.port });
          void drawHosts();
        });
        row.append(el("span", "", `${h.host}${h.port !== 22 ? ":" + h.port : ""}`), el("code", "", h.fingerprint), del);
        hostsBox.appendChild(row);
      }
    };
    void drawHosts();

    // Sessions & backup
    const b = this.section("Sessions & backup", "No passwords are ever saved in HubTerm's files, so exports are safe to keep.");
    const btns = el("div", "set-buttons");
    const mk = (label: string, fn: () => void) => {
      const x = el("button", "", label);
      x.addEventListener("click", fn);
      btns.appendChild(x);
    };
    mk("Import from MobaXterm…", this.deps.importMobaXterm);
    mk("Export all sessions…", this.deps.exportSessions);
    mk("Restore a backup…", this.deps.restoreBackup);
    b.appendChild(btns);
    renderAutoBackup(b);

    const about = this.section("About");
    about.appendChild(el("p", "dim", `HubTerm ${this.deps.version} · Terminal: xterm.js · SSH: russh · Icons: Material Design Icons (Pictogrammers)`));
    const reset = el("button", "danger-text", "Reset all settings to defaults");
    reset.addEventListener("click", () => {
      updateSettings({ ...DEFAULTS });
      this.render();
      toast("Settings reset");
    });
    about.appendChild(reset);
  }
}
