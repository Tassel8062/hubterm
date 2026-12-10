import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import { SearchAddon } from "@xterm/addon-search";
import { WebLinksAddon } from "@xterm/addon-web-links";
import "@xterm/xterm/css/xterm.css";
import "./style.css";
import { $, askConfirm, askText, contextMenu, copyText, el, errText, field, inp, modal, readClipboard, sel, toast, staticHtml, tpl } from "./ui";
import { SftpPanel, TransferEvent } from "./sftp";
import type { CodeEditor } from "./editor";
import { TunnelConfig, TunnelsView, TunnelStatus } from "./tunnels";
import { KeysView } from "./keys";
import { buildRules, loadSettings, onSettingsChange, settings, SettingsView, termTheme, updateSettings } from "./settings";
import { pickIcon, renderIcon } from "./icons";
import { backupNow, initAutoBackup, restoreFromFile } from "./autobackup";
import { exportSessions, importFile, importMobaXterm, LibraryDeps, restoreBackup } from "./library-io";
import { MenuBar } from "./menubar";
import { ensureBitwarden, forgetSecrets, initBitwardenBadge, pickBitwardenItem, rememberSecrets, resolveSecrets, setSecretHooks, withBitwarden } from "./secrets";

// ------------------------------------------------------------------ types

interface SessionConfig {
  id: string;
  name: string;
  folder: string;
  kind: "ssh" | "local" | "rdp";
  host: string;
  port: number;
  username: string;
  auth: "password" | "key" | "agent";
  key_path: string | null;
  secret_source?: string | null;
  bitwarden_item?: string | null;
  bitwarden_name?: string | null;
  jump_host_id: string | null;
  startup_command: string | null;
  local_shell: string | null;
  icon?: unknown;
  agent_key?: string | null;
  rdp?: RdpOptions | null;
}
interface RdpOptions {
  display: "fullscreen" | "window";
  width: number;
  height: number;
  multimon: boolean;
  fit: boolean;
  clipboard: boolean;
  drives: boolean;
  printers: boolean;
  audio: "local" | "remote" | "off";
  admin: boolean;
}
const RDP_DEFAULTS: RdpOptions = { display: "fullscreen", width: 1600, height: 900, multimon: false, fit: true, clipboard: true, drives: false, printers: false, audio: "local", admin: false };
interface Library {
  folders: string[];
  sessions: SessionConfig[];
  tunnels: TunnelConfig[];
}
interface ShellInfo {
  id: string;
  name: string;
}
interface Pane {
  backendId: string;
  cfgId: string | null;
  title: string;
  term: Terminal;
  fit: FitAddon;
  search: SearchAddon;
  el: HTMLElement;
  alive: boolean;
  ready: boolean;
  autoSwitched: boolean;
  pendingSecrets: Record<string, string>;
  decoder: TextDecoder;
  escCarry: string;
  dispose: () => void;
}
interface EditorDoc {
  backendId: string;
  cfgId: string | null;
  path: string;
  editor: CodeEditor;
  status: HTMLElement;
  saving: boolean;
}
interface Tab {
  id: string;
  panes: Pane[];
  dir: "row" | "column";
  view: HTMLElement;
  editor?: EditorDoc;
  tool?: "tunnels" | "keys" | "settings";
}

// ------------------------------------------------------------------ state

let library: Library = { folders: [], sessions: [], tunnels: [] };
let shells: ShellInfo[] = [];
const tabs: Tab[] = [];
let activeTab: Tab | null = null;
let focusedPane: Pane | null = null;
const panesByBackend = new Map<string, Pane>();
const earlyData = new Map<string, Uint8Array[]>();
const readyEarly = new Set<string>();
const earlyClosed = new Map<string, string | null>();
const pendingShellCmd = new Map<string, { cmd: string; timer: number }>();
let multiExec = false;
let highlightOn = true;
const collapsed = new Set<string>(
  (() => {
    try {
      const parsed = JSON.parse(localStorage.getItem("collapsed") ?? "[]");
      return Array.isArray(parsed) ? parsed.filter((x): x is string => typeof x === "string") : [];
    } catch {
      return [];
    }
  })(),
);
let treeFilter = "";
let sidebarMode: "sessions" | "sftp" = "sessions";

const sftp = new SftpPanel($("#sftp"), { openEditor: (id, path) => void openEditor(id, path) });
let tunnelsView: TunnelsView | null = null;
const pendingTunnelStatus = new Map<string, TunnelStatus>();

// ---------------------------------------------------------------- helpers

const enc = new TextEncoder();
function toB64(bytes: Uint8Array): string {
  let s = "";
  for (let i = 0; i < bytes.length; i += 0x8000) s += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  return btoa(s);
}
function fromB64(b64: string): Uint8Array {
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}
function uid(): string {
  return crypto.randomUUID();
}

async function saveLibrary(forceBackup = false) {
  try {
    await invoke("library_save", { library, forceBackup });
  } catch (e) {
    toast("Could not save sessions: " + errText(e), "error");
  }
  renderTree();
}

function setSidebar(mode: "sessions" | "sftp") {
  sidebarMode = mode;
  $("#side-sessions").classList.toggle("active", mode === "sessions");
  $("#side-sftp").classList.toggle("active", mode === "sftp");
  $("#tree-wrap").style.display = mode === "sessions" ? "" : "none";
  $("#sftp").style.display = mode === "sftp" ? "" : "none";
}

// ------------------------------------------------------- output highlighting

let RULES = buildRules(settings());
// Split into escape sequences (left untouched) and plain text (highlighted).
const ESC_SPLIT = /(\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[()][A-Za-z0-9]|\x1b.)/;
const INCOMPLETE_ESC = /\x1b(?:\[[0-9;?]*[ -/]*|\][^\x07\x1b]*|[()])?$/;

function highlightPlain(part: string): string {
  if (!part || !RULES.length) return part;
  const spans: { start: number; end: number; sgr: string }[] = [];
  for (const r of RULES) {
    r.re.lastIndex = 0;
    let m: RegExpExecArray | null;
    while ((m = r.re.exec(part)) !== null) {
      if (m[0].length === 0) {
        r.re.lastIndex++;
        continue;
      }
      const start = m.index;
      const end = start + m[0].length;
      if (!spans.some((s) => start < s.end && end > s.start)) {
        spans.push({ start, end, sgr: r.sgr });
      }
    }
  }
  if (!spans.length) return part;
  spans.sort((a, b) => a.start - b.start);
  let out = "";
  let pos = 0;
  for (const s of spans) {
    out += part.slice(pos, s.start) + `\x1b[${s.sgr}m` + part.slice(s.start, s.end) + "\x1b[22;39m";
    pos = s.end;
  }
  return out + part.slice(pos);
}

function highlight(text: string): string {
  return text
    .split(ESC_SPLIT)
    .map((part, i) => (i % 2 === 1 || part.length === 0 ? part : highlightPlain(part)))
    .join("");
}

// -------------------------------------------------------------- terminals

function writeToPane(pane: Pane, bytes: Uint8Array) {
  if (!highlightOn || pane.term.buffer.active.type === "alternate") {
    if (pane.escCarry) {
      pane.term.write(pane.escCarry);
      pane.escCarry = "";
    }
    pane.term.write(bytes);
    return;
  }
  let text = pane.escCarry + pane.decoder.decode(bytes, { stream: true });
  pane.escCarry = "";
  const tail = INCOMPLETE_ESC.exec(text);
  if (tail && tail[0].length < 256) {
    pane.escCarry = tail[0];
    text = text.slice(0, tail.index);
  }
  if (text) pane.term.write(highlight(text));
}

function sendInput(pane: Pane, data: string) {
  const targets = multiExec ? allPanes().filter((p) => p.alive) : [pane];
  for (const p of targets) {
    invoke("term_write", { id: p.backendId, data: toB64(enc.encode(data)) }).catch(() => {});
  }
}

function allPanes(): Pane[] {
  return tabs.flatMap((t) => t.panes);
}

function sessionLabel(cfgId: string | null): string {
  const cfg = library.sessions.find((s) => s.id === cfgId);
  return cfg ? `${cfg.name} — ${cfg.username}@${cfg.host}` : "";
}

