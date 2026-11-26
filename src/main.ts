import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import { SearchAddon } from "@xterm/addon-search";
import { WebLinksAddon } from "@xterm/addon-web-links";
import "@xterm/xterm/css/xterm.css";
import "./style.css";

// ------------------------------------------------------------------ types

interface SessionConfig {
  id: string;
  name: string;
  folder: string;
  kind: "ssh" | "local";
  host: string;
  port: number;
  username: string;
  auth: "password" | "key";
  key_path: string | null;
  jump_host_id: string | null;
  startup_command: string | null;
  local_shell: string | null;
}
interface Library {
  folders: string[];
  sessions: SessionConfig[];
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
  secrets: Record<string, string>;
  decoder: TextDecoder;
}
interface Tab {
  id: string;
  panes: Pane[];
  dir: "row" | "column";
  view: HTMLElement;
  bar: HTMLElement;
}

// ------------------------------------------------------------------ state

let library: Library = { folders: [], sessions: [] };
let shells: ShellInfo[] = [];
const tabs: Tab[] = [];
let activeTab: Tab | null = null;
let focusedPane: Pane | null = null;
const panesByBackend = new Map<string, Pane>();
const earlyData = new Map<string, Uint8Array[]>();
let multiExec = false;
let highlightOn = localStorage.getItem("hl") !== "off";
const collapsed = new Set<string>(JSON.parse(localStorage.getItem("collapsed") ?? "[]"));

const $ = <T extends HTMLElement>(sel: string) => document.querySelector(sel) as T;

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
function toast(msg: string) {
  const t = document.createElement("div");
  t.className = "toast";
  t.textContent = msg;
  document.body.appendChild(t);
  setTimeout(() => t.remove(), 3500);
}
function errText(e: unknown): string {
  return typeof e === "string" ? e : e instanceof Error ? e.message : JSON.stringify(e);
}

async function saveLibrary() {
  try {
    await invoke("library_save", { library });
  } catch (e) {
    toast("Could not save sessions: " + errText(e));
  }
  renderTree();
}

// ------------------------------------------------------- output highlighting

const RULES: { re: RegExp; sgr: string }[] = [
  { re: /\b(error|errors|fatal|failed|failure|exception|panic|denied|refused|critical|segfault)\b/gi, sgr: "1;31" },
  { re: /\b(warn|warning|deprecated|timeout|timed out)\b/gi, sgr: "33" },
  { re: /\b(success|successful|succeeded|passed|ok|done|started|listening)\b/gi, sgr: "32" },
];
// Split into escape sequences (left untouched) and plain text (highlighted).
const ESC_SPLIT = /(\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[()][A-Za-z0-9]|\x1b.)/;
function highlight(text: string): string {
  if (!highlightOn) return text;
  return text
    .split(ESC_SPLIT)
    .map((part, i) => {
      if (i % 2 === 1 || part.length === 0) return part;
      let out = part;
      for (const r of RULES) out = out.replace(r.re, (m) => `\x1b[${r.sgr}m${m}\x1b[22;39m`);
      return out;
    })
    .join("");
}

// -------------------------------------------------------------- terminals

