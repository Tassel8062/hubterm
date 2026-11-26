// Import from MobaXterm, export/import HubTerm files, and restore automatic backups.
import { invoke } from "@tauri-apps/api/core";
import { open as openDialog, save as saveDialog } from "@tauri-apps/plugin-dialog";
import { askConfirm, el, errText, field, inp, modal, sel, toast } from "./ui";

interface Session {
  id: string;
  name: string;
  folder: string;
  kind: string;
  host: string;
  port: number;
  username: string;
  jump_host_id: string | null;
  [k: string]: unknown;
}
interface Tunnel {
  id: string;
  session_id: string;
  [k: string]: unknown;
}
export interface Lib {
  folders: string[];
  sessions: Session[];
  tunnels: Tunnel[];
}
interface MobaImport {
  sessions: Session[];
  folders: string[];
  skipped: [string, string, string][];
}
interface BackupInfo {
  file: string;
  created: number;
  sessions: number;
  tunnels: number;
}

export interface LibraryDeps {
  get(): Lib;
  /** Replaces the library and saves it; `forceBackup` keeps a copy of the old one first. */
  set(lib: Lib, forceBackup: boolean): Promise<void>;
}

const sameTarget = (a: Session, b: Session) => a.kind === b.kind && a.host.toLowerCase() === b.host.toLowerCase() && a.port === b.port && a.username === b.username;
const inFolder = (f: string, root: string) => f === root || f.startsWith(root + "/");

function prefixFolder(f: string, root: string): string {
  return [root, f].filter(Boolean).join("/");
}

/**
 * Adds `incoming` sessions to `lib`, skipping ones already there (same host/port/user) and
 * re-pointing jump-host links at the existing copies. Returns how many were added/skipped.
 */
function merge(lib: Lib, incoming: Session[], folders: string[], tunnels: Tunnel[] = []): { added: number; skipped: number } {
  const remap = new Map<string, string>();
  const toAdd: Session[] = [];
  let skipped = 0;
  for (const s of incoming) {
    const existing = lib.sessions.find((x) => x.id === s.id) ?? lib.sessions.find((x) => sameTarget(x, s) && x.kind === "ssh");
    if (existing) {
      remap.set(s.id, existing.id);
      skipped++;
    } else toAdd.push({ ...s });
  }
  for (const s of toAdd) if (s.jump_host_id && remap.has(s.jump_host_id)) s.jump_host_id = remap.get(s.jump_host_id)!;
  lib.sessions.push(...toAdd);
  for (const f of folders) if (f && !lib.folders.includes(f)) lib.folders.push(f);
  for (const t of tunnels) {
    if (lib.tunnels.some((x) => x.id === t.id)) continue;
    lib.tunnels.push({ ...t, session_id: remap.get(t.session_id) ?? t.session_id });
  }
  return { added: toAdd.length, skipped };
}

// ------------------------------------------------------------------ MobaXterm

export async function importMobaXterm(deps: LibraryDeps) {
  const found = await invoke<string[]>("moba_locations").catch(() => [] as string[]);
  let path: string | null = null;
  if (found.length) {
    const pick = sel([...found.map((f) => [f, f] as [string, string]), ["__other", "Choose another file…"]], found[0]);
    const body = el("div");
    body.append(el("p", "dim", "Found MobaXterm's settings on this PC. You can also pick a file exported from MobaXterm (Sessions → right-click → Export, .mxtsessions)."), field("File", pick));
    path = await new Promise<string | null>((resolve) => modal("Import from MobaXterm", body, () => (resolve(pick.value), true), "Next", () => resolve(null)));
    if (path === null) return;
  }
  if (!path || path === "__other") {
    const picked = await openDialog({ title: "MobaXterm.ini or exported .mxtsessions file", filters: [{ name: "MobaXterm sessions", extensions: ["ini", "mxtsessions"] }, { name: "All files", extensions: ["*"] }] });
    if (typeof picked !== "string") return;
    path = picked;
  }
  let parsed: MobaImport;
  try {
    parsed = await invoke<MobaImport>("moba_parse", { path, root: "" });
  } catch (e) {
    return toast(errText(e), "error");
  }
  showMobaPreview(deps, parsed);
}