function createPane(tab: Tab, backendId: string, title: string, cfgId: string | null, pendingSecrets: Record<string, string>): Pane {
  const elp = el("div", "pane" + (cfgId ? " connecting" : " ready"));
  staticHtml(
    elp,
    tpl`<div class="pane-head"><span class="pane-head-left"><span class="pane-dot"></span><span class="pane-title"></span></span><span class="pane-actions"><span class="save" title="Save output to a text file (Ctrl+Shift+S)">⤓</span><span class="x" title="Close pane">✕</span></span></div><div class="term"></div>`,
  );
  (elp.querySelector(".pane-title") as HTMLElement).textContent = title;

  const st = settings();
  const term = new Terminal({
    fontFamily: st.fontFamily,
    fontSize: st.fontSize,
    lineHeight: st.lineHeight,
    cursorStyle: st.cursorStyle,
    cursorBlink: st.cursorBlink,
    scrollback: st.scrollback,
    allowProposedApi: true,
    theme: termTheme(),
  });
  (elp.querySelector(".term") as HTMLElement).style.background = termTheme().background ?? "";
  // Copy-on-select: copy once the selection is finished (mouse released), not on every change
  // while dragging. Listeners use the capture phase because xterm stops the mousedown from
  // bubbling when Shift+drag selects inside mouse-mode programs (tmux, htop, vim).
  const termEl = elp.querySelector(".term") as HTMLElement;
  let selecting = false;
  let lastCopy = { text: "", at: 0 };
  const copySelection = () => {
    if (!settings().copyOnSelect || !elp.isConnected || !term.hasSelection()) return;
    const text = term.getSelection();
    if (!text || (text === lastCopy.text && Date.now() - lastCopy.at < 400)) return;
    lastCopy = { text, at: Date.now() };
    void copyText(text).then((ok) => ok && flashCopied(elp));
  };
  termEl.addEventListener(
    "mousedown",
    (e) => {
      if (e.button !== 0) return;
      selecting = true;
      // Programs like tmux (mouse mode), htop, mc or vim (mouse=a) take over the mouse; text is
      // then selected with Shift+drag. Explain that once.
      if (!e.shiftKey && term.modes.mouseTrackingMode !== "none") showShiftSelectTip();
    },
    true,
  );
  const release = (e: MouseEvent | PointerEvent) => {
    if (!selecting || e.button !== 0) return;
    selecting = false;
    setTimeout(copySelection, 0); // let xterm finish the selection (double/triple click) first
  };
  const onBlur = () => {
    if (selecting) {
      selecting = false;
      setTimeout(copySelection, 0);
    }
  };
  window.addEventListener("mouseup", release, true);
  window.addEventListener("pointerup", release, true);
  window.addEventListener("blur", onBlur);
  // Safety net: if the release was missed (e.g. let go outside the window), copy once the
  // selection has stopped changing.
  let settle: number | undefined;
  term.onSelectionChange(() => {
    clearTimeout(settle);
    settle = window.setTimeout(() => {
      if (!selecting) copySelection();
    }, 250);
  });
  const fit = new FitAddon();
  const search = new SearchAddon();
  term.loadAddon(fit);
  term.loadAddon(search);
  // Links: web addresses only, shown before opening, and opened in the default browser.
  term.loadAddon(new WebLinksAddon((_e, uri) => void openLink(uri)));
  term.options.linkHandler = { activate: (_e, uri) => void openLink(uri), allowNonHttpProtocols: false };

  const ro = new ResizeObserver(() => {
    if (elp.offsetWidth > 0) {
      try {
        fit.fit();
      } catch {
        /* not laid out yet */
      }
    }
  });
  const dispose = () => {
    clearTimeout(settle);
    window.removeEventListener("mouseup", release, true);
    window.removeEventListener("pointerup", release, true);
    window.removeEventListener("blur", onBlur);
    ro.disconnect();
    term.dispose();
  };

  const pane: Pane = {
    backendId,
    cfgId,
    title,
    term,
    fit,
    search,
    el: elp,
    alive: true,
    ready: !cfgId,
    autoSwitched: false,
    pendingSecrets,
    decoder: new TextDecoder(),
    escCarry: "",
    dispose,
  };

  term.attachCustomKeyEventHandler((e) => {
    if (e.type !== "keydown") return true;
    const mod = e.ctrlKey || e.metaKey;
    if (mod && !e.shiftKey && e.key === "c" && term.hasSelection()) {
      void copyText(term.getSelection());
      term.clearSelection();
      return false;
    }
    if (mod && e.key.toLowerCase() === "c" && e.shiftKey) {
      if (term.hasSelection()) void copyText(term.getSelection());
      return false;
    }
    if (mod && e.key.toLowerCase() === "v") {
      // Don't send ^V to the shell; the browser's own paste event then delivers the text once
      // (reading the clipboard here as well pasted everything twice).
      return false;
    }
    if (mod && e.shiftKey && e.key.toLowerCase() === "f") {
      openSearch(pane);
      return false;
    }
    // Let app-level shortcuts through to the window handler.
    if (mod && e.shiftKey && ["t", "n", "d", "w", "b", "q", "s", "l"].includes(e.key.toLowerCase())) return false;
    // App shortcuts that aren't Ctrl+letter, so shells/tmux keep their keys.
    if (mod && !e.shiftKey && [",", "=", "+", "-", "0"].includes(e.key)) return false;
    if (e.key === "F11") return false;
    if (mod && e.key === "Tab") return false;
    return true;
  });

  term.onData((data) => {
    if (!pane.alive) {
      if (data === "\r") void reconnect(pane);
      return;
    }
    sendInput(pane, data);
  });
  term.onResize(({ cols, rows }) => {
    if (pane.alive) invoke("term_resize", { id: pane.backendId, cols, rows }).catch(() => {});
    if (focusedPane === pane) updateStatusBar();
  });
  elp.addEventListener("mousedown", () => setFocus(pane));
  (elp.querySelector(".x") as HTMLElement).addEventListener("click", () => void closePane(tab, pane));
  (elp.querySelector(".save") as HTMLElement).addEventListener("click", () => void saveOutput(pane));

  ro.observe(termEl);

  tab.panes.push(pane);
  tab.view.appendChild(elp);
  term.open(termEl);
  panesByBackend.set(backendId, pane);

  for (const chunk of earlyData.get(backendId) ?? []) writeToPane(pane, chunk);
  earlyData.delete(backendId);
  setFocus(pane);
  if (readyEarly.delete(backendId)) markPaneReady(pane);
  if (earlyClosed.has(backendId)) {
    const reason = earlyClosed.get(backendId) ?? null;
    earlyClosed.delete(backendId);
    handlePaneClosed(pane, reason);
  }
  requestAnimationFrame(() => {
    fit.fit();
    updateStatusBar();
  });
  return pane;
}

function markPaneReady(pane: Pane) {
  pane.ready = true;
  pane.el.classList.remove("connecting");
  pane.el.classList.add("ready");
  rememberSecrets(pane.pendingSecrets);
  pane.pendingSecrets = {};
  sftp.markReady(pane.backendId);
  if (focusedPane === pane) {
    syncSftp();
    updateStatusBar();
    // Like MobaXterm: show the file browser automatically the first time a session logs in.
    if (!pane.autoSwitched && settings().autoSftp) {
      pane.autoSwitched = true;
      setSidebar("sftp");
    }
  }
}

function handlePaneClosed(pane: Pane, reason: string | null) {
  pane.alive = false;
  pane.ready = false;
  pane.pendingSecrets = {};
  pane.el.classList.remove("connecting", "ready");
  pane.el.classList.add("dead");
  // A wrong or changed password: forget it so the next attempt asks again.
  if (pane.cfgId && /authentication failed|passphrase|rejected|password required/i.test(reason ?? "")) {
    const cfg = library.sessions.find((s) => s.id === pane.cfgId);
    if (cfg) forgetSecrets(chainFor(cfg).map((s) => s.id));
  }
  sftp.forget(pane.backendId);
  if (pane.cfgId) pane.term.write("\r\n\x1b[90m[session ended — press Enter to reconnect, or close this pane]\x1b[0m\r\n");
  else pane.term.write("\r\n\x1b[90m[process exited — close this pane]\x1b[0m\r\n");
  renderTree();
  renderTabs();
  if (focusedPane === pane) {
    syncSftp();
    updateStatusBar();
  }
}

function setFocus(pane: Pane) {
  focusedPane = pane;
  for (const p of allPanes()) p.el.classList.toggle("focus", p === pane && (activeTab?.panes.length ?? 0) > 1);
  pane.term.focus();
  syncSftp();
  updateStatusBar();
}

/** Points the SFTP panel at the session the user is looking at. */
function syncSftp() {
  if (activeTab?.editor) {
    const d = activeTab.editor;
    const live = liveBackendFor(d);
    sftp.show(live, sessionLabel(d.cfgId), !!live && !!panesByBackend.get(live)?.ready);
    return;
  }
  const p = focusedPane;
  if (p && p.cfgId && p.alive) sftp.show(p.backendId, sessionLabel(p.cfgId), p.ready);
  else sftp.show(null);
}

function closeSearch() {
  document.querySelectorAll(".search").forEach((n) => n.remove());
}

async function closePane(tab: Tab, pane: Pane) {
  if (pane.alive && pane.cfgId && settings().confirmCloseLive) {
    activate(tab);
    if (!(await askConfirm("Close pane", `“${pane.title}” is a live SSH session. Disconnect and close it?`, "Close"))) return;
  }
  closeSearch();
  invoke("term_close", { id: pane.backendId }).catch(() => {});
  panesByBackend.delete(pane.backendId);
  earlyData.delete(pane.backendId);
  readyEarly.delete(pane.backendId);
  earlyClosed.delete(pane.backendId);
  sftp.forget(pane.backendId);
  pane.dispose();
  pane.el.remove();
  tab.panes = tab.panes.filter((p) => p !== pane);
  if (focusedPane === pane) focusedPane = null;
  if (tab.panes.length === 0) await closeTab(tab);
  else {
    setFocus(tab.panes[tab.panes.length - 1]);
    renderTabs();
    renderTree();
    updateStatusBar();
  }
}

// ------------------------------------------------------------------- tabs

function newTab(): Tab {
  const view = el("div", "view");
  $("#views").appendChild(view);
  const tab: Tab = { id: uid(), panes: [], dir: "row", view };
  tabs.push(tab);
  return tab;
}

function activate(tab: Tab) {
  closeSearch();
  activeTab = tab;
  for (const t of tabs) {
    t.view.classList.toggle("active", t === tab);
    if (!t.editor && !t.tool) t.view.style.flexDirection = t.dir;
  }
  renderTabs();
  $("#empty").style.display = tabs.length ? "none" : "flex";
  updateStatusBar();
  requestAnimationFrame(() => {
    if (tab.tool) return;
    if (tab.editor) {
      tab.editor.editor.focus();
      syncSftp();
      return;
    }
    tab.panes.forEach((p) => p.fit.fit());
    const p = tab.panes.includes(focusedPane as Pane) ? (focusedPane as Pane) : tab.panes[0];
    if (p) setFocus(p);
  });
}

async function closeTab(tab: Tab) {
  const live = tab.panes.filter((p) => p.alive && p.cfgId).length;
  if (live && settings().confirmCloseLive) {
    activate(tab);
    if (!(await askConfirm("Close tab", `This tab has ${live === 1 ? "a live SSH session" : live + " live SSH sessions"}. Disconnect and close it?`, "Close"))) return;
  }
  if (tab.editor?.editor.isDirty()) {
    activate(tab);
    const name = tab.editor.path.split("/").pop();
    if (!(await askConfirm("Unsaved changes", `“${name}” has unsaved changes. Close it anyway and lose them?`, "Discard changes"))) return;
  }
  closeSearch();
  for (const p of tab.panes) {
    invoke("term_close", { id: p.backendId }).catch(() => {});
    panesByBackend.delete(p.backendId);
    earlyData.delete(p.backendId);
    readyEarly.delete(p.backendId);
    earlyClosed.delete(p.backendId);
    sftp.forget(p.backendId);
    p.dispose();
  }
  tab.editor?.editor.destroy();
  if (tab.tool === "tunnels") tunnelsView = null;
  tab.view.remove();
  const i = tabs.indexOf(tab);
  if (i < 0) return;
  tabs.splice(i, 1);
  if (activeTab === tab) activeTab = null;
  if (tabs.length) activate(tabs[Math.min(i, tabs.length - 1)]);
  else {
    focusedPane = null;
    renderTabs();
    $("#empty").style.display = "flex";
    syncSftp();
    updateStatusBar();
  }
  renderTree();
}