function writeToPane(pane: Pane, bytes: Uint8Array) {
  if (!highlightOn) {
    pane.term.write(bytes);
    return;
  }
  pane.term.write(highlight(pane.decoder.decode(bytes, { stream: true })));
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

function createPane(tab: Tab, backendId: string, title: string, cfgId: string | null, secrets: Record<string, string>): Pane {
  const el = document.createElement("div");
  el.className = "pane";
  el.innerHTML = `<div class="pane-head"><span class="pane-title"></span><span class="x" title="Close pane">✕</span></div><div class="term"></div>`;
  (el.querySelector(".pane-title") as HTMLElement).textContent = title;

  const term = new Terminal({
    fontFamily: '"Cascadia Mono", Consolas, "Courier New", monospace',
    fontSize: 14,
    cursorBlink: true,
    scrollback: 10000,
    allowProposedApi: true,
    theme: { background: "#0b0e13", foreground: "#d6dde8", cursor: "#5eead4", selectionBackground: "#2a4a52" },
  });
  const fit = new FitAddon();
  const search = new SearchAddon();
  term.loadAddon(fit);
  term.loadAddon(search);
  term.loadAddon(new WebLinksAddon());

  const pane: Pane = { backendId, cfgId, title, term, fit, search, el, alive: true, secrets, decoder: new TextDecoder() };

  term.attachCustomKeyEventHandler((e) => {
    if (e.type !== "keydown") return true;
    const mod = e.ctrlKey || e.metaKey;
    if (mod && !e.shiftKey && e.key === "c" && term.hasSelection()) {
      navigator.clipboard.writeText(term.getSelection());
      return false;
    }
    if (mod && e.key.toLowerCase() === "c" && e.shiftKey) {
      navigator.clipboard.writeText(term.getSelection());
      return false;
    }
    if (mod && e.key.toLowerCase() === "v") {
      navigator.clipboard.readText().then((t) => term.paste(t)).catch(() => {});
      return false;
    }
    if (mod && e.shiftKey && e.key.toLowerCase() === "f") {
      openSearch(pane);
      return false;
    }
    // Let app-level shortcuts through to the window handler.
    if (mod && e.shiftKey && ["t", "n", "d"].includes(e.key.toLowerCase())) return false;
    return true;
  });

  term.onData((data) => {
    if (!pane.alive) {
      if (data === "\r") void reconnect(tab, pane);
      return;
    }
    sendInput(pane, data);
  });
  term.onResize(({ cols, rows }) => {
    if (pane.alive) invoke("term_resize", { id: pane.backendId, cols, rows }).catch(() => {});
  });
  el.addEventListener("mousedown", () => setFocus(pane));
  (el.querySelector(".x") as HTMLElement).addEventListener("click", () => closePane(tab, pane));

  new ResizeObserver(() => {
    if (el.offsetWidth > 0) {
      try {
        fit.fit();
      } catch {
        /* not laid out yet */
      }
    }
  }).observe(el.querySelector(".term") as HTMLElement);

  tab.panes.push(pane);
  tab.view.appendChild(el);
  term.open(el.querySelector(".term") as HTMLElement);
  panesByBackend.set(backendId, pane);

  for (const chunk of earlyData.get(backendId) ?? []) writeToPane(pane, chunk);
  earlyData.delete(backendId);
  setFocus(pane);
  requestAnimationFrame(() => fit.fit());
  return pane;
}

function setFocus(pane: Pane) {
  focusedPane = pane;
  for (const p of allPanes()) p.el.classList.toggle("focus", p === pane && (activeTab?.panes.length ?? 0) > 1);
  pane.term.focus();
}

function closePane(tab: Tab, pane: Pane) {
  invoke("term_close", { id: pane.backendId }).catch(() => {});
  panesByBackend.delete(pane.backendId);
  pane.term.dispose();
  pane.el.remove();
  tab.panes = tab.panes.filter((p) => p !== pane);
  if (focusedPane === pane) focusedPane = null;
  if (tab.panes.length === 0) closeTab(tab);
  else {
    setFocus(tab.panes[tab.panes.length - 1]);
    renderTree();
  }
}

// ------------------------------------------------------------------- tabs

function newTab(): Tab {
  const view = document.createElement("div");
  view.className = "view";
  $("#views").appendChild(view);
  const tab: Tab = { id: uid(), panes: [], dir: "row", view, bar: document.createElement("div") };
  tabs.push(tab);
  return tab;
}

function activate(tab: Tab) {
  activeTab = tab;
  for (const t of tabs) {
    t.view.classList.toggle("active", t === tab);
    t.view.style.flexDirection = t.dir;
  }
  renderTabs();
  $("#empty").style.display = tabs.length ? "none" : "flex";
  requestAnimationFrame(() => {
    tab.panes.forEach((p) => p.fit.fit());
    const p = tab.panes.includes(focusedPane as Pane) ? (focusedPane as Pane) : tab.panes[0];
    if (p) setFocus(p);
  });
}

function closeTab(tab: Tab) {
  for (const p of tab.panes) {
    invoke("term_close", { id: p.backendId }).catch(() => {});
    panesByBackend.delete(p.backendId);
    p.term.dispose();
  }
  tab.view.remove();
  const i = tabs.indexOf(tab);
  tabs.splice(i, 1);
  if (activeTab === tab) activeTab = null;
  if (tabs.length) activate(tabs[Math.min(i, tabs.length - 1)]);
  else {
    renderTabs();
    $("#empty").style.display = "flex";
  }
  renderTree();
}

function renderTabs() {
  const bar = $("#tabs");
  bar.innerHTML = "";
  for (const t of tabs) {
    const el = document.createElement("div");
    el.className = "tab" + (t === activeTab ? " active" : "");
    const title = t.panes.map((p) => p.title).join(" | ") || "…";
    el.innerHTML = `<span></span><span class="x" title="Close tab">✕</span>`;
    (el.firstElementChild as HTMLElement).textContent = title;
    el.addEventListener("click", () => activate(t));
    el.addEventListener("auxclick", (e) => e.button === 1 && closeTab(t));
    (el.querySelector(".x") as HTMLElement).addEventListener("click", (e) => {
      e.stopPropagation();
      closeTab(t);
    });
    bar.appendChild(el);
  }
}

// --------------------------------------------------------- opening sessions

function dims(): { cols: number; rows: number } {
  return { cols: 120, rows: 30 }; // corrected by FitAddon right after the pane is laid out
}

async function openLocal(shellId: string | null, tab?: Tab) {
  const { cols, rows } = dims();
  try {
    const id = await invoke<string>("open_local", { shellId, cols, rows });
    const t = tab ?? newTab();
    const name = shells.find((s) => s.id === shellId)?.name ?? shells[0]?.name ?? "Local";
    createPane(t, id, name, null, {});
    activate(t);
    renderTree();
  } catch (e) {
    toast("Could not start shell: " + errText(e));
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

async function openSession(cfg: SessionConfig, tab?: Tab, known?: Record<string, string>) {
  if (cfg.kind === "local") return openLocal(cfg.local_shell, tab);
  let secrets = known;
  if (!secrets) {
    const needed = chainFor(cfg);
    secrets = await askSecrets(needed);
    if (!secrets) return;
  }
  const { cols, rows } = dims();
  try {
    const id = await invoke<string>("open_ssh", { sessionId: cfg.id, secrets, cols, rows });
    const t = tab ?? newTab();
    createPane(t, id, cfg.name || `${cfg.username}@${cfg.host}`, cfg.id, secrets);
    activate(t);
    renderTree();
  } catch (e) {
    toast("Could not connect: " + errText(e));
  }
}

async function reconnect(tab: Tab, pane: Pane) {
  const cfg = library.sessions.find((s) => s.id === pane.cfgId);
  if (!cfg) return;
  const { cols, rows } = dims();
  try {
    pane.term.write("\r\n");
    const id = await invoke<string>("open_ssh", { sessionId: cfg.id, secrets: pane.secrets, cols, rows });
    panesByBackend.delete(pane.backendId);
    pane.backendId = id;
    pane.alive = true;
    pane.el.classList.remove("dead");
    panesByBackend.set(id, pane);
    for (const chunk of earlyData.get(id) ?? []) writeToPane(pane, chunk);
    earlyData.delete(id);
    renderTree();
  } catch (e) {
    toast("Reconnect failed: " + errText(e));
  }
  void tab;
}

async function splitActive() {
  const tab = activeTab;
  const pane = focusedPane;
  if (!tab || !pane) return toast("Open a session first");
  const cfg = library.sessions.find((s) => s.id === pane.cfgId);
  if (cfg) await openSession(cfg, tab, pane.secrets);
  else await openLocal(null, tab);
}

// ------------------------------------------------------------ session tree

function openCount(cfgId: string): number {
  return allPanes().filter((p) => p.alive && p.cfgId === cfgId).length;
}

function renderTree() {
  const root = $("#tree");
  root.innerHTML = "";
  const folderSet = new Set<string>(library.folders);
  for (const s of library.sessions) {
    const parts = s.folder.split("/").filter(Boolean);
    for (let i = 1; i <= parts.length; i++) folderSet.add(parts.slice(0, i).join("/"));
  }
  const build = (parent: HTMLElement, path: string) => {
    const depth = path ? path.split("/").length : 0;
    const subs = [...folderSet].filter((f) => f.split("/").length === depth + 1 && (path === "" || f.startsWith(path + "/"))).sort();
    for (const f of subs) {
      const isCollapsed = collapsed.has(f);
      const row = document.createElement("div");
      row.className = "node folder";
      row.textContent = `${isCollapsed ? "▸" : "▾"} 📁 ${f.split("/").pop()}`;
      row.addEventListener("click", () => {
        if (collapsed.has(f)) collapsed.delete(f);
        else collapsed.add(f);
        localStorage.setItem("collapsed", JSON.stringify([...collapsed]));
        renderTree();
      });
      row.addEventListener("contextmenu", (e) => folderMenu(e, f));
      parent.appendChild(row);
      if (!isCollapsed) {
        const kids = document.createElement("div");
        kids.className = "children";
        parent.appendChild(kids);
        build(kids, f);
      }
    }
    for (const s of library.sessions.filter((x) => x.folder.split("/").filter(Boolean).join("/") === path).sort((a, b) => a.name.localeCompare(b.name))) {
      const row = document.createElement("div");
      const open = openCount(s.id) > 0;
      row.className = "node" + (open ? " open" : "");
      const meta = s.kind === "ssh" ? `${s.username ? s.username + "@" : ""}${s.host}` : "local";
      row.innerHTML = `<span class="dot"></span><span class="nm"></span><span class="meta"></span>`;
      (row.querySelector(".nm") as HTMLElement).textContent = (s.kind === "ssh" ? "🖧 " : "▸ ") + s.name;
      (row.querySelector(".meta") as HTMLElement).textContent = meta;
      row.title = `${s.name} — ${meta} (double-click to connect)`;
      row.addEventListener("dblclick", () => void openSession(s));
      row.addEventListener("contextmenu", (e) => sessionMenu(e, s));
      parent.appendChild(row);
    }
  };
  build(root, "");
  if (!library.sessions.length && !library.folders.length) {
    root.innerHTML = `<div style="padding:10px;color:var(--dim)">No saved sessions yet.<br>Click “＋ Session” or use Quick connect.</div>`;
  }
}

function contextMenu(e: MouseEvent, items: { label: string; danger?: boolean; run: () => void }[]) {
  e.preventDefault();
  document.querySelectorAll(".ctx").forEach((n) => n.remove());
  const m = document.createElement("div");
  m.className = "ctx";
  m.style.left = Math.min(e.clientX, window.innerWidth - 180) + "px";
  m.style.top = Math.min(e.clientY, window.innerHeight - items.length * 30 - 10) + "px";
  for (const it of items) {
    const d = document.createElement("div");
    d.textContent = it.label;
    if (it.danger) d.className = "danger";
    d.addEventListener("click", () => {
      m.remove();
      it.run();
    });
    m.appendChild(d);
  }
  document.body.appendChild(m);
  const close = () => {
    m.remove();
    window.removeEventListener("click", close);
  };
  setTimeout(() => window.addEventListener("click", close), 0);
}

function sessionMenu(e: MouseEvent, s: SessionConfig) {
  contextMenu(e, [
    { label: "Connect", run: () => void openSession(s) },
    { label: "Connect in new split", run: () => (activeTab ? void openSession(s, activeTab) : void openSession(s)) },
    { label: "Edit…", run: () => editSession(s) },
    {
      label: "Duplicate",
      run: () => {
        library.sessions.push({ ...s, id: uid(), name: s.name + " (copy)" });
        void saveLibrary();
      },
    },
    {
      label: "Delete",
      danger: true,
      run: () => {
        if (!confirm(`Delete session “${s.name}”?`)) return;
        library.sessions = library.sessions.filter((x) => x.id !== s.id);
        for (const o of library.sessions) if (o.jump_host_id === s.id) o.jump_host_id = null;
        void saveLibrary();
      },
    },
  ]);
}

function folderMenu(e: MouseEvent, path: string) {
  contextMenu(e, [
    { label: "New session here…", run: () => editSession(null, path) },
    { label: "New subfolder…", run: () => newFolder(path) },
    {
      label: "Delete folder (keeps sessions at root)",
      danger: true,
      run: () => {
        library.folders = library.folders.filter((f) => f !== path && !f.startsWith(path + "/"));
        for (const s of library.sessions) if (s.folder === path || s.folder.startsWith(path + "/")) s.folder = "";
        void saveLibrary();
      },
    },
  ]);
}

function newFolder(parent = "") {
  const name = prompt("Folder name");
  if (!name?.trim()) return;
  const path = [parent, name.trim().replace(/[/\\]/g, "-")].filter(Boolean).join("/");
  if (!library.folders.includes(path)) library.folders.push(path);
  void saveLibrary();
}

// ----------------------------------------------------------------- dialogs

function modal(title: string, body: HTMLElement, onOk: () => boolean | Promise<boolean>, okLabel = "Save"): void {
  const root = $("#modal-root");
  const back = document.createElement("div");
  back.className = "backdrop";
  const box = document.createElement("div");
  box.className = "modal";
  const h = document.createElement("h3");
  h.textContent = title;
  const actions = document.createElement("div");
  actions.className = "actions";
  const cancel = document.createElement("button");
  cancel.textContent = "Cancel";
  const ok = document.createElement("button");
  ok.textContent = okLabel;
  ok.className = "primary";
  actions.append(cancel, ok);
  box.append(h, body, actions);
  back.appendChild(box);
  root.appendChild(back);
  const close = () => back.remove();
  cancel.addEventListener("click", close);
  back.addEventListener("mousedown", (e) => e.target === back && close());
  const submit = async () => {
    if (await onOk()) close();
  };
  ok.addEventListener("click", submit);
  box.addEventListener("keydown", (e) => {
    if (e.key === "Escape") close();
    if (e.key === "Enter" && (e.target as HTMLElement).tagName !== "TEXTAREA") {
      e.preventDefault();
      void submit();
    }
  });
  (box.querySelector("input,select") as HTMLElement | null)?.focus();
}

function field(label: string, input: HTMLElement): HTMLElement {
  const row = document.createElement("div");
  row.className = "row";
  const l = document.createElement("label");
  l.textContent = label;
  row.append(l, input);
  return row;
}
function inp(value = "", type = "text", ph = ""): HTMLInputElement {
  const i = document.createElement("input");
  i.type = type;
  i.value = value;
  i.placeholder = ph;
  i.spellcheck = false;
  return i;
}
function sel(options: [string, string][], value: string): HTMLSelectElement {
  const s = document.createElement("select");
  for (const [v, l] of options) {
    const o = document.createElement("option");
    o.value = v;
    o.textContent = l;
    s.appendChild(o);
  }
  s.value = value;
  return s;
}

function editSession(existing: SessionConfig | null, folder = "") {
  const c: SessionConfig = existing
    ? { ...existing }
    : { id: uid(), name: "", folder, kind: "ssh", host: "", port: 22, username: "", auth: "password", key_path: null, jump_host_id: null, startup_command: null, local_shell: null };
  const body = document.createElement("div");
  const kind = sel([["ssh", "SSH"], ["local", "Local shell"]], c.kind);
  const name = inp(c.name, "text", "e.g. QNAP NAS");
  const folderIn = inp(c.folder, "text", "e.g. Homelab/NAS (optional)");
  const host = inp(c.host, "text", "hostname or IP");
  const port = inp(String(c.port || 22), "number");
  const user = inp(c.username);
  const auth = sel([["password", "Password (asked on connect)"], ["key", "Private key file"]], c.auth);
  const key = inp(c.key_path ?? "", "text", String.raw`C:\Users\you\.ssh\id_ed25519`);
  const jump = sel([["", "None"], ...library.sessions.filter((s) => s.kind === "ssh" && s.id !== c.id).map((s) => [s.id, s.name] as [string, string])], c.jump_host_id ?? "");
  const startup = inp(c.startup_command ?? "", "text", "run after login (optional)");
  const shellSel = sel(shells.map((s) => [s.id, s.name] as [string, string]), c.local_shell ?? shells[0]?.id ?? "");
  const sshRows = [field("Host", host), field("Port", port), field("User", user), field("Auth", auth), field("Key file", key), field("Jump host", jump), field("Startup cmd", startup)];
  const localRows = [field("Shell", shellSel)];
  body.append(field("Type", kind), field("Name", name), field("Folder", folderIn), ...sshRows, ...localRows);
  const sync = () => {
    sshRows.forEach((r) => (r.style.display = kind.value === "ssh" ? "" : "none"));
    localRows.forEach((r) => (r.style.display = kind.value === "local" ? "" : "none"));
    if (kind.value === "ssh") sshRows[4].style.display = auth.value === "key" ? "" : "none";
  };
  kind.addEventListener("change", sync);
  auth.addEventListener("change", sync);
  sync();

  modal(existing ? "Edit session" : "New session", body, () => {
    c.kind = kind.value as "ssh" | "local";
    c.folder = folderIn.value.split(/[/\\]/).map((s) => s.trim()).filter(Boolean).join("/");
    c.host = host.value.trim();
    c.port = parseInt(port.value, 10) || 22;
    c.username = user.value.trim();
    c.auth = auth.value as "password" | "key";
    c.key_path = key.value.trim() || null;
    c.jump_host_id = jump.value || null;
    c.startup_command = startup.value.trim() || null;
    c.local_shell = shellSel.value || null;
    c.name = name.value.trim() || (c.kind === "ssh" ? `${c.username ? c.username + "@" : ""}${c.host}` : "Local shell");
    if (c.kind === "ssh" && (!c.host || !c.username)) {
      toast("Host and user are required for SSH");
      return false;
    }
    if (c.kind === "ssh" && c.auth === "key" && !c.key_path) {
      toast("Choose a key file path");
      return false;
    }
    const i = library.sessions.findIndex((s) => s.id === c.id);
    if (i >= 0) library.sessions[i] = c;
    else library.sessions.push(c);
    void saveLibrary();
    return true;
  });
}

/** Asks for a password / key passphrase for every session in the connection chain that needs one. */
function askSecrets(chain: SessionConfig[]): Promise<Record<string, string> | undefined> {
  return new Promise((resolve) => {
    const body = document.createElement("div");
    const inputs: [SessionConfig, HTMLInputElement][] = [];
    for (const s of chain) {
      const label = s.auth === "password" ? `Password for ${s.username}@${s.host}` : `Passphrase for ${s.name} (blank if none)`;
      const i = inp("", "password");
      inputs.push([s, i]);
      body.appendChild(field(label, i));
    }
    const note = document.createElement("div");
    note.style.cssText = "color:var(--dim);font-size:11px;margin-top:4px";
    note.textContent = "Secrets are used for this connection only and are never written to disk.";
    body.appendChild(note);
    let done = false;
    modal(
      "Connect",
      body,
      () => {
        done = true;
        resolve(Object.fromEntries(inputs.map(([s, i]) => [s.id, i.value])));
        return true;
      },
      "Connect",
    );
    // Resolve undefined if the dialog is dismissed.
    const watcher = new MutationObserver(() => {
      if (!document.body.contains(body)) {
        watcher.disconnect();
        if (!done) resolve(undefined);
      }
    });
    watcher.observe($("#modal-root"), { childList: true, subtree: true });
  });
}

function openSearch(pane: Pane) {
  document.querySelectorAll(".search").forEach((n) => n.remove());
  const box = document.createElement("div");
  box.className = "search";
  const i = inp("", "text", "Find in terminal");
  const prev = document.createElement("button");
  prev.textContent = "↑";
  const next = document.createElement("button");
  next.textContent = "↓";
  const x = document.createElement("button");
  x.textContent = "✕";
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
  const m = text.trim().match(/^(?:([^@\s]+)@)?([^:\s]+)(?::(\d{1,5}))?$/);
  if (!m) return toast("Use the form user@host or user@host:port");
  const username = m[1] ?? "root";
  const host = m[2];
  const port = m[3] ? parseInt(m[3], 10) : 22;
  let cfg = library.sessions.find((s) => s.kind === "ssh" && s.host === host && s.port === port && s.username === username && s.folder === "Quick connect");
  if (!cfg) {
    cfg = { id: uid(), name: `${username}@${host}`, folder: "Quick connect", kind: "ssh", host, port, username, auth: "password", key_path: null, jump_host_id: null, startup_command: null, local_shell: null };
    library.sessions.push(cfg);
    void saveLibrary();
  }
  void openSession(cfg);
}

// ------------------------------------------------------------------ boot

async function boot() {
  try {
    library = await invoke<Library>("library_get");
    shells = await invoke<ShellInfo[]>("shells_list");
  } catch (e) {
    toast("Backend not reachable: " + errText(e));
  }
  const shellSelect = $<HTMLSelectElement>("#shell-select");
  for (const s of shells) {
    const o = document.createElement("option");
    o.value = s.id;
    o.textContent = s.name;
    shellSelect.appendChild(o);
  }
  shellSelect.value = localStorage.getItem("shell") ?? shells[0]?.id ?? "";
  shellSelect.addEventListener("change", () => localStorage.setItem("shell", shellSelect.value));

  await listen<{ id: string; data: string }>("term-data", (ev) => {
    const bytes = fromB64(ev.payload.data);
    const pane = panesByBackend.get(ev.payload.id);
    if (pane) writeToPane(pane, bytes);
    else {
      const arr = earlyData.get(ev.payload.id) ?? [];
      arr.push(bytes);
      earlyData.set(ev.payload.id, arr);
    }
  });
  await listen<{ id: string; reason: string | null }>("term-closed", (ev) => {
    const pane = panesByBackend.get(ev.payload.id);
    if (!pane) return;
    pane.alive = false;
    pane.el.classList.add("dead");
    if (pane.cfgId) pane.term.write("\r\n\x1b[90m[session ended — press Enter to reconnect, or close this pane]\x1b[0m\r\n");
    else pane.term.write("\r\n\x1b[90m[process exited — close this pane]\x1b[0m\r\n");
    renderTree();
  });

  $("#btn-new").addEventListener("click", () => editSession(null));
  $("#btn-local").addEventListener("click", () => void openLocal(shellSelect.value || null));
  $("#btn-folder").addEventListener("click", () => newFolder());
  $("#btn-split").addEventListener("click", () => void splitActive());
  $("#btn-orient").addEventListener("click", () => {
    if (!activeTab) return;
    activeTab.dir = activeTab.dir === "row" ? "column" : "row";
    activeTab.view.style.flexDirection = activeTab.dir;
    requestAnimationFrame(() => activeTab?.panes.forEach((p) => p.fit.fit()));
  });
  const multiBtn = $("#btn-multi");
  multiBtn.addEventListener("click", () => {
    multiExec = !multiExec;
    multiBtn.classList.toggle("on", multiExec);
    toast(multiExec ? "Multi-exec ON: keystrokes go to every open terminal" : "Multi-exec off");
  });
  const hlBtn = $("#btn-hl");
  hlBtn.classList.toggle("on", highlightOn);
  hlBtn.addEventListener("click", () => {
    highlightOn = !highlightOn;
    localStorage.setItem("hl", highlightOn ? "on" : "off");
    hlBtn.classList.toggle("on", highlightOn);
  });
  $("#quick").addEventListener("submit", (e) => {
    e.preventDefault();
    const i = $<HTMLInputElement>("#quick-input");
    if (i.value.trim()) quickConnect(i.value);
    i.value = "";
  });

  window.addEventListener("keydown", (e) => {
    if (!(e.ctrlKey || e.metaKey) || !e.shiftKey) return;
    const k = e.key.toLowerCase();
    if (k === "t") (e.preventDefault(), void openLocal(shellSelect.value || null));
    else if (k === "n") (e.preventDefault(), editSession(null));
    else if (k === "d") (e.preventDefault(), void splitActive());
  });
  window.addEventListener("contextmenu", (e) => {
    if ((e.target as HTMLElement).closest(".term")) {
      e.preventDefault();
      if (focusedPane) navigator.clipboard.readText().then((t) => focusedPane?.term.paste(t)).catch(() => {});
    }
  });

  renderTree();
  renderTabs();
}

void boot();