function showMobaPreview(deps: LibraryDeps, parsed: MobaImport) {
  const lib = deps.get();
  const gatewayIds = new Set(parsed.sessions.map((s) => s.jump_host_id).filter(Boolean) as string[]);
  const regular = parsed.sessions.filter((s) => !gatewayIds.has(s.id) || !s.name.startsWith("Jump "));
  const body = el("div", "import-preview");
  const dupes = regular.filter((s) => lib.sessions.some((x) => sameTarget(x, s)));
  const summary = el("p", "", `Found ${regular.length} SSH session${regular.length === 1 ? "" : "s"}` + (dupes.length ? `, ${dupes.length} already in HubTerm (will be skipped)` : "") + (gatewayIds.size ? `, plus ${gatewayIds.size} jump host${gatewayIds.size === 1 ? "" : "s"}` : "") + ".");
  body.appendChild(summary);

  const rootIn = inp("MobaXterm", "text", "leave empty to keep folders at the top level");
  body.appendChild(field("Put in folder", rootIn));

  const list = el("div", "import-list");
  const checks = new Map<string, HTMLInputElement>();
  const groups = new Map<string, Session[]>();
  for (const s of regular) groups.set(s.folder, [...(groups.get(s.folder) ?? []), s]);
  for (const [folder, items] of [...groups.entries()].sort()) {
    list.appendChild(el("div", "import-folder", `📁 ${folder || "(top level)"}`));
    for (const s of items) {
      const row = el("label", "import-row");
      const cb = document.createElement("input");
      cb.type = "checkbox";
      const dupe = dupes.includes(s);
      cb.checked = !dupe;
      cb.disabled = dupe;
      checks.set(s.id, cb);
      const keyNote = s.key_path ? " · key" : "";
      const jumpNote = s.jump_host_id ? " · via jump host" : "";
      row.append(cb, el("span", "", s.name), el("span", "dim", `${s.username ? s.username + "@" : ""}${s.host}${s.port !== 22 ? ":" + s.port : ""}${keyNote}${jumpNote}${dupe ? " · already saved" : ""}`));
      list.appendChild(row);
    }
  }
  body.appendChild(list);
  if (parsed.skipped.length) {
    const sk = el("details", "import-skipped");
    sk.appendChild(el("summary", "", `${parsed.skipped.length} not imported (other session types)`));
    for (const [name, folder, why] of parsed.skipped) sk.appendChild(el("div", "dim", `${folder ? folder + " / " : ""}${name} — ${why}`));
    body.appendChild(sk);
  }
  body.appendChild(el("div", "note", "Passwords aren't imported (MobaXterm encrypts them). Sessions with a key file keep using it — .ppk keys work as they are."));

  modal(
    "Import from MobaXterm",
    body,
    async () => {
      const root = rootIn.value.trim().replace(/[\\/]+/g, "/").replace(/^\/|\/$/g, "");
      const chosen = new Set(regular.filter((s) => checks.get(s.id)?.checked).map((s) => s.id));
      // Bring along the jump hosts that chosen sessions go through.
      const byId = new Map(parsed.sessions.map((s) => [s.id, s]));
      for (const id of [...chosen]) {
        let j = byId.get(id)?.jump_host_id;
        while (j && !chosen.has(j)) {
          chosen.add(j);
          j = byId.get(j)?.jump_host_id;
        }
      }
      if (!chosen.size) return (toast("Nothing selected"), false);
      const incoming = parsed.sessions.filter((s) => chosen.has(s.id)).map((s) => ({ ...s, folder: prefixFolder(s.folder, root) }));
      const folders = parsed.folders.map((f) => prefixFolder(f, root)).filter((f) => incoming.some((s) => inFolder(s.folder, f)));
      const next = structuredClone(deps.get());
      const r = merge(next, incoming, folders);
      await deps.set(next, true);
      toast(`Imported ${r.added} session${r.added === 1 ? "" : "s"}${r.skipped ? ` (${r.skipped} already existed)` : ""}`);
      return true;
    },
    "Import",
  );
}

// --------------------------------------------------------------- export/import