function tabTitle(t: Tab): string {
  if (t.tool === "tunnels") return "Tunnels";
  if (t.tool === "keys") return "SSH keys";
  if (t.tool === "settings") return "Settings";
  if (t.editor) return (t.editor.editor.isDirty() ? "● " : "") + t.editor.path.split("/").pop();
  if (!t.panes.length) return "…";
  const titles = t.panes.map((p) => p.title);
  if (titles.every((x) => x === titles[0])) return titles.length > 1 ? `${titles[0]} (${titles.length})` : titles[0];
  return titles.join(" | ");
}

function renderTabs() {
  const bar = $("#tabs");
  bar.replaceChildren();
  for (const t of tabs) {
    const tabEl = el("div", "tab" + (t === activeTab ? " active" : "") + (t.editor ? " editor" : ""));
    const dead = !t.editor && t.panes.length > 0 && t.panes.every((p) => !p.alive);
    const cfg = library.sessions.find((x) => x.id === t.panes.find((p) => p.cfgId)?.cfgId);
    const label = el("span", "tab-label" + (dead ? " dead" : ""));
    if (cfg) label.append(renderIcon(cfg.icon, "ssh", 14), el("span", "", tabTitle(t)));
    else {
      const icon = t.tool === "tunnels" ? "⇄" : t.tool === "keys" ? "🔑" : t.tool === "settings" ? "⚙" : t.editor ? "✎" : "▸";
      label.textContent = `${icon} ${tabTitle(t)}`;
    }
    const x = el("span", "x", "✕");
    x.title = "Close tab (Ctrl+Shift+W)";
    tabEl.append(label, x);
    tabEl.title = t.editor ? t.editor.path : tabTitle(t);
    tabEl.addEventListener("click", () => activate(t));
    tabEl.addEventListener("auxclick", (e) => e.button === 1 && void closeTab(t));
    tabEl.addEventListener("contextmenu", (e) => tabMenu(e, t));
    x.addEventListener("click", (e) => {
      e.stopPropagation();
      void closeTab(t);
    });
    bar.appendChild(tabEl);
  }
}

let shiftTipShown = false;
/** Brief "Copied" badge in the corner of a pane, so a copy-on-select is visible. */
function flashCopied(paneEl: HTMLElement) {
  paneEl.querySelector(".copied-flash")?.remove();
  const b = el("div", "copied-flash", "Copied");
  paneEl.appendChild(b);
  setTimeout(() => b.classList.add("out"), 700);
  setTimeout(() => b.remove(), 1100);
}

function showShiftSelectTip() {
  if (shiftTipShown) return;
  shiftTipShown = true;
  toast("This program is using the mouse — hold Shift while dragging to select text.");
}

// ------------------------------------------------------------ host keys & links

interface HostKeyPrompt {
  id: string;
  host: string;
  port: number;
  fingerprint: string;
  algorithm: string;
  expected: string | null;
}

/** Like PuTTY: show a server's key the first time (or when it changes) and let the person decide. */
function askHostKey(p: HostKeyPrompt) {
  const where = `${p.host}${p.port !== 22 ? ":" + p.port : ""}`;
  const body = el("div", "hostkey");
  if (p.expected) {
    body.append(
      el("div", "hk-warn", `⚠ The identity of ${where} has CHANGED since you last connected.`),
      el("p", "", "This happens after a server is reinstalled or its SSH keys are regenerated — or if someone is intercepting the connection. If you didn't expect a change, cancel and check with whoever runs the server."),
      el("div", "dim", "Previously saved key"),
      el("code", "hk-fp old", p.expected),
      el("div", "dim", "Key the server sent now"),
      el("code", "hk-fp", p.fingerprint),
    );
  } else {
    body.append(
      el("p", "", `This is the first connection to ${where}. Its identity (host key) is:`),
      el("code", "hk-fp", `${p.algorithm}  ${p.fingerprint}`),
      el("p", "dim", "If you can, compare it with the server's own key (on the server: ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub). Once trusted, HubTerm will warn you if it ever changes."),
    );
  }
  let answered = false;
  const answer = (trust: boolean) => {
    if (answered) return;
    answered = true;
    void invoke("host_key_answer", { promptId: p.id, trust });
  };
  modal(p.expected ? "Server key changed" : `Trust ${where}?`, body, () => (answer(true), true), p.expected ? "Trust the new key" : "Trust and connect", () => answer(false), { cautious: true });
}

/** Opens http(s) links from terminal output in the default browser, after showing the real address. */
async function openLink(uri: string) {
  let url: URL;
  try {
    url = new URL(uri);
  } catch {
    return;
  }
  if (url.protocol !== "http:" && url.protocol !== "https:") return toast("Only web links (http/https) can be opened from the terminal", "error");
  const body = el("div", "confirm-text");
  body.append(el("p", "", "Open this address in your browser?"), el("code", "hk-fp", url.href));
  modal("Open link", body, () => (void invoke("open_link", { url: url.href }).catch((e) => toast(errText(e), "error")), true), "Open");
}

// ------------------------------------------------------------ saving output

/**
 * Everything in a terminal's history and screen as plain text: colours and other escape codes are
 * already gone, and lines the terminal wrapped because they were too wide are joined back up.
 */
function terminalText(term: Terminal): string {
  const buf = term.buffer.active;
  const lines: string[] = [];
  for (let i = 0; i < buf.length; i++) {
    const line = buf.getLine(i);
    if (!line) continue;
    const nextWrapped = buf.getLine(i + 1)?.isWrapped ?? false;
    // Keep trailing spaces when the line continues on the next row, so words aren't glued together.
    const text = line.translateToString(!nextWrapped);
    if (line.isWrapped && lines.length) lines[lines.length - 1] += text;
    else lines.push(text);
  }
  while (lines.length && lines[lines.length - 1].trim() === "") lines.pop();
  return lines.map((l) => l.replace(/\s+$/, "")).join("\r\n") + "\r\n";
}

