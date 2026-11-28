// Scheduled backups to a folder you pick (OneDrive, a NAS share, a USB drive) and restoring them.
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { personalCheckbox } from "./library-io";
import { reloadSettings } from "./settings";
import { askConfirm, el, errText, field, modal, sel, toast } from "./ui";

interface BackupConfig {
  enabled: boolean;
  folder: string | null;
  every_hours: number;
  keep: number;
  last_ok: number | null;
  last_file: string | null;
  last_attempt: number | null;
  last_error: string | null;
}

interface RestorePreview {
  token: string;
  file: string;
  created: number;
  app_version: string;
  sessions: number;
  folders: number;
  tunnels: number;
  known_hosts: number;
  has_settings: boolean;
  startup_commands: number;
  bitwarden_links: number;
}

let reloadLibrary: () => Promise<void> = async () => {};
let lastFailureShown: number | null = null;

/** Call once at start-up: tells the UI how to refresh after a restore, and reports failed scheduled backups. */
export async function initAutoBackup(onLibraryChanged: () => Promise<void>) {
  reloadLibrary = onLibraryChanged;
  await listen<BackupConfig>("backup-status", (ev) => {
    const c = ev.payload;
    if (c.last_error && c.last_attempt !== lastFailureShown) {
      lastFailureShown = c.last_attempt;
      toast(`Scheduled backup failed: ${c.last_error}`, "error");
    }
    for (const fn of statusListeners) fn(c);
  }).catch(() => {});
}
const statusListeners = new Set<(c: BackupConfig) => void>();

const when = (t: number | null) => (t ? new Date(t * 1000).toLocaleString() : "never");

/** The "Automatic backups" block on the Settings page. */
export function renderAutoBackup(parent: HTMLElement) {
  const box = el("div", "autobackup");
  parent.appendChild(box);
  const folderLabel = el("span", "dim");
  const pick = el("button", "", "Choose folder…");
  const folderRow = el("div", "pair");
  folderRow.append(folderLabel, pick);
  const enabled = document.createElement("input");
  enabled.type = "checkbox";
  const enabledRow = el("label", "set-check");
  enabledRow.append(enabled, el("span", "", "Back up automatically"));
  const every = sel(
    [
      ["1", "Every hour"],
      ["6", "Every 6 hours"],
      ["24", "Every day"],
      ["168", "Every week"],
    ],
    "24",
  );
  const keep = sel(
    [
      ["7", "Keep the newest 7"],
      ["30", "Keep the newest 30"],
      ["90", "Keep the newest 90"],
      ["365", "Keep the newest 365"],
    ],
    "30",
  );
  const status = el("div", "dim backup-status");
  const now = el("button", "", "Back up now");
  const restore = el("button", "", "Restore from a backup file…");
  const btns = el("div", "set-buttons");
  btns.append(now, restore);
  box.append(
    el("h4", "", "Automatic backups"),
    el("p", "dim", "Copies your sessions, folders, tunnels, settings and trusted servers into one file in a folder you choose — e.g. OneDrive or a NAS share — so they survive a new PC. The file lists your servers, user names and key file locations (never passwords), so pick a folder only you can read. Only this PC’s older backups there are tidied up."),
    field("Backup folder", folderRow),
    enabledRow,
    field("How often", every),
    field("Keep", keep),
    status,
    btns,
  );

  let cfg: BackupConfig | null = null;
  const show = (c: BackupConfig) => {
    if (cfg && !box.isConnected) {
      statusListeners.delete(show); // the Settings tab was closed
      return;
    }
    cfg = c;
    folderLabel.textContent = c.folder ?? "not chosen yet";
    enabled.checked = c.enabled;
    enabled.disabled = !c.folder;
    if (![...every.options].some((o) => o.value === String(c.every_hours))) every.add(new Option(`Every ${c.every_hours} hours`, String(c.every_hours)));
    every.value = String(c.every_hours);
    if (![...keep.options].some((o) => o.value === String(c.keep))) keep.add(new Option(`Keep the newest ${c.keep}`, String(c.keep)));
    keep.value = String(c.keep);
    every.disabled = keep.disabled = !c.enabled;
    status.textContent = "";
    status.classList.toggle("error-text", !!c.last_error);
    if (c.last_error) status.textContent = `Last attempt (${when(c.last_attempt)}) failed: ${c.last_error}`;
    else if (c.last_ok) status.textContent = `Last backup: ${when(c.last_ok)}${c.last_file ? " — " + c.last_file : ""}`;
    else status.textContent = c.enabled ? "First backup will be made within a minute." : "";
    now.disabled = !c.folder;
  };
  statusListeners.add(show);

  const save = async () => {
    try {
      show(await invoke<BackupConfig>("backup_config_set", { enabled: enabled.checked, everyHours: parseInt(every.value, 10), keep: parseInt(keep.value, 10) }));
    } catch (e) {
      toast(errText(e), "error");
      if (cfg) show(cfg);
    }
  };
  enabled.addEventListener("change", save);
  every.addEventListener("change", save);
  keep.addEventListener("change", save);
  pick.addEventListener("click", async () => {
    try {
      const c = await invoke<BackupConfig | null>("backup_folder_pick");
      if (!c) return;
      show(c);
      if (!c.enabled) {
        enabled.checked = true;
        await save();
      }
    } catch (e) {
      toast(errText(e), "error");
    }
  });
  now.addEventListener("click", () => void backupNow());
  restore.addEventListener("click", () => void restoreFromFile());
  invoke<BackupConfig>("backup_config_get")
    .then(show)
    .catch(() => show({ enabled: false, folder: null, every_hours: 24, keep: 30, last_ok: null, last_file: null, last_attempt: null, last_error: null }));
}