/** Exports everything, or just one folder (with the jump hosts and tunnels it needs). */
export async function exportSessions(deps: LibraryDeps, folder?: string) {
  const lib = deps.get();
  let out: Lib = lib;
  if (folder) {
    const ids = new Set(lib.sessions.filter((s) => inFolder(s.folder, folder)).map((s) => s.id));
    for (const id of [...ids]) {
      let j = lib.sessions.find((s) => s.id === id)?.jump_host_id;
      while (j && !ids.has(j)) {
        ids.add(j);
        j = lib.sessions.find((s) => s.id === j)?.jump_host_id;
      }
    }
    out = {
      folders: lib.folders.filter((f) => inFolder(f, folder)),
      sessions: lib.sessions.filter((s) => ids.has(s.id)),
      tunnels: lib.tunnels.filter((t) => ids.has(t.session_id)),
    };
  }
  const date = new Date().toISOString().slice(0, 10);
  const base = folder ? folder.split("/").pop() : "sessions";
  const path = await saveDialog({ title: "Export sessions", defaultPath: `hubterm-${base}-${date}.json`, filters: [{ name: "HubTerm sessions", extensions: ["json"] }] });
  if (!path) return;
  try {
    await invoke("library_export", { library: out, path });
    toast(`Exported ${out.sessions.length} session${out.sessions.length === 1 ? "" : "s"} — no passwords are included`);
  } catch (e) {
    toast(errText(e), "error");
  }
}

export async function importFile(deps: LibraryDeps) {
  const path = await openDialog({ title: "Import HubTerm sessions", filters: [{ name: "HubTerm sessions", extensions: ["json"] }] });
  if (typeof path !== "string") return;
  let incoming: Lib;
  try {
    incoming = await invoke<Lib>("library_read_file", { path });
  } catch (e) {
    return toast(errText(e), "error");
  }
  incoming.tunnels ??= [];
  const current = deps.get();
  const mode = sel(
    [
      ["merge", "Add them to my sessions (skip ones I already have)"],
      ["replace", "Replace all my sessions with this file"],
    ],
    "merge",
  );
  const body = el("div");
  body.append(el("p", "", `The file has ${incoming.sessions.length} session(s) and ${incoming.tunnels.length} tunnel(s). You have ${current.sessions.length} now.`), field("How", mode), el("div", "note", "A backup of your current sessions is made first either way (Restore a backup… to undo)."));
  modal(
    "Import sessions",
    body,
    async () => {
      if (mode.value === "replace") {
        await deps.set({ folders: incoming.folders ?? [], sessions: incoming.sessions, tunnels: incoming.tunnels }, true);
        toast(`Replaced with ${incoming.sessions.length} sessions`);
      } else {
        const next = structuredClone(current);
        const r = merge(next, incoming.sessions, incoming.folders ?? [], incoming.tunnels);
        await deps.set(next, true);
        toast(`Added ${r.added} session${r.added === 1 ? "" : "s"}${r.skipped ? `, ${r.skipped} already existed` : ""}`);
      }
      return true;
    },
    "Import",
  );
}

// -------------------------------------------------------------------- backups

export async function restoreBackup(deps: LibraryDeps) {
  const backups = await invoke<BackupInfo[]>("backups_list").catch(() => [] as BackupInfo[]);
  if (!backups.length) return toast("No automatic backups yet — they're made as you change your sessions.");
  const body = el("div");
  body.appendChild(el("p", "dim", "HubTerm keeps a copy of your sessions before you delete any, before imports, and every half hour while you edit (newest 30 kept)."));
  const list = el("div", "import-list");
  let chosen: BackupInfo | null = null;
  for (const b of backups) {
    const row = el("label", "import-row");
    const r = document.createElement("input");
    r.type = "radio";
    r.name = "backup";
    r.addEventListener("change", () => (chosen = b));
    row.append(r, el("span", "", new Date(b.created * 1000).toLocaleString()), el("span", "dim", `${b.sessions} sessions${b.tunnels ? `, ${b.tunnels} tunnels` : ""}`));
    list.appendChild(row);
  }
  body.appendChild(list);
  modal(
    "Restore a backup",
    body,
    async () => {
      if (!chosen) return (toast("Pick a backup"), false);
      const when = new Date(chosen.created * 1000).toLocaleString();
      if (!(await askConfirm("Restore backup", `Replace your current sessions with the backup from ${when}?\n\nYour current sessions are backed up first, so this can be undone.`, "Restore"))) return false;
      try {
        const lib = await invoke<Lib>("backup_load", { file: chosen.file });
        lib.tunnels ??= [];
        await deps.set(lib, true);
        toast(`Restored ${lib.sessions.length} sessions from ${when}`);
        return true;
      } catch (e) {
        toast(errText(e), "error");
        return false;
      }
    },
    "Restore…",
  );
}