async function saveOutput(pane: Pane) {
  const text = terminalText(pane.term);
  const stamp = new Date();
  const pad = (n: number) => String(n).padStart(2, "0");
  const when = `${stamp.getFullYear()}-${pad(stamp.getMonth() + 1)}-${pad(stamp.getDate())}_${pad(stamp.getHours())}${pad(stamp.getMinutes())}`;
  const safe = pane.title.replace(/[<>:"/\\|?*\x00-\x1f]+/g, "_").trim() || "terminal";
  try {
    const path = await invoke<string | null>("save_text_file", { defaultName: `${safe}_${when}.txt`, contents: text });
    if (!path) return;
    const n = text.split("\r\n").length - 1;
    toast(`Saved ${n} line${n === 1 ? "" : "s"} to ${path}`);
  } catch (e) {
    toast("Couldn't save: " + errText(e), "error");
  }
}

function tabMenu(e: MouseEvent, t: Tab) {
  const pane = t.panes.includes(focusedPane as Pane) ? (focusedPane as Pane) : t.panes[0];
  const cfg = library.sessions.find((x) => x.id === pane?.cfgId);
  contextMenu(e, [
    { label: "Save output to text file…", disabled: !pane, run: () => pane && void saveOutput(pane) },
    { label: "Copy all output", disabled: !pane, run: () => pane && void copyText(terminalText(pane.term)).then((ok) => ok && toast("Output copied")) },
    { label: "Clear scrollback", disabled: !pane, run: () => pane?.term.clear() },
    "-",
    { label: "Open another tab of this session", disabled: !cfg, run: () => cfg && void openSession(cfg) },
    { label: "Split", disabled: !pane, run: () => (activate(t), void splitActive()) },
    "-",
    { label: "Close tab", run: () => void closeTab(t) },
  ]);
}

// --------------------------------------------------------------- editor tabs

function liveBackendFor(d: EditorDoc): string | null {
  const own = panesByBackend.get(d.backendId);
  if (own?.alive) return d.backendId;
  // The original session closed; use another live tab of the same saved session.
  const other = allPanes().find((p) => p.alive && p.cfgId && p.cfgId === d.cfgId);
  return other?.backendId ?? null;
}

async function openEditor(backendId: string, path: string) {
  const pane = panesByBackend.get(backendId);
  const cfgId = pane?.cfgId ?? null;
  const existing = tabs.find((t) => t.editor && t.editor.path === path && t.editor.cfgId === cfgId);
  if (existing) return activate(existing);

  let text: string;
  try {
    text = await invoke<string>("sftp_read", { id: backendId, path });
  } catch (e) {
    return toast(errText(e), "error");
  }
  const { createEditor } = await import("./editor");
  const tab = newTab();
  tab.view.classList.add("editor-view");
  const head = el("div", "editor-head");
  const where = el("span", "editor-path", `${sessionLabel(cfgId)}:${path}`);
  const status = el("span", "editor-status", "");
  const save = el("button", "primary", "Save");
  save.title = "Save to server (Ctrl+S)";
  head.append(where, status, save);
  const body = el("div", "editor-body");
  tab.view.append(head, body);

  const doc: EditorDoc = { backendId, cfgId, path, status, saving: false, editor: null as unknown as CodeEditor };
  doc.editor = createEditor(body, text, path.split("/").pop() ?? "", {
    onSave: () => void saveEditor(tab),
    onDirtyChange: () => {
      renderTabs();
      status.textContent = doc.editor.isDirty() ? "Unsaved changes" : "";
    },
  });
  tab.editor = doc;
  save.addEventListener("click", () => void saveEditor(tab));
  activate(tab);
  doc.editor.focus();
}

async function saveEditor(tab: Tab) {
  const d = tab.editor;
  if (!d || d.saving) return;
  const id = liveBackendFor(d);
  if (!id) {
    d.status.textContent = "Not connected — reconnect the session, then press Ctrl+S again";
    d.status.className = "editor-status error";
    return;
  }
  d.saving = true;
  d.status.textContent = "Saving…";
  d.status.className = "editor-status";
  try {
    await invoke("sftp_write", { id, path: d.path, text: d.editor.getText() });
    d.editor.markClean();
    d.status.textContent = `Saved ${new Date().toLocaleTimeString()}`;
    void sftp.refresh();
  } catch (e) {
    d.status.textContent = "Save failed: " + errText(e);
    d.status.className = "editor-status error";
  }
  d.saving = false;
}

// ------------------------------------------------------------- tool tabs

function openTool(kind: "tunnels" | "keys" | "settings") {
  const existing = tabs.find((t) => t.tool === kind);
  if (existing) return activate(existing);
  const tab = newTab();
  tab.tool = kind;
  tab.view.classList.add("tool-view");
  const inner = el("div", "tool-inner");
  tab.view.appendChild(inner);
  if (kind === "settings") {
    new SettingsView(inner, {
      shells: () => shells,
      version: appVersion,
      exportSessions: () => void exportSessions(libraryDeps),
      restoreBackup: () => void restoreBackup(libraryDeps),
      importMobaXterm: () => void importMobaXterm(libraryDeps),
    });
  } else if (kind === "tunnels") {
    tunnelsView = new TunnelsView(inner, {
      tunnels: () => library.tunnels,
      sessions: () => library.sessions,
      save: saveLibrary,
      secretsFor: (sessionId) => {
        const cfg = library.sessions.find((s) => s.id === sessionId);
        if (!cfg) return Promise.resolve(undefined);
        return resolveSecrets(chainFor(cfg));
      },
      onRunningCountChange: setTunnelBadge,
    });
    for (const st of pendingTunnelStatus.values()) tunnelsView.onStatus(st);
    pendingTunnelStatus.clear();
  } else {
    new KeysView(inner, {
      openSessions: () =>
        allPanes()
          .filter((p) => p.alive && p.ready && p.cfgId)
          .map((p) => ({ backendId: p.backendId, label: sessionLabel(p.cfgId), cfgId: p.cfgId })),
      savedSessions: () => library.sessions.filter((s) => s.kind === "ssh"),
      useKeyForSession: async (sessionId, keyPath) => {
        const s = library.sessions.find((x) => x.id === sessionId);
        if (!s) return;
        s.auth = "key";
        s.key_path = keyPath;
        await saveLibrary();
      },
    });
  }
  activate(tab);
}

const runningTunnels = new Set<string>();
function setTunnelBadge(n: number) {
  $("#btn-tunnels").textContent = n ? `⇄ Tunnels · ${n}` : "⇄ Tunnels";
  $("#btn-tunnels").classList.toggle("on", n > 0);
  const sbTun = $("#sb-tunnels");
  sbTun.style.display = n > 0 ? "" : "none";
  sbTun.textContent = `⇄ ${n} tunnel${n === 1 ? "" : "s"}`;
  sbTun.classList.toggle("on", n > 0);
}

function updateStatusBar() {
  const dot = $("#sb-conn .sb-dot");
  const text = $("#sb-conn-text");
  const dims = $("#sb-dims");
  if (activeTab?.tool) {
    dot.className = "sb-dot idle";
    text.textContent = tabTitle(activeTab);
    dims.textContent = "";
  } else if (activeTab?.editor) {
    dot.className = "sb-dot live";
    text.textContent = `Editing ${activeTab.editor.path}`;
    dims.textContent = activeTab.editor.editor.isDirty() ? "Unsaved" : "Saved";
  } else if (focusedPane) {
    const p = focusedPane;
    const cfg = p.cfgId ? library.sessions.find((s) => s.id === p.cfgId) : undefined;
    if (!p.alive) {
      dot.className = "sb-dot dead";
      text.textContent = `${p.title} · Disconnected`;
    } else if (cfg) {
      dot.className = p.ready ? "sb-dot live" : "sb-dot connecting";
      text.textContent = `${p.ready ? "Connected" : "Connecting"} · ${cfg.username}@${cfg.host}:${cfg.port}`;
    } else {
      dot.className = "sb-dot live";
      text.textContent = `Local · ${p.title}`;
    }
    dims.textContent = `${p.term.cols}×${p.term.rows}`;
  } else {
    dot.className = "sb-dot idle";
    const liveCount = allPanes().filter((p) => p.alive).length;
    text.textContent = liveCount ? `${liveCount} active terminal${liveCount === 1 ? "" : "s"}` : "Ready";
    dims.textContent = "";
  }
  const sbMulti = $("#sb-multi");
  sbMulti.style.display = multiExec ? "" : "none";
  sbMulti.classList.toggle("warn", multiExec);
  const sbHl = $("#sb-hl");
  sbHl.textContent = highlightOn ? "Highlight: ON" : "Highlight: OFF";
  sbHl.classList.toggle("on", highlightOn);
  $("#sb-theme").textContent = settings().uiTheme === "light" ? "☀ Light" : "☾ Dark";
}

// --------------------------------------------------------- opening sessions

const INITIAL = { cols: 120, rows: 30 }; // corrected by FitAddon right after the pane is laid out

type LaunchAction = { kind: "session"; id: string } | { kind: "local-shell" } | { kind: "new-session" } | { kind: "quick-connect" } | { kind: "settings" };

async function runLaunchAction(a: LaunchAction) {
  switch (a.kind) {
    case "session": {
      const s = library.sessions.find((x) => x.id === a.id);
      if (!s) return toast("That session no longer exists", "error");
      return openSession(s);
    }
    case "local-shell":
      return void openLocal($<HTMLSelectElement>("#shell-select").value || null);
    case "new-session":
      return editSession(null);
    case "quick-connect":
      return $<HTMLInputElement>("#quick-input").focus();
    case "settings":
      return openTool("settings");
  }
}

/** Opens a local shell; resolves with its backend id, or null if it couldn't start. */
async function openLocal(shellId: string | null, tab?: Tab): Promise<string | null> {
  try {
    const id = await invoke<string>("open_local", { shellId, ...INITIAL });
    const t = tab ?? newTab();
    const name = shells.find((s) => s.id === shellId)?.name ?? shells[0]?.name ?? "Local";
    createPane(t, id, name, null, {});
    activate(t);
    renderTree();
    return id;
  } catch (e) {
    toast("Could not start shell: " + errText(e), "error");
    return null;
  }
}

function chainFor(cfg: SessionConfig): SessionConfig[] {
  const out: SessionConfig[] = [];
  let cur: SessionConfig | undefined = cfg;
  while (cur && out.length < 6) {
    out.push(cur);
    cur = cur.jump_host_id ? library.sessions.find((s) => s.id === cur!.jump_host_id) : undefined;
  }
  return out;
}

/** Remote Desktop opens in Windows' own client; HubTerm sets it up (and the SSH hop, if any). */
async function openRdp(cfg: SessionConfig) {
  const jump = cfg.jump_host_id ? library.sessions.find((s) => s.id === cfg.jump_host_id) : undefined;
  if (cfg.jump_host_id && !jump) return toast("The jump host for this session was deleted — edit the session", "error");
  let secrets: Record<string, string> = {};
  if (jump) {
    const got = await resolveSecrets(chainFor(jump));
    if (!got) return;
    secrets = got;
  }
  if (cfg.secret_source === "bitwarden" && cfg.bitwarden_item && !(await ensureBitwarden())) return;
  toast(jump ? `Connecting to ${cfg.host} through ${jump.name}…` : `Opening Remote Desktop to ${cfg.host}…`);
  try {
    const msg = await withBitwarden<string>("rdp_open", { sessionId: cfg.id, secrets });
    if (jump) rememberSecrets(secrets);
    toast(msg);
  } catch (e) {
    if (jump) forgetSecrets(chainFor(jump).map((c) => c.id));
    toast(errText(e), "error");
  }
}

async function openSession(cfg: SessionConfig, tab?: Tab, known?: Record<string, string>) {
  if (cfg.kind === "local") return openLocal(cfg.local_shell, tab);
  if (cfg.kind === "rdp") return openRdp(cfg);
  const secrets = known ?? (await resolveSecrets(chainFor(cfg)));
  if (!secrets) return;
  try {
    const id = await withBitwarden<string>("open_ssh", { sessionId: cfg.id, secrets, ...INITIAL });
    const t = tab ?? newTab();
    createPane(t, id, cfg.name || `${cfg.username}@${cfg.host}`, cfg.id, secrets);
    activate(t);
    renderTree();
  } catch (e) {
    toast("Could not connect: " + errText(e), "error");
  }
}

async function reconnect(pane: Pane) {
  const cfg = library.sessions.find((s) => s.id === pane.cfgId);
  if (!cfg) return;
  const fresh = await resolveSecrets(chainFor(cfg));
  if (!fresh) return;
  try {
    pane.term.write("\r\n");
    const id = await withBitwarden<string>("open_ssh", { sessionId: cfg.id, secrets: fresh, cols: pane.term.cols, rows: pane.term.rows });
    panesByBackend.delete(pane.backendId);
    sftp.forget(pane.backendId);
    pane.backendId = id;
    pane.alive = true;
    pane.ready = false;
    pane.pendingSecrets = fresh;
    pane.decoder = new TextDecoder();
    pane.escCarry = "";
    pane.el.classList.remove("dead", "ready");
    pane.el.classList.add("connecting");
    panesByBackend.set(id, pane);
    for (const chunk of earlyData.get(id) ?? []) writeToPane(pane, chunk);
    earlyData.delete(id);
    if (readyEarly.delete(id)) markPaneReady(pane);
    if (earlyClosed.has(id)) {
      const reason = earlyClosed.get(id) ?? null;
      earlyClosed.delete(id);
      handlePaneClosed(pane, reason);
    }
    renderTree();
    renderTabs();
    if (focusedPane === pane) {
      syncSftp();
      updateStatusBar();
    }
  } catch (e) {
    toast("Reconnect failed: " + errText(e), "error");
  }
}

async function splitActive() {
  const tab = activeTab;
  const pane = focusedPane;
  if (!tab || tab.editor || tab.tool || !pane) return toast("Focus a terminal to split it");
  const cfg = library.sessions.find((s) => s.id === pane.cfgId);
  if (cfg) await openSession(cfg, tab);
  else await openLocal(null, tab);
}

// ------------------------------------------------------------ session tree

function openCount(cfgId: string): number {
  return allPanes().filter((p) => p.alive && p.cfgId === cfgId).length;
}

function renderTree() {
  const root = $("#tree");
  root.replaceChildren();
  const q = treeFilter.trim().toLowerCase();
  const filtering = q.length > 0;
  const matches = (s: SessionConfig) =>
    !filtering ||
    s.name.toLowerCase().includes(q) ||
    s.host.toLowerCase().includes(q) ||
    s.username.toLowerCase().includes(q) ||
    s.folder.toLowerCase().includes(q) ||
    s.kind.toLowerCase().includes(q);
  const shownSessions = library.sessions.filter(matches);
  const countEl = $("#tree-count");
  countEl.textContent = library.sessions.length ? (filtering ? `${shownSessions.length}/${library.sessions.length}` : String(library.sessions.length)) : "";

  const folderSet = new Set<string>(filtering ? [] : library.folders);
  for (const s of shownSessions) {
    const parts = s.folder.split("/").filter(Boolean);
    for (let i = 1; i <= parts.length; i++) folderSet.add(parts.slice(0, i).join("/"));
  }
  const build = (parent: HTMLElement, path: string) => {
    const depth = path ? path.split("/").length : 0;
    const subs = [...folderSet].filter((f) => f.split("/").length === depth + 1 && (path === "" || f.startsWith(path + "/"))).sort();
    for (const f of subs) {
      const isCollapsed = !filtering && collapsed.has(f);
      const row = el("div", "node folder", `${isCollapsed ? "▸" : "▾"} 📁 ${f.split("/").pop()}`);
      row.addEventListener("click", () => {
        if (collapsed.has(f)) collapsed.delete(f);
        else collapsed.add(f);
        try {
          localStorage.setItem("collapsed", JSON.stringify([...collapsed]));
        } catch {
          /* ignore */
        }
        renderTree();
      });
      row.addEventListener("contextmenu", (e) => folderMenu(e, f));
      parent.appendChild(row);
      if (!isCollapsed) {
        const kids = el("div", "children");
        parent.appendChild(kids);
        build(kids, f);
      }
    }
    for (const s of shownSessions.filter((x) => x.folder.split("/").filter(Boolean).join("/") === path).sort((a, b) => a.name.localeCompare(b.name))) {
      const n = openCount(s.id);
      const row = el("div", "node" + (n > 0 ? " open" : ""));
      const meta = s.kind === "local" ? "local" : `${s.username ? s.username + "@" : ""}${s.host}`;
      const badge = s.kind === "rdp" ? el("span", "kind-tag rdp", "RDP") : null;
      row.append(el("span", "dot"), renderIcon(s.icon, s.kind), el("span", "nm", s.name));
      if (badge) row.appendChild(badge);
      row.appendChild(el("span", "meta", meta));
      row.title = `${s.name} — ${s.kind === "rdp" ? "RDP " : ""}${meta}${n ? ` (${n} open)` : ""}\nDouble-click to connect`;
      row.addEventListener("dblclick", () => void openSession(s));
      row.addEventListener("contextmenu", (e) => sessionMenu(e, s));
      parent.appendChild(row);
    }
  };
  build(root, "");
  if (filtering && !shownSessions.length) {
    root.appendChild(el("div", "tree-empty", `No sessions match “${treeFilter.trim()}”.`));
  } else if (!library.sessions.length && !library.folders.length) {
    staticHtml(root, tpl`<div class="tree-empty">No saved sessions yet.<br>Click “＋ Session”, use Quick connect, or <a href="#" id="tree-import">import from MobaXterm</a>.</div>`);
    root.querySelector("#tree-import")?.addEventListener("click", (ev) => {
      ev.preventDefault();
      void importMobaXterm(libraryDeps);
    });
  }
}

function sessionMenu(e: MouseEvent, s: SessionConfig) {
  contextMenu(e, [
    { label: "Connect", run: () => void openSession(s) },
    { label: "Connect in split", disabled: s.kind === "rdp" || !activeTab || !!activeTab.editor || !!activeTab.tool, run: () => void openSession(s, activeTab ?? undefined) },
    {
      label: "New tunnel through this server…",
      disabled: s.kind !== "ssh",
      run: () => {
        openTool("tunnels");
        tunnelsView?.edit(null, { session_id: s.id });
      },
    },
    "-",
    { label: "Edit…", run: () => editSession(s) },
    {
      label: "Duplicate",
      run: () => {
        library.sessions.push({ ...s, id: uid(), name: s.name + " (copy)" });
        void saveLibrary();
      },
    },
    "-",
    {
      label: "Delete…",
      danger: true,
      run: async () => {
        if (!(await askConfirm("Delete session", `Delete saved session “${s.name}”?`, "Delete"))) return;
        const used = library.tunnels.filter((t) => t.session_id === s.id);
        if (used.length && !(await askConfirm("Session is used by tunnels", `${used.length} tunnel(s) go through “${s.name}”. They will be deleted too.`, "Delete all"))) return;
        library.tunnels = library.tunnels.filter((t) => t.session_id !== s.id);
        library.sessions = library.sessions.filter((x) => x.id !== s.id);
        for (const o of library.sessions) if (o.jump_host_id === s.id) o.jump_host_id = null;
        void saveLibrary();
      },
    },
  ]);
}

const libraryDeps: LibraryDeps = {
  get: () => library as unknown as import("./library-io").Lib,
  set: async (lib, forceBackup) => {
    library = lib as unknown as Library;
    library.tunnels ??= [];
    await saveLibrary(forceBackup);
    tunnelsView?.render();
  },
};

function libraryMenu(e: MouseEvent) {
  contextMenu(e, [
    { label: "Import from MobaXterm…", run: () => void importMobaXterm(libraryDeps) },
    { label: "Import from a HubTerm file…", run: () => void importFile(libraryDeps) },
    "-",
    { label: "Export all sessions…", run: () => void exportSessions(libraryDeps) },
    { label: "Restore a backup…", run: () => void restoreBackup(libraryDeps) },
  ]);
}

function folderMenu(e: MouseEvent, path: string) {
  contextMenu(e, [
    { label: "New session here…", run: () => editSession(null, path) },
    { label: "New subfolder…", run: () => void newFolder(path) },
    { label: "Export this folder…", run: () => void exportSessions(libraryDeps, path) },
    "-",
    {
      label: "Delete folder (sessions move to top level)",
      danger: true,
      run: () => {
        library.folders = library.folders.filter((f) => f !== path && !f.startsWith(path + "/"));
        for (const s of library.sessions) if (s.folder === path || s.folder.startsWith(path + "/")) s.folder = "";
        void saveLibrary();
      },
    },
  ]);
}

async function newFolder(parent = "") {
  const name = (await askText("New folder", "Folder name"))?.trim();
  if (!name) return;
  const path = [parent, name.replace(/[/\\]/g, "-")].filter(Boolean).join("/");
  if (!library.folders.includes(path)) library.folders.push(path);
  void saveLibrary();
}

// ----------------------------------------------------------------- dialogs

function editSession(existing: SessionConfig | null, folder = "") {
  const c: SessionConfig = existing
    ? { ...existing }
    : { id: uid(), name: "", folder, kind: "ssh", host: "", port: 22, username: "", auth: "password", key_path: null, jump_host_id: null, startup_command: null, local_shell: null };
  const body = el("div");
  const kind = sel([["ssh", "SSH"], ["rdp", "Remote Desktop (RDP)"], ["local", "Local shell"]], c.kind);
  const name = inp(c.name, "text", "e.g. QNAP NAS");
  let icon: unknown = c.icon ?? null;
  const iconPreview = el("span", "icon-current");
  const iconBtn = el("button", "", "Change…");
  iconBtn.type = "button";
  const iconRow = el("div", "pair");
  iconRow.append(iconPreview, iconBtn);
  const folderIn = inp(c.folder, "text", "e.g. Homelab/NAS (optional)");
  const host = inp(c.host, "text", "hostname or IP");
  const port = inp(String(c.port || (c.kind === "rdp" ? 3389 : 22)), "number");
  const user = inp(c.username);
  const auth = sel(
    [
      ["password", "Password"],
      ["key", "Private key file"],
      ["agent", "SSH agent (Bitwarden, Pageant/MobAgent, Windows agent)"],
    ],
    c.auth,
  );
  const source = sel([["ask", "Ask when connecting"], ["bitwarden", "Bitwarden item"]], c.secret_source === "bitwarden" ? "bitwarden" : "ask");
  let bwItem = c.bitwarden_item ?? null;
  let bwName = c.bitwarden_name ?? null;
  const bwLabel = el("span", "bw-chosen");
  const bwPick = el("button", "", "Choose…");
  bwPick.type = "button";
  const showBw = () => (bwLabel.textContent = bwName ? `🛡 ${bwName}` : "no item chosen");
  showBw();
  bwPick.addEventListener("click", async () => {
    const item = await pickBitwardenItem(name.value.trim() || host.value.trim());
    if (item) {
      bwItem = item.id;
      bwName = item.name;
      showBw();
    }
  });
  const sourceRow = el("div", "pair");
  sourceRow.append(source, bwLabel, bwPick);
  const agentNote = el("div", "note", "Uses keys from a running SSH agent — e.g. Bitwarden desktop with its SSH agent turned on. Bitwarden asks you to approve each login.");
  const agentKey = inp(c.agent_key ?? "", "text", "optional: key name or SHA256:… fingerprint");
  agentKey.title = "Offer only this key to the server (its comment/name in Bitwarden, or its fingerprint). Empty = try every key.";
  const agentKeyField = field("Only this key", agentKey);
  const key = inp(c.key_path ?? "", "text", String.raw`C:\Users\you\.ssh\id_ed25519`);
  const keyRow = el("div", "pair");
  const browse = el("button", "", "Browse…");
  browse.type = "button";
  browse.addEventListener("click", async () => {
    const picked = await invoke<string | null>("key_file_pick").catch(() => null);
    if (picked) key.value = picked;
  });
  keyRow.append(key, browse);
  const jump = sel([["", "None (connect directly)"], ...library.sessions.filter((s) => s.kind === "ssh" && s.id !== c.id).map((s) => [s.id, s.name] as [string, string])], c.jump_host_id ?? "");
  const startup = inp(c.startup_command ?? "", "text", "run after login (optional)");
  const shellSel = sel(shells.map((s) => [s.id, s.name] as [string, string]), c.local_shell ?? shells[0]?.id ?? "");
  const sourceField = field("Password from", sourceRow);
  // Remote Desktop options
  const r: RdpOptions = { ...RDP_DEFAULTS, ...(c.rdp ?? {}) };
  const check = (label: string, on: boolean) => {
    const l = el("label", "check");
    const cb = document.createElement("input");
    cb.type = "checkbox";
    cb.checked = on;
    l.append(cb, document.createTextNode(" " + label));
    return [l, cb] as const;
  };
  const display = sel([["fullscreen", "Full screen"], ["window", "Window"]], r.display);
  const w = inp(String(r.width), "number");
  const h = inp(String(r.height), "number");
  w.style.width = h.style.width = "90px";
  const sizeRow = el("div", "pair");
  sizeRow.append(w, el("span", "dim", "×"), h);
  const [multiL, multi] = check("Use all my monitors", r.multimon);
  const [fitL, fit] = check("Resize the remote desktop with the window", r.fit);
  const [clipL, clip] = check("Share clipboard (copy & paste both ways)", r.clipboard);
  const [drivesL, drives] = check("Share this PC's drives", r.drives);
  const [printL, printers] = check("Share printers", r.printers);
  const [adminL, admin] = check("Admin / console session", r.admin);
  const audio = sel([["local", "Play on this PC"], ["remote", "Play on the remote computer"], ["off", "Off"]], r.audio);
  const shareBox = el("div", "checks");
  shareBox.append(clipL, drivesL, printL);
  const displayBox = el("div", "checks");
  displayBox.append(display, multiL, fitL);
  const rdpNote = el("div", "note", "Opens in Windows' Remote Desktop app. Leave “Password from” on Ask to type it there (it can remember it), or link a Bitwarden item. Pick a jump host to reach a PC behind an SSH server.");
  const sizeField = field("Window size", sizeRow);
  const rdpRows = [field("Display", displayBox), sizeField, field("Share", shareBox), field("Sound", audio), field("Session", adminL), rdpNote];

  const hostF = field("Host", host);
  const portF = field("Port", port);
  const userF = field("User", user);
  const authF = field("Auth", auth);
  const keyF = field("Key file", keyRow);
  const jumpF = field("Jump host", jump);
  const startF = field("Startup cmd", startup);
  const sshRows = [hostF, portF, userF, authF, keyF, sourceField, agentNote, agentKeyField, jumpF, startF];
  const localRows = [field("Shell", shellSel)];
  body.append(field("Type", kind), field("Name", name), field("Icon", iconRow), field("Folder", folderIn), ...sshRows, ...rdpRows, ...localRows);
  const showIcon = () => {
    iconPreview.replaceChildren();
    iconPreview.appendChild(renderIcon(icon, kind.value as SessionConfig["kind"], 22));
  };
  showIcon();
  kind.addEventListener("change", showIcon);
  iconBtn.addEventListener("click", async () => {
    const picked = await pickIcon(icon);
    if (picked !== undefined) {
      icon = picked;
      showIcon();
    }
  });
  let lastKind = kind.value;
  const sync = () => {
    const k = kind.value;
    if (k !== lastKind) {
      // Switch the usual port along with the type, unless it was customised.
      if (k === "rdp" && port.value === "22") port.value = "3389";
      if (k === "ssh" && port.value === "3389") port.value = "22";
      lastKind = k;
    }
    sshRows.forEach((r) => (r.style.display = k === "ssh" ? "" : "none"));
    rdpRows.forEach((r) => (r.style.display = k === "rdp" ? "" : "none"));
    localRows.forEach((r) => (r.style.display = k === "local" ? "" : "none"));
    if (k === "rdp") {
      for (const f of [hostF, portF, userF, sourceField, jumpF]) f.style.display = "";
      (sourceField.firstChild as HTMLElement).textContent = "Password from";
      bwLabel.style.display = bwPick.style.display = source.value === "bitwarden" ? "" : "none";
      sizeField.style.display = display.value === "window" ? "" : "none";
      multiL.style.display = display.value === "window" ? "none" : "";
    }
    if (k === "ssh") {
      sshRows[4].style.display = auth.value === "key" ? "" : "none";
      sourceField.style.display = auth.value === "agent" ? "none" : "";
      agentNote.style.display = auth.value === "agent" ? "" : "none";
      agentKeyField.style.display = auth.value === "agent" ? "" : "none";
      (sourceField.firstChild as HTMLElement).textContent = auth.value === "key" ? "Passphrase from" : "Password from";
      bwLabel.style.display = bwPick.style.display = source.value === "bitwarden" ? "" : "none";
    }
  };
  kind.addEventListener("change", sync);
  auth.addEventListener("change", sync);
  display.addEventListener("change", sync);
  source.addEventListener("change", () => {
    sync();
    if (source.value === "bitwarden" && !bwItem) bwPick.click();
  });
  sync();

  modal(existing ? "Edit session" : "New session", body, () => {
    c.kind = kind.value as SessionConfig["kind"];
    c.folder = folderIn.value.split(/[/\\]/).map((s) => s.trim()).filter(Boolean).join("/");
    c.host = host.value.trim();
    const rawPort = port.value.trim();
    const parsedPort = rawPort ? Number(rawPort) : c.kind === "rdp" ? 3389 : 22;
    if (c.kind !== "local" && (!Number.isInteger(parsedPort) || parsedPort < 1 || parsedPort > 65535)) {
      toast("Port must be between 1 and 65535", "error");
      return false;
    }
    c.port = c.kind === "local" ? 22 : parsedPort;
    c.username = user.value.trim();
    c.auth = auth.value as "password" | "key" | "agent";
    c.secret_source = source.value === "bitwarden" && (c.kind === "rdp" || c.auth !== "agent") ? "bitwarden" : null;
    c.bitwarden_item = c.secret_source ? bwItem : null;
    c.bitwarden_name = c.secret_source ? bwName : null;
    if (c.secret_source && !c.bitwarden_item) {
      toast("Choose the Bitwarden item, or set “Password from” back to Ask", "error");
      return false;
    }
    c.key_path = key.value.trim().replace(/^"(.*)"$/, "$1") || null;
    c.jump_host_id = jump.value || null;
    c.startup_command = startup.value.trim() || null;
    c.local_shell = shellSel.value || null;
    c.icon = icon ?? null;
    c.agent_key = c.auth === "agent" && agentKey.value.trim() ? agentKey.value.trim() : null;
    if (c.kind === "rdp") {
      c.auth = "password";
      c.key_path = null;
      c.startup_command = null;
      c.rdp = {
        display: display.value as RdpOptions["display"],
        width: Math.min(7680, Math.max(640, parseInt(w.value, 10) || 1600)),
        height: Math.min(4320, Math.max(480, parseInt(h.value, 10) || 900)),
        multimon: multi.checked,
        fit: fit.checked,
        clipboard: clip.checked,
        drives: drives.checked,
        printers: printers.checked,
        audio: audio.value as RdpOptions["audio"],
        admin: admin.checked,
      };
      if (!/^[A-Za-z0-9._:%\[\]-]+$/.test(c.host)) {
        toast("Enter the computer's name or IP address", "error");
        return false;
      }
    } else c.rdp = null;
    c.name = name.value.trim() || (c.kind === "local" ? "Local shell" : `${c.username ? c.username + "@" : ""}${c.host}`);
    if (c.kind === "ssh" && (!c.host || !c.username)) {
      toast("Host and user are required for SSH", "error");
      return false;
    }
    if (c.kind === "ssh" && c.auth === "key" && !c.key_path) {
      toast("Enter the path to your private key file", "error");
      return false;
    }
    const i = library.sessions.findIndex((s) => s.id === c.id);
    if (i >= 0) library.sessions[i] = c;
    else library.sessions.push(c);
    void saveLibrary();
    return true;
  });
}

function openSearch(pane: Pane) {
  document.querySelectorAll(".search").forEach((n) => n.remove());
  const box = el("div", "search");
  const i = inp("", "text", "Find in terminal");
  const prev = el("button", "", "↑");
  const next = el("button", "", "↓");
  const x = el("button", "", "✕");
  box.append(i, prev, next, x);
  $("#workspace").appendChild(box);
  const close = () => {
    box.remove();
    pane.term.focus();
  };
  i.addEventListener("keydown", (e) => {
    if (e.key === "Escape") close();
    if (e.key === "Enter") e.shiftKey ? pane.search.findPrevious(i.value) : pane.search.findNext(i.value);
  });
  next.addEventListener("click", () => pane.search.findNext(i.value));
  prev.addEventListener("click", () => pane.search.findPrevious(i.value));
  x.addEventListener("click", close);
  i.focus();
}

// -------------------------------------------------------------- quick connect

function quickConnect(text: string) {
  const m = text.trim().match(/^(?:ssh\s+)?(?:([^@\s]+)@)?(\[[^\]]+\]|[^:\s]+)(?::(\d{1,5}))?$/);
  if (!m) return toast("Use the form user@host or user@host:port", "error");
  const username = m[1] ?? "root";
  const host = m[2].startsWith("[") && m[2].endsWith("]") ? m[2].slice(1, -1) : m[2];
  const port = m[3] ? Number(m[3]) : 22;
  if (!host || !Number.isInteger(port) || port < 1 || port > 65535) {
    return toast("Port must be between 1 and 65535", "error");
  }
  const saved = library.sessions.find((s) => s.kind === "ssh" && s.host === host && s.port === port && s.username === username);
  let cfg = saved;
  if (!cfg) {
    cfg = { id: uid(), name: `${username}@${host}`, folder: "Quick connect", kind: "ssh", host, port, username, auth: "password", key_path: null, jump_host_id: null, startup_command: null, local_shell: null };
    library.sessions.push(cfg);
    void saveLibrary();
  }
  void openSession(cfg);
}

// ------------------------------------------------------------------ layout

function setupSidebarResize() {
  const side = $("#sidebar");
  const saved = parseInt(localStorage.getItem("sidebar-w") ?? "", 10);
  if (saved) side.style.width = saved + "px";
  const handle = $("#resizer");
  handle.addEventListener("mousedown", (e) => {
    e.preventDefault();
    const startX = e.clientX;
    const startW = side.offsetWidth;
    document.body.classList.add("resizing");
    const move = (ev: MouseEvent) => {
      side.style.width = Math.max(180, Math.min(window.innerWidth * 0.6, startW + ev.clientX - startX)) + "px";
    };
    const up = () => {
      document.body.classList.remove("resizing");
      localStorage.setItem("sidebar-w", String(side.offsetWidth));
      window.removeEventListener("mousemove", move);
      window.removeEventListener("mouseup", up);
      activeTab?.panes.forEach((p) => p.fit.fit());
    };
    window.addEventListener("mousemove", move);
    window.addEventListener("mouseup", up);
  });
}

async function setupDragDrop() {
  try {
    await getCurrentWebview().onDragDropEvent((event) => {
      const p = event.payload;
      const ratio = window.devicePixelRatio || 1;
      if (p.type === "enter" || p.type === "over") {
        if (!sftp.hasSession()) return;
        if (sidebarMode !== "sftp") setSidebar("sftp");
        sftp.dragOver(p.position.x / ratio, p.position.y / ratio);
      } else if (p.type === "drop") {
        if (!sftp.hasSession()) {
          sftp.dragLeave();
          return toast("Focus an SSH session to upload files to it", "error");
        }
        sftp.dropFiles(p.paths, p.position.x / ratio, p.position.y / ratio);
      } else sftp.dragLeave();
    });
  } catch {
    /* not running inside Tauri */
  }
}

// ------------------------------------------------------------------ boot

let appVersion = "";

// ------------------------------------------------------------------ menu bar

function zoom(step: number) {
  const size = step === 0 ? 14 : Math.max(8, Math.min(32, settings().fontSize + step));
  updateSettings({ fontSize: size });
}

function toggleSidebar() {
  const hidden = $("#sidebar").style.display === "none";
  $("#sidebar").style.display = hidden ? "" : "none";
  $("#resizer").style.display = hidden ? "" : "none";
  requestAnimationFrame(() => activeTab?.panes.forEach((p) => p.fit.fit()));
  updateStatusBar();
}

async function toggleFullscreen() {
  try {
    const { getCurrentWindow } = await import("@tauri-apps/api/window");
    const w = getCurrentWindow();
    await w.setFullscreen(!(await w.isFullscreen()));
  } catch (e) {
    toast(errText(e), "error");
  }
}

function focusedTerm(): Terminal | null {
  return activeTab && !activeTab.editor && !activeTab.tool ? focusedPane?.term ?? null : null;
}

/** A dialog with just a Close button. */
function infoDialog(title: string, body: HTMLElement) {
  modal(title, body, () => true, "Close");
  document.querySelector(".backdrop:last-child .actions button:not(.primary)")?.remove();
}

function showShortcuts() {
  const rows: [string, string][] = [
    ["Ctrl+Shift+T", "New local shell"],
    ["Ctrl+Shift+N", "New saved session"],
    ["Ctrl+Shift+Q", "Quick connect"],
    ["Ctrl+Shift+L", "Filter saved sessions"],
    ["Ctrl+Shift+D", "Split the current pane"],
    ["Ctrl+Shift+W", "Close tab"],
    ["Ctrl+Tab / Ctrl+Shift+Tab", "Next / previous tab"],
    ["Ctrl+C (with a selection) or Ctrl+Shift+C", "Copy"],
    ["Ctrl+V, Ctrl+Shift+V or right-click", "Paste"],
    ["Ctrl+Shift+F", "Find in terminal"],
    ["Ctrl+Shift+S", "Save terminal output to a text file"],
    ["Ctrl+= / Ctrl+- / Ctrl+0", "Bigger / smaller / normal text"],
    ["Ctrl+Shift+B", "Show or hide the sidebar"],
    ["Ctrl+,", "Settings"],
    ["F11", "Full screen"],
    ["Tap Alt (or Alt+F/E/V/T/H outside a terminal)", "Open the menus — then arrows, Enter, Esc"],
    ["Ctrl+S", "Save (in the file editor)"],
    ["F2 / Delete / F5", "Rename / delete / refresh (SFTP list)"],
  ];
  const body = el("div", "shortcuts");
  for (const [k, d] of rows) body.append(el("kbd", "", k), el("span", "", d));
  infoDialog("Keyboard shortcuts", body);
}

function showAbout() {
  const body = el("div", "about");
  body.append(
    el("div", "about-name", "HubTerm"),
    el("div", "dim", `Version ${appVersion || "dev"} · ${navigator.userAgent.includes("ARM64") || navigator.userAgent.includes("aarch64") ? "ARM64" : "Windows"}`),
    el("p", "", "Terminal, SSH, SFTP, tunnels and keys in one window."),
    el("p", "dim", "Built with Tauri, xterm.js, russh, CodeMirror and Material Design Icons (Pictogrammers)."),
  );
  infoDialog("About HubTerm", body);
}

function buildMenus(shellSelect: HTMLSelectElement): MenuBar {
  const noTerm = () => !focusedTerm();
  return new MenuBar($("#menubar"), [
    {
      label: "File",
      key: "F",
      items: [
        { label: "New session…", shortcut: "Ctrl+Shift+N", run: () => editSession(null) },
        { label: "New local shell", shortcut: "Ctrl+Shift+T", run: () => void openLocal(shellSelect.value || null) },
        { label: "New folder…", run: () => void newFolder() },
        { label: "Quick connect…", shortcut: "Ctrl+Shift+Q", run: () => $("#quick-input").focus() },
        "-",
        { label: "Import from MobaXterm…", run: () => void importMobaXterm(libraryDeps) },
        { label: "Import from a HubTerm file…", run: () => void importFile(libraryDeps) },
        { label: "Export all sessions…", run: () => void exportSessions(libraryDeps) },
        { label: "Restore a backup…", run: () => void restoreBackup(libraryDeps) },
        { label: "Back up everything now", run: () => void backupNow() },
        { label: "Restore from a backup file…", run: () => void restoreFromFile() },
        "-",
        { label: "Settings…", shortcut: "Ctrl+,", run: () => openTool("settings") },
        "-",
        { label: "Close tab", shortcut: "Ctrl+Shift+W", disabled: () => !activeTab, run: () => activeTab && void closeTab(activeTab) },
        {
          label: "Exit",
          run: async () => {
            const { getCurrentWindow } = await import("@tauri-apps/api/window");
            await getCurrentWindow().close();
          },
        },
      ],
    },
    {
      label: "Edit",
      key: "E",
      items: [
        { label: "Copy", shortcut: "Ctrl+Shift+C", disabled: () => !focusedTerm()?.hasSelection(), run: () => void copyText(focusedTerm()?.getSelection() ?? "") },
        { label: "Paste", shortcut: "Ctrl+V", disabled: noTerm, run: () => void readClipboard().then((t) => focusedTerm()?.paste(t)) },
        { label: "Select all", disabled: noTerm, run: () => focusedTerm()?.selectAll() },
        "-",
        { label: "Find in terminal…", shortcut: "Ctrl+Shift+F", disabled: noTerm, run: () => focusedPane && openSearch(focusedPane) },
        { label: "Clear scrollback", disabled: noTerm, run: () => focusedTerm()?.clear() },
        "-",
        { label: "Save output to text file…", shortcut: "Ctrl+Shift+S", disabled: noTerm, run: () => focusedPane && void saveOutput(focusedPane) },
        { label: "Copy all output", disabled: noTerm, run: () => focusedPane && void copyText(terminalText(focusedPane.term)).then((ok) => ok && toast("Output copied")) },
      ],
    },
    {
      label: "View",
      key: "V",
      items: [
        { label: "Sessions panel", checked: () => sidebarMode === "sessions" && $("#sidebar").style.display !== "none", run: () => (($("#sidebar").style.display = ""), ($("#resizer").style.display = ""), setSidebar("sessions")) },
        { label: "SFTP panel", checked: () => sidebarMode === "sftp" && $("#sidebar").style.display !== "none", run: () => (($("#sidebar").style.display = ""), ($("#resizer").style.display = ""), setSidebar("sftp")) },
        { label: "Show sidebar", shortcut: "Ctrl+Shift+B", checked: () => $("#sidebar").style.display !== "none", run: toggleSidebar },
        "-",
        { label: "Split pane", shortcut: "Ctrl+Shift+D", disabled: noTerm, run: () => void splitActive() },
        { label: "Change split direction", disabled: () => !activeTab || activeTab.panes.length < 2, run: () => $("#btn-orient").click() },
        "-",
        { label: "Bigger text", shortcut: "Ctrl+=", run: () => zoom(1) },
        { label: "Smaller text", shortcut: "Ctrl+-", run: () => zoom(-1) },
        { label: "Normal text size", shortcut: "Ctrl+0", run: () => zoom(0) },
        "-",
        { label: "Light theme", checked: () => settings().uiTheme === "light", run: () => updateSettings({ uiTheme: settings().uiTheme === "light" ? "dark" : "light" }) },
        { label: "Full screen", shortcut: "F11", run: () => void toggleFullscreen() },
      ],
    },
    {
      label: "Tools",
      key: "T",
      items: [
        { label: "SSH tunnels", run: () => openTool("tunnels") },
        { label: "SSH keys", run: () => openTool("keys") },
        "-",
        { label: "Multi-exec (type into every terminal)", checked: () => multiExec, run: () => $("#btn-multi").click() },
        { label: "Output highlighting", checked: () => settings().highlightEnabled, run: () => updateSettings({ highlightEnabled: !settings().highlightEnabled }) },
        "-",
        {
          label: "Bitwarden: unlock / lock",
          checked: () => $("#btn-bw").classList.contains("on"),
          run: () => ($("#btn-bw").style.display !== "none" ? $("#btn-bw").click() : void ensureBitwarden()),
        },
        "-",
        { label: "Settings…", shortcut: "Ctrl+,", run: () => openTool("settings") },
      ],
    },
    {
      label: "Help",
      key: "H",
      items: [
        { label: "Keyboard shortcuts", run: showShortcuts },
        { label: "About HubTerm", run: showAbout },
      ],
    },
  ]);
}

let menuBar: MenuBar;

function applySettingsToTerminals() {
  const st = settings();
  RULES = buildRules(st);
  highlightOn = st.highlightEnabled;
  $("#btn-hl").classList.toggle("on", highlightOn);
  for (const p of allPanes()) {
    p.term.options.fontFamily = st.fontFamily;
    p.term.options.fontSize = st.fontSize;
    p.term.options.lineHeight = st.lineHeight;
    p.term.options.cursorStyle = st.cursorStyle;
    p.term.options.cursorBlink = st.cursorBlink;
    p.term.options.scrollback = st.scrollback;
    p.term.options.theme = termTheme();
    (p.el.querySelector(".term") as HTMLElement).style.background = termTheme().background ?? "";
  }
  requestAnimationFrame(() => activeTab?.panes.forEach((p) => p.fit.fit()));
  updateStatusBar();
}

async function boot() {
  await loadSettings();
  RULES = buildRules(settings());
  highlightOn = settings().highlightEnabled;
  onSettingsChange(applySettingsToTerminals);
  try {
    const { getVersion } = await import("@tauri-apps/api/app");
    appVersion = await getVersion();
  } catch {
    appVersion = "";
  }
  try {
    library = await invoke<Library>("library_get");
    library.tunnels ??= [];
    shells = await invoke<ShellInfo[]>("shells_list");
  } catch (e) {
    toast("Backend not reachable: " + errText(e), "error");
  }
  const shellSelect = $<HTMLSelectElement>("#shell-select");
  for (const s of shells) {
    const o = document.createElement("option");
    o.value = s.id;
    o.textContent = s.name;
    shellSelect.appendChild(o);
  }
  menuBar = buildMenus(shellSelect);
  void initAutoBackup(async () => {
    library = await invoke<Library>("library_get");
    library.tunnels ??= [];
    renderTree();
    tunnelsView?.render();
  });
  shellSelect.value = settings().defaultShell ?? shells[0]?.id ?? "";
  if (!shellSelect.value && shells[0]) shellSelect.value = shells[0].id;
  // Taskbar right-click menu: a click while HubTerm runs arrives as an event; the action it was
  // started with is collected once.
  void listen<LaunchAction>("launch-action", (ev) => void runLaunchAction(ev.payload));
  invoke<LaunchAction | null>("launch_action_take")
    .then((a) => a && setTimeout(() => void runLaunchAction(a), 200))
    .catch(() => {});
  shellSelect.addEventListener("change", () => updateSettings({ defaultShell: shellSelect.value }));
  onSettingsChange((st) => {
    if (st.defaultShell && shells.some((x) => x.id === st.defaultShell)) shellSelect.value = st.defaultShell;
  });

  await listen<{ id: string; data: string }>("term-data", (ev) => {
    const bytes = fromB64(ev.payload.data);
    const pane = panesByBackend.get(ev.payload.id);
    if (pane) writeToPane(pane, bytes);
    else {
      const arr = earlyData.get(ev.payload.id) ?? [];
      arr.push(bytes);
      earlyData.set(ev.payload.id, arr);
    }
    const pending = pendingShellCmd.get(ev.payload.id);
    if (pending) {
      clearTimeout(pending.timer);
      pendingShellCmd.delete(ev.payload.id);
      setTimeout(() => {
        if (panesByBackend.get(ev.payload.id)?.alive) {
          void invoke("term_write", { id: ev.payload.id, data: toB64(enc.encode(pending.cmd + "\r")) });
        }
      }, 250);
    }
  });
  await listen<string>("ssh-ready", (ev) => {
    const pane = panesByBackend.get(ev.payload);
    if (!pane) {
      readyEarly.add(ev.payload);
      return;
    }
    markPaneReady(pane);
  });
  await listen<{ id: string; reason: string | null }>("term-closed", (ev) => {
    const pending = pendingShellCmd.get(ev.payload.id);
    if (pending) {
      clearTimeout(pending.timer);
      pendingShellCmd.delete(ev.payload.id);
    }
    const pane = panesByBackend.get(ev.payload.id);
    if (!pane) {
      earlyClosed.set(ev.payload.id, ev.payload.reason);
      return;
    }
    handlePaneClosed(pane, ev.payload.reason);
  });
  await listen<TransferEvent>("sftp-transfer", (ev) => sftp.onTransfer(ev.payload));
  await listen<HostKeyPrompt>("host-key-prompt", (ev) => askHostKey(ev.payload));
  await listen<TunnelStatus>("tunnel-status", (ev) => {
    const st = ev.payload;
    if (st.id.startsWith("rdp-")) return;
    if (st.state === "running" || st.state === "reconnecting" || st.state === "starting") runningTunnels.add(st.id);
    else runningTunnels.delete(st.id);
    setTunnelBadge(runningTunnels.size);
    if (tunnelsView) tunnelsView.onStatus(st);
    else {
      pendingTunnelStatus.set(st.id, st);
      if (st.state === "error") toast(`Tunnel failed: ${st.message}`, "error");
    }
  });
  $("#btn-tunnels").addEventListener("click", () => openTool("tunnels"));
  $("#btn-keys").addEventListener("click", () => openTool("keys"));
  $("#btn-settings").addEventListener("click", () => openTool("settings"));

  $("#btn-new").addEventListener("click", () => editSession(null));
  $("#btn-local").addEventListener("click", () => void openLocal(shellSelect.value || null));
  $("#welcome-local").addEventListener("click", () => void openLocal(shellSelect.value || null));
  $("#welcome-new").addEventListener("click", () => editSession(null));
  $("#welcome-quick").addEventListener("click", () => $<HTMLInputElement>("#quick-input").focus());
  $("#welcome-moba").addEventListener("click", () => void importMobaXterm(libraryDeps));
  $("#btn-folder").addEventListener("click", () => void newFolder());
  $("#btn-libmenu").addEventListener("click", (e) => libraryMenu(e));
  $("#btn-split").addEventListener("click", () => void splitActive());
  $("#btn-orient").addEventListener("click", () => {
    if (!activeTab || activeTab.editor || activeTab.tool) return;
    activeTab.dir = activeTab.dir === "row" ? "column" : "row";
    activeTab.view.style.flexDirection = activeTab.dir;
    requestAnimationFrame(() => activeTab?.panes.forEach((p) => p.fit.fit()));
  });
  const filterInput = $<HTMLInputElement>("#tree-filter");
  filterInput.addEventListener("input", () => {
    treeFilter = filterInput.value;
    renderTree();
  });
  filterInput.addEventListener("keydown", (e) => {
    if (e.key === "Escape" && filterInput.value) {
      e.preventDefault();
      filterInput.value = "";
      treeFilter = "";
      renderTree();
    }
  });
  const multiBtn = $("#btn-multi");
  const toggleMulti = () => {
    multiExec = !multiExec;
    multiBtn.classList.toggle("on", multiExec);
    document.body.classList.toggle("multi", multiExec);
    updateStatusBar();
    toast(multiExec ? "Multi-exec ON: keystrokes go to every open terminal" : "Multi-exec off");
  };
  multiBtn.addEventListener("click", toggleMulti);
  $("#sb-multi").addEventListener("click", toggleMulti);
  $("#sb-tunnels").addEventListener("click", () => openTool("tunnels"));
  $("#sb-hl").addEventListener("click", () => updateSettings({ highlightEnabled: !settings().highlightEnabled }));
  $("#sb-theme").addEventListener("click", () => updateSettings({ uiTheme: settings().uiTheme === "light" ? "dark" : "light" }));
  const hlBtn = $("#btn-hl");
  hlBtn.classList.toggle("on", highlightOn);
  hlBtn.addEventListener("click", () => {
    updateSettings({ highlightEnabled: !settings().highlightEnabled });
  });
  $("#quick").addEventListener("submit", (e) => {
    e.preventDefault();
    const i = $<HTMLInputElement>("#quick-input");
    if (i.value.trim()) quickConnect(i.value);
    i.value = "";
  });
  $("#side-sessions").addEventListener("click", () => setSidebar("sessions"));
  $("#side-sftp").addEventListener("click", () => setSidebar("sftp"));

  try {
    const { getCurrentWindow } = await import("@tauri-apps/api/window");
    let askingClose = false;
    await getCurrentWindow().onCloseRequested(async (event) => {
      const live = allPanes().filter((p) => p.alive && p.cfgId).length;
      const dirty = tabs.filter((t) => t.editor?.editor.isDirty()).length;
      const needLiveConfirm = live > 0 && settings().confirmCloseLive;
      if (!needLiveConfirm && !dirty) return;
      if (askingClose) {
        event.preventDefault();
        return;
      }
      askingClose = true;
      const parts: string[] = [];
      if (needLiveConfirm) parts.push(`${live} SSH session${live === 1 ? " is" : "s are"} still connected`);
      if (dirty) parts.push(`${dirty} edited file${dirty === 1 ? " has" : "s have"} unsaved changes`);
      const ok = await askConfirm("Exit HubTerm", `${parts.join(" and ")}. Close HubTerm anyway?`, "Exit");
      askingClose = false;
      if (!ok) event.preventDefault();
    });
  } catch {
    /* outside Tauri */
  }

  window.addEventListener("keydown", (e) => {
    if (menuBar.isOpen()) return;
    const mod = e.ctrlKey || e.metaKey;
    if (mod && e.key === "Tab" && tabs.length > 1) {
      e.preventDefault();
      const i = activeTab ? tabs.indexOf(activeTab) : 0;
      activate(tabs[(i + (e.shiftKey ? -1 : 1) + tabs.length) % tabs.length]);
      return;
    }
    if (e.key === "F11") return (e.preventDefault(), void toggleFullscreen());
    if (mod && !e.shiftKey && !e.altKey) {
      if (e.key === ",") return (e.preventDefault(), openTool("settings"));
      if (e.key === "=" || e.key === "+") return (e.preventDefault(), zoom(1));
      if (e.key === "-") return (e.preventDefault(), zoom(-1));
      if (e.key === "0") return (e.preventDefault(), zoom(0));
    }
    if (!mod || !e.shiftKey) return;
    const k = e.key.toLowerCase();
    if (k === "t") (e.preventDefault(), void openLocal(shellSelect.value || null));
    else if (k === "n") (e.preventDefault(), editSession(null));
    else if (k === "d") (e.preventDefault(), void splitActive());
    else if (k === "w" && activeTab) (e.preventDefault(), void closeTab(activeTab));
    else if (k === "b") (e.preventDefault(), toggleSidebar());
    else if (k === "q") (e.preventDefault(), $("#quick-input").focus());
    else if (k === "l") {
      e.preventDefault();
      $("#sidebar").style.display = "";
      $("#resizer").style.display = "";
      setSidebar("sessions");
      filterInput.focus();
      filterInput.select();
    } else if (k === "s" && focusedTerm() && focusedPane) (e.preventDefault(), void saveOutput(focusedPane));
  });
  window.addEventListener("contextmenu", (e) => {
    if ((e.target as HTMLElement).closest(".term")) {
      // Right-click in a terminal pastes, like PuTTY/MobaXterm (can be turned off in Settings).
      if (!settings().rightClickPaste) return;
      e.preventDefault();
      if (focusedPane) readClipboard().then((t) => focusedPane?.term.paste(t)).catch(() => {});
    } else if (!(e.target as HTMLElement).closest("input, textarea, .cm-editor")) e.preventDefault();
  });

  setSecretHooks({
    runInShell: (command) => {
      void (async () => {
        const shell = shells.find((s) => s.id === "pwsh") ?? shells.find((s) => s.id === "powershell") ?? shells[0];
        // Typed into the shell this opened — never whichever tab happens to have focus later.
        const id = await openLocal(shell?.id ?? null);
        if (!id) return;
        const timer = window.setTimeout(() => {
          pendingShellCmd.delete(id);
          if (panesByBackend.get(id)?.alive) void invoke("term_write", { id, data: toB64(enc.encode(command + "\r")) });
        }, 1800);
        pendingShellCmd.set(id, { cmd: command, timer });
      })();
    },
  });
  void initBitwardenBadge();
  setupSidebarResize();
  await setupDragDrop();
  setSidebar("sessions");
  renderTree();
  renderTabs();
  updateStatusBar();
}

window.open = () => null;
void boot();
