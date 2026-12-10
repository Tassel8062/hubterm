// SFTP file browser shown in the left sidebar for the focused SSH session.
import { invoke } from "@tauri-apps/api/core";
import { onSettingsChange, settings, updateSettings } from "./settings";
import { askConfirm, askText, contextMenu, el, errText, humanSize, MenuItem, toast, copyText, staticHtml, tpl } from "./ui";

export interface RemoteEntry {
  name: string;
  path: string;
  is_dir: boolean;
  is_link: boolean;
  size: number;
  mtime: number | null;
  perms: string;
}

export interface TransferEvent {
  transfer_id: string;
  direction: "upload" | "download";
  name: string;
  local_path: string;
  done_bytes: number;
  total_bytes: number;
  finished: boolean;
  error: string | null;
}

interface SessionView {
  label: string;
  ready: boolean;
  cwd: string | null;
  entries: RemoteEntry[];
  error: string | null;
  loading: boolean;
  loadSeq: number;
  selected: Set<string>;
  anchor: string | null;
  cursor: string | null;
}

interface TransferRow {
  ev: TransferEvent;
  backendId: string;
  remoteDir: string | null;
  row: HTMLElement;
}

export interface SftpHost {
  openEditor(backendId: string, path: string): void;
}

function parentOf(path: string): string {
  const t = path.replace(/\/+$/, "");
  const i = t.lastIndexOf("/");
  return i <= 0 ? "/" : t.slice(0, i);
}
function joinPath(dir: string, name: string): string {
  return dir.endsWith("/") ? dir + name : `${dir}/${name}`;
}
function fmtDate(mtime: number | null): string {
  if (!mtime) return "";
  const d = new Date(mtime * 1000);
  const sameYear = d.getFullYear() === new Date().getFullYear();
  return d.toLocaleString(undefined, sameYear ? { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" } : { year: "numeric", month: "short", day: "numeric" });
}
function iconFor(e: RemoteEntry): string {
  if (e.is_dir) return e.is_link ? "📂" : "📁";
  const ext = e.name.toLowerCase().split(".").pop() ?? "";
  if (["log", "txt", "md"].includes(ext)) return "📄";
  if (["conf", "cfg", "ini", "yml", "yaml", "json", "toml", "xml", "env"].includes(ext)) return "⚙️";
  if (["sh", "py", "js", "ts", "rb", "pl", "php"].includes(ext)) return "📜";
  if (["zip", "tar", "gz", "tgz", "7z", "bz2", "xz"].includes(ext)) return "🗜️";
  if (["jpg", "jpeg", "png", "gif", "webp", "bmp", "svg"].includes(ext)) return "🖼️";
  if (["mp4", "mkv", "avi", "mov", "mp3", "flac", "wav"].includes(ext)) return "🎞️";
  return e.is_link ? "🔗" : "📄";
}

export class SftpPanel {
  private sessions = new Map<string, SessionView>();
  private current: string | null = null;
  private showHidden = settings().sftpShowHidden;
  private transfers = new Map<string, TransferRow>();
  private earlyTransfers = new Map<string, TransferEvent>();

  private empty = el("div", "sftp-empty");
  private main = el("div", "sftp-main");
  private hostLabel = el("div", "sftp-host");
  private pathInput = el("input", "sftp-path") as HTMLInputElement;
  private list = el("div", "sftp-list");
  private status = el("div", "sftp-status");
  private drop = el("div", "sftp-drop");
  private transferBox = el("div", "sftp-transfers");
  private hiddenBtn!: HTMLButtonElement;
  private dropTarget: string | null = null;

  constructor(private root: HTMLElement, private host: SftpHost) {
    staticHtml(this.empty, tpl`<div>📂</div><p>Open or focus an SSH session to browse its files here.</p><p class="hint">Files can be dragged in from Windows to upload.</p>`);
    const bar = el("div", "sftp-bar");
    const btn = (label: string, title: string, run: () => void) => {
      const b = el("button", "icon", label);
      b.title = title;
      b.addEventListener("click", run);
      bar.appendChild(b);
      return b;
    };
    btn("⬆", "Parent folder (Backspace)", () => this.cd(parentOf(this.view()?.cwd ?? "/")));
    btn("⌂", "Home folder", () => void this.goHome());
    btn("⟳", "Refresh (F5)", () => void this.refresh());
    btn("＋📁", "New folder", () => void this.newFolder());
    btn("⤒", "Upload files…", () => void this.pickUpload(false));
    this.hiddenBtn = btn("👁", "Show hidden files", () => {
      this.showHidden = !this.showHidden;
      updateSettings({ sftpShowHidden: this.showHidden });
      this.hiddenBtn.classList.toggle("on", this.showHidden);
    onSettingsChange((st) => {
      if (this.showHidden !== st.sftpShowHidden) {
        this.showHidden = st.sftpShowHidden;
        this.hiddenBtn.classList.toggle("on", this.showHidden);
        this.renderList();
      }
    });
      this.renderList();
    });
    this.hiddenBtn.classList.toggle("on", this.showHidden);
    onSettingsChange((st) => {
      if (this.showHidden !== st.sftpShowHidden) {
        this.showHidden = st.sftpShowHidden;
        this.hiddenBtn.classList.toggle("on", this.showHidden);
        this.renderList();
      }
    });

    this.pathInput.spellcheck = false;
    this.pathInput.addEventListener("keydown", (e) => {
      if (e.key === "Enter") {
        e.preventDefault();
        const p = this.pathInput.value.trim();
        if (p) this.cd(p);
      }
      if (e.key === "Escape") this.pathInput.value = this.view()?.cwd ?? "";
    });

    this.list.tabIndex = 0;
    this.list.addEventListener("keydown", (e) => this.onKey(e));
    this.list.addEventListener("contextmenu", (e) => {
      if ((e.target as HTMLElement).closest(".sftp-row")) return;
      this.backgroundMenu(e);
    });
    this.list.addEventListener("mousedown", (e) => {
      if (!(e.target as HTMLElement).closest(".sftp-row")) {
        this.view()?.selected.clear();
        this.paintSelection();
      }
    });
    // Delegated so it still works if rows are re-rendered between the two clicks.
    this.list.addEventListener("dblclick", (e) => {
      const row = (e.target as HTMLElement).closest(".sftp-row") as HTMLElement | null;
      const v = this.view();
      if (!row || !v) return;
      if (row.classList.contains("up")) return this.cd(row.dataset.dir!);
      const entry = v.entries.find((x) => x.path === row.dataset.path);
      if (entry) this.activate(entry);
    });

    staticHtml(this.drop, tpl`<div class="sftp-drop-inner">⤒ Drop to upload<br><span></span></div>`);
    this.main.append(this.hostLabel, bar, this.pathInput, this.list, this.status, this.drop);
    this.root.append(this.empty, this.main, this.transferBox);
    this.render();
  }

  private view(): SessionView | undefined {
    return this.current ? this.sessions.get(this.current) : undefined;
  }

  /** Called whenever the focused pane changes. */
  show(backendId: string | null, label = "", ready = false) {
    if (backendId && !this.sessions.has(backendId)) {
      this.sessions.set(backendId, { label, ready, cwd: null, entries: [], error: null, loading: false, loadSeq: 0, selected: new Set(), anchor: null, cursor: null });
    }
    this.current = backendId;
    const v = this.view();
    if (v && v.ready && v.cwd === null && !v.loading) void this.goHome();
    this.render();
  }

  markReady(backendId: string) {
    const v = this.sessions.get(backendId);
    if (!v) return;
    v.ready = true;
    if (this.current === backendId && v.cwd === null) void this.goHome();
  }

  forget(backendId: string) {
    this.sessions.delete(backendId);
    if (this.current === backendId) {
      this.current = null;
      this.render();
    }
  }

  hasSession(): boolean {
    return !!this.view();
  }

  currentBackend(): string | null {
    return this.current;
  }

  // ------------------------------------------------------------- navigation

  private async goHome() {
    const id = this.current;
    const v = this.view();
    if (!id || !v) return;
    v.loading = true;
    this.render();
    try {
      const home = await invoke<string>("sftp_home", { id });
      await this.load(id, home);
    } catch (e) {
      v.loading = false;
      v.error = errText(e);
      this.render();
    }
  }

  cd(path: string) {
    if (this.current) void this.load(this.current, path);
  }

  async refresh(backendId = this.current) {
    const v = backendId ? this.sessions.get(backendId) : undefined;
    if (backendId && v?.cwd) await this.load(backendId, v.cwd, true);
  }

  private async load(id: string, dir: string, keepSelection = false) {
    const v = this.sessions.get(id);
    if (!v) return;
    const seq = ++v.loadSeq;
    v.loading = true;
    if (id === this.current) this.renderStatus();
    try {
      const entries = await invoke<RemoteEntry[]>("sftp_list", { id, dir });
      if (v.loadSeq !== seq) return;
      v.entries = entries;
      if (!keepSelection || v.cwd !== dir) {
        v.selected.clear();
        v.anchor = null;
        v.cursor = null;
      }
      v.cwd = dir;
      v.error = null;
    } catch (e) {
      if (v.loadSeq !== seq) return;
      if (v.cwd === null) v.error = errText(e);
      else toast(errText(e), "error");
    }
    v.loading = false;
    if (id === this.current) this.render();
  }

  // ---------------------------------------------------------------- render

  private render() {
    const v = this.view();
    this.empty.style.display = v ? "none" : "";
    this.main.style.display = v ? "" : "none";
    if (!v) return;
    this.hostLabel.textContent = v.label;
    this.hostLabel.title = v.label;
    this.pathInput.value = v.cwd ?? "";
    this.renderList();
  }

  private visible(): RemoteEntry[] {
    const v = this.view();
    if (!v) return [];
    return this.showHidden ? v.entries : v.entries.filter((e) => !e.name.startsWith("."));
  }

  private renderStatus() {
    const v = this.view();
    if (!v) return;
    if (v.loading) this.status.textContent = "Loading…";
    else if (v.error) this.status.textContent = "";
    else {
      const items = this.visible();
      const selected = items.filter((e) => v.selected.has(e.path));
      const bytes = (selected.length ? selected : items).filter((e) => !e.is_dir).reduce((a, e) => a + e.size, 0);
      this.status.textContent = selected.length ? `${selected.length} selected · ${humanSize(bytes)}` : `${items.length} items · ${humanSize(bytes)}`;
    }
  }

  private renderList() {
    const v = this.view();
    this.list.replaceChildren();
    this.renderStatus();
    if (!v) return;
    if (!v.ready) {
      this.list.appendChild(el("div", "sftp-msg", "Waiting for the SSH login to finish…"));
      return;
    }
    if (v.error) {
      const m = el("div", "sftp-msg error", v.error);
      const retry = el("button", "", "Retry");
      retry.addEventListener("click", () => {
        v.error = null;
        void (v.cwd ? this.refresh() : this.goHome());
      });
      m.append(el("br"), retry);
      this.list.appendChild(m);
      return;
    }
    if (v.cwd && v.cwd !== "/") {
      const up = el("div", "sftp-row up");
      staticHtml(up, tpl`<span class="ic">↰</span><span class="nm">..</span>`);
      up.dataset.dir = parentOf(v.cwd);
      this.list.appendChild(up);
    }
    for (const e of this.visible()) {
      const row = el("div", "sftp-row" + (v.selected.has(e.path) ? " sel" : "") + (e.name.startsWith(".") ? " hidden" : ""));
      row.dataset.path = e.path;
      if (e.is_dir) row.dataset.dir = e.path;
      const ic = el("span", "ic", iconFor(e));
      const nm = el("span", "nm", e.name);
      const sz = el("span", "sz", e.is_dir ? "" : humanSize(e.size));
      const dt = el("span", "dt", fmtDate(e.mtime));
      row.append(ic, nm, sz, dt);
      row.title = `${e.path}\n${e.perms}${e.is_link ? "  (link)" : ""}${e.is_dir ? "" : "  " + humanSize(e.size)}\n${e.is_dir ? "Double-click to open" : "Double-click to edit"}`;
      row.addEventListener("mousedown", (ev) => {
        if (ev.button === 2 && v.selected.has(e.path)) return;
        this.select(e.path, ev.ctrlKey || ev.metaKey, ev.shiftKey);
      });
      row.addEventListener("contextmenu", (ev) => this.entryMenu(ev, e));
      this.list.appendChild(row);
    }
    if (!this.visible().length) this.list.appendChild(el("div", "sftp-msg", v.entries.length ? "Only hidden files here (click 👁 to show them)." : "Empty folder. Drag files here to upload."));
  }

  private select(path: string, toggle: boolean, range: boolean) {
    const v = this.view();
    if (!v) return;
    if (range && v.anchor) {
      const names = this.visible().map((e) => e.path);
      const a = names.indexOf(v.anchor);
      const b = names.indexOf(path);
      if (a >= 0 && b >= 0) {
        if (!toggle) v.selected.clear();
        for (let i = Math.min(a, b); i <= Math.max(a, b); i++) v.selected.add(names[i]);
      }
      v.cursor = path;
    } else if (toggle) {
      if (v.selected.has(path)) v.selected.delete(path);
      else v.selected.add(path);
      v.anchor = path;
      v.cursor = path;
    } else {
      v.selected = new Set([path]);
      v.anchor = path;
      v.cursor = path;
    }
    this.paintSelection();
    this.list.focus();
  }

  /** Updates highlight + status without rebuilding rows (rebuilding breaks double-click). */
  private paintSelection() {
    const v = this.view();
    if (!v) return;
    this.list.querySelectorAll<HTMLElement>(".sftp-row[data-path]").forEach((r) => r.classList.toggle("sel", v.selected.has(r.dataset.path!)));
    this.renderStatus();
  }

  private selectedEntries(): RemoteEntry[] {
    const v = this.view();
    if (!v) return [];
    return v.entries.filter((e) => v.selected.has(e.path));
  }

  private activate(e: RemoteEntry) {
    if (e.is_dir) this.cd(e.path);
    else if (this.current) this.host.openEditor(this.current, e.path);
  }

  private onKey(e: KeyboardEvent) {
    const v = this.view();
    if (!v) return;
    const items = this.visible();
    const sel = this.selectedEntries();
    if (e.key === "Backspace") {
      e.preventDefault();
      if (v.cwd) this.cd(parentOf(v.cwd));
    } else if (e.key === "Enter" && sel.length === 1) {
      e.preventDefault();
      this.activate(sel[0]);
    } else if (e.key === "Delete" && sel.length) {
      e.preventDefault();
      void this.remove(sel);
    } else if (e.key === "F2" && sel.length === 1) {
      e.preventDefault();
      void this.rename(sel[0]);
    } else if (e.key === "F5") {
      e.preventDefault();
      void this.refresh();
    } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "a") {
      e.preventDefault();
      v.selected = new Set(items.map((x) => x.path));
      this.paintSelection();
    } else if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      const idx = items.findIndex((x) => x.path === (v.cursor ?? v.anchor));
      const base = idx < 0 ? (e.key === "ArrowDown" ? -1 : items.length) : idx;
      const next = items[Math.max(0, Math.min(items.length - 1, base + (e.key === "ArrowDown" ? 1 : -1)))];
      if (next) {
        this.select(next.path, false, e.shiftKey);
        this.list.querySelector<HTMLElement>(`.sftp-row[data-path="${CSS.escape(next.path)}"]`)?.scrollIntoView({ block: "nearest" });
      }
    }
  }

  // ------------------------------------------------------------- operations

  private entryMenu(ev: MouseEvent, e: RemoteEntry) {
    const v = this.view();
    if (!v) return;
    if (!v.selected.has(e.path)) {
      v.selected = new Set([e.path]);
      v.anchor = e.path;
      this.paintSelection();
    }
    const sel = this.selectedEntries();
    const many = sel.length > 1;
    const items: (MenuItem | "-")[] = [];
    if (!many) items.push(e.is_dir ? { label: "Open", run: () => this.cd(e.path) } : { label: "Edit", run: () => this.activate(e) });
    items.push(
      { label: many ? `Download ${sel.length} items` : "Download", run: () => void this.download(sel, null) },
      { label: "Download to…", run: () => void this.downloadTo(sel) },
      "-",
      { label: "Rename…", disabled: many, run: () => void this.rename(e) },
      { label: "Copy path", run: () => void copyText(sel.map((s) => s.path).join("\n")) },
      "-",
      { label: many ? `Delete ${sel.length} items…` : "Delete…", danger: true, run: () => void this.remove(sel) },
    );
    contextMenu(ev, items);
  }

  private backgroundMenu(ev: MouseEvent) {
    contextMenu(ev, [
      { label: "Refresh", run: () => void this.refresh() },
      { label: "New folder…", run: () => void this.newFolder() },
      "-",
      { label: "Upload files…", run: () => void this.pickUpload(false) },
      { label: "Upload folder…", run: () => void this.pickUpload(true) },
      "-",
      { label: "Copy current path", run: () => void copyText(this.view()?.cwd ?? "") },
    ]);
  }

  private async newFolder() {
    const id = this.current;
    const v = this.view();
    if (!id || !v?.cwd) return;
    const name = (await askText("New folder", "Name"))?.trim();
    if (!name) return;
    if (name.includes("/")) return toast("Folder names can't contain /", "error");
    try {
      await invoke("sftp_mkdir", { id, path: joinPath(v.cwd, name) });
      await this.refresh(id);
    } catch (e) {
      toast(errText(e), "error");
    }
  }

  private async rename(e: RemoteEntry) {
    const id = this.current;
    if (!id) return;
    const name = (await askText("Rename", "New name", e.name))?.trim();
    if (!name || name === e.name) return;
    if (name.includes("/")) return toast("Names can't contain /", "error");
    try {
      await invoke("sftp_rename", { id, from: e.path, to: joinPath(parentOf(e.path), name) });
      await this.refresh(id);
    } catch (err) {
      toast(errText(err), "error");
    }
  }

  private async remove(entries: RemoteEntry[]) {
    const id = this.current;
    if (!id || !entries.length) return;
    const dirs = entries.filter((e) => e.is_dir && !e.is_link).length;
    const what = entries.length === 1 ? `“${entries[0].name}”` : `${entries.length} items`;
    const extra = dirs ? "\n\nFolders are deleted with everything inside them." : "";
    if (!(await askConfirm("Delete", `Permanently delete ${what} on the server?${extra}`, "Delete"))) return;
    for (const e of entries) {
      try {
        await invoke("sftp_remove", { id, path: e.path });
      } catch (err) {
        toast(errText(err), "error");
        break;
      }
    }
    await this.refresh(id);
  }

  private async download(entries: RemoteEntry[], localDir: string | null) {
    const id = this.current;
    if (!id || !entries.length) return;
    try {
      const ids = await invoke<string[]>("sftp_download", { id, paths: entries.map((e) => e.path), localDir: localDir ?? settings().downloadDir });
      ids.forEach((tid, i) => this.addTransfer(tid, "download", entries[i].name, id, null));
    } catch (e) {
      toast(errText(e), "error");
    }
  }

  private async downloadTo(entries: RemoteEntry[]) {
    const dir = await invoke<string | null>("pick_folder", { title: "Download to folder", remember: false }).catch(() => null);
    if (dir) await this.download(entries, dir);
  }

  private async pickUpload(folder: boolean) {
    const picked = await invoke<string[]>("upload_pick", { folder }).catch(() => [] as string[]);
    if (!picked.length) return;
    await this.upload(picked, this.view()?.cwd ?? null);
  }

  async upload(localPaths: string[], remoteDir: string | null) {
    const id = this.current;
    if (!id || !remoteDir || !localPaths.length) return;
    try {
      const ids = await invoke<string[]>("sftp_upload", { id, localPaths, remoteDir });
      ids.forEach((tid, i) => this.addTransfer(tid, "upload", localPaths[i].split(/[\\/]/).pop() ?? "", id, remoteDir));
    } catch (e) {
      toast(errText(e), "error");
    }
  }

  // -------------------------------------------------------------- transfers

  private addTransfer(tid: string, direction: "upload" | "download", name: string, backendId: string, remoteDir: string | null) {
    if (this.transfers.has(tid)) return;
    const row = el("div", "xfer");
    const ev: TransferEvent = { transfer_id: tid, direction, name, local_path: "", done_bytes: 0, total_bytes: 0, finished: false, error: null };
    this.transfers.set(tid, { ev, backendId, remoteDir, row });
    this.transferBox.appendChild(row);
    const early = this.earlyTransfers.get(tid);
    if (early) {
      this.earlyTransfers.delete(tid);
      this.onTransfer(early);
    } else {
      this.renderTransfer(tid);
      this.renderTransferHeader();
    }
  }

  onTransfer(ev: TransferEvent) {
    const t = this.transfers.get(ev.transfer_id);
    if (!t) {
      this.earlyTransfers.set(ev.transfer_id, ev);
      return;
    }
    t.ev = ev;
    this.renderTransfer(ev.transfer_id);
    if (ev.finished) {
      this.renderTransferHeader();
      if (!ev.error && ev.direction === "upload") {
        const v = this.sessions.get(t.backendId);
        if (v && v.cwd === t.remoteDir) void this.refresh(t.backendId);
      }
      if (!ev.error) setTimeout(() => this.removeTransfer(ev.transfer_id), ev.direction === "download" ? 20000 : 5000);
    }
  }

  private removeTransfer(tid: string) {
    const t = this.transfers.get(tid);
    if (!t) return;
    t.row.remove();
    this.transfers.delete(tid);
    this.renderTransferHeader();
  }

  private renderTransferHeader() {
    let head = this.transferBox.querySelector(".xfer-head") as HTMLElement | null;
    if (!this.transfers.size) {
      head?.remove();
      return;
    }
    if (!head) {
      head = el("div", "xfer-head");
      this.transferBox.prepend(head);
    }
    const active = [...this.transfers.values()].filter((t) => !t.ev.finished).length;
    head.replaceChildren();
    head.append(el("span", "", active ? `Transfers (${active} active)` : "Transfers"));
    const clear = el("button", "icon", "Clear");
    clear.title = "Clear finished transfers";
    clear.addEventListener("click", () => {
      for (const [tid, t] of this.transfers) if (t.ev.finished) this.removeTransfer(tid);
    });
    head.appendChild(clear);
  }

  private renderTransfer(tid: string) {
    const t = this.transfers.get(tid);
    if (!t) return;
    const { ev, row } = t;
    const pct = ev.total_bytes ? Math.min(100, Math.round((ev.done_bytes / ev.total_bytes) * 100)) : ev.finished ? 100 : 0;
    row.className = "xfer" + (ev.error ? " failed" : ev.finished ? " done" : "");
    row.replaceChildren();
    const top = el("div", "xfer-top");
    top.append(el("span", "xfer-dir", ev.direction === "upload" ? "⤒" : "⤓"), el("span", "xfer-name", ev.name));
    const right = el("span", "xfer-right");
    if (!ev.finished) {
      right.textContent = ev.total_bytes ? `${pct}%` : "…";
      const x = el("button", "icon", "✕");
      x.title = "Cancel";
      x.addEventListener("click", () => void invoke("cancel_transfer", { transferId: tid }));
      right.appendChild(x);
    } else if (ev.error) {
      right.textContent = "failed";
      const x = el("button", "icon", "✕");
      x.addEventListener("click", () => this.removeTransfer(tid));
      right.appendChild(x);
    } else if (ev.direction === "download") {
      const show = el("button", "icon link", "Show in folder");
      show.addEventListener("click", () => void invoke("reveal_path", { path: ev.local_path }).catch((e) => toast(errText(e), "error")));
      right.appendChild(show);
    } else right.textContent = "✓";
    top.appendChild(right);
    row.appendChild(top);
    if (!ev.finished) {
      const bar = el("div", "xfer-bar");
      const fill = el("div", "xfer-fill");
      fill.style.width = pct + "%";
      bar.appendChild(fill);
      row.appendChild(bar);
      if (ev.total_bytes) row.appendChild(el("div", "xfer-sub", `${humanSize(ev.done_bytes)} of ${humanSize(ev.total_bytes)}`));
    } else if (ev.error) row.appendChild(el("div", "xfer-sub", ev.error));
    else if (ev.direction === "download") row.appendChild(el("div", "xfer-sub", ev.local_path));
    row.title = ev.local_path;
  }

  // ------------------------------------------------------------- drag & drop

  /** Drag from Windows is hovering at window coordinates (x, y). */
  dragOver(x: number, y: number) {
    const v = this.view();
    if (!v?.cwd || !v.ready) return;
    const target = this.dirAt(x, y) ?? v.cwd;
    this.dropTarget = target;
    this.drop.classList.add("show");
    (this.drop.querySelector("span") as HTMLElement).textContent = `to ${target}`;
    this.list.querySelectorAll(".sftp-row.droptarget").forEach((r) => r.classList.remove("droptarget"));
    const row = this.rowAt(x, y);
    if (row?.dataset.dir) row.classList.add("droptarget");
  }

  dragLeave() {
    this.drop.classList.remove("show");
    this.list.querySelectorAll(".sftp-row.droptarget").forEach((r) => r.classList.remove("droptarget"));
    this.dropTarget = null;
  }

  dropFiles(paths: string[], x: number, y: number) {
    this.dragOver(x, y);
    const target = this.dropTarget;
    this.dragLeave();
    if (target) void this.upload(paths, target);
  }

  private rowAt(x: number, y: number): HTMLElement | null {
    const hit = document.elementFromPoint(x, y) as HTMLElement | null;
    return (hit?.closest(".sftp-row") as HTMLElement | null) ?? null;
  }

  private dirAt(x: number, y: number): string | null {
    const row = this.rowAt(x, y);
    return row?.dataset.dir && !row.classList.contains("up") ? row.dataset.dir : null;
  }
}