export async function backupNow() {
  try {
    const file = await invoke<string>("backup_now");
    toast(`Backed up to ${file}`);
  } catch (e) {
    toast(errText(e), "error");
  }
}

export async function restoreFromFile() {
  let p: RestorePreview | null;
  try {
    p = await invoke<RestorePreview | null>("backup_restore_pick");
  } catch (e) {
    return toast(errText(e), "error");
  }
  if (!p) return;
  const preview = p;
  const body = el("div");
  body.appendChild(el("p", "", `${preview.file}\nMade ${when(preview.created)} by HubTerm ${preview.app_version}.`));
  const opt = (label: string, on: boolean, disabled = false) => {
    const row = el("label", "set-check");
    const cb = document.createElement("input");
    cb.type = "checkbox";
    cb.checked = on && !disabled;
    cb.disabled = disabled;
    row.append(cb, el("span", "", label));
    body.appendChild(row);
    return cb;
  };
  const sessions = opt(`Sessions, folders and tunnels (${preview.sessions} sessions, ${preview.folders} folders, ${preview.tunnels} tunnels) — replaces your current ones`, true);
  const settings = opt("Settings", preview.has_settings, !preview.has_settings);
  const hosts = opt(`Trusted servers (${preview.known_hosts}) — new ones are added; keys you already trust are never replaced`, preview.known_hosts > 0, preview.known_hosts === 0);
  // Unticked by default: a backup folder on a share or cloud drive may be writable by others.
  const keepPersonal = personalCheckbox(body, preview.startup_commands, preview.bitwarden_links);
  body.appendChild(el("p", "dim", "Your current sessions are kept as an automatic backup first (File → Restore a backup… undoes this)."));
  modal(
    "Restore from backup",
    body,
    async () => {
      if (!sessions.checked && !settings.checked && !hosts.checked) return (toast("Nothing selected"), false);
      if (sessions.checked && !(await askConfirm("Replace sessions", `Replace your current sessions with the ${preview.sessions} in this backup?`, "Replace"))) return false;
      try {
        const warnings = await invoke<string[]>("backup_restore_apply", { token: preview.token, sessions: sessions.checked, settings: settings.checked, knownHosts: hosts.checked, keepPersonal: keepPersonal?.checked ?? false });
        if (sessions.checked) await reloadLibrary();
        if (settings.checked) await reloadSettings();
        toast("Backup restored");
        for (const w of warnings) toast(w);
        return true;
      } catch (e) {
        toast(errText(e), "error");
        return false;
      }
    },
    "Restore",
  );
}
