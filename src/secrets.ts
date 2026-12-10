import { onSettingsChange, settings } from "./settings";
// Getting passwords / key passphrases for a connection: cache (memory only), Bitwarden, or ask.
import { invoke } from "@tauri-apps/api/core";
import { el, errText, field, inp, modal, toast } from "./ui";

export interface SecretCfg {
  id: string;
  name: string;
  host: string;
  username: string;
  auth: "password" | "key" | "agent";
  key_path: string | null;
  secret_source?: string | null;
  bitwarden_item?: string | null;
  bitwarden_name?: string | null;
}

interface BwStatus {
  installed: boolean;
  path: string | null;
  status: "unauthenticated" | "locked" | "unlocked" | "missing";
  email: string | null;
}
interface BwItem {
  id: string;
  name: string;
  username: string | null;
  uri: string | null;
}

let hooks: { runInShell(command: string, title: string): void } = { runInShell: () => {} };
export function setSecretHooks(h: typeof hooks) {
  hooks = h;
}

// --------------------------------------------------------------- memory cache

/** Secrets that worked, kept only in memory until HubTerm closes. */
const cache = new Map<string, { value: string; until: number }>();
export function rememberSecrets(secrets: Record<string, string>) {
  const mode = settings().rememberSecrets;
  if (mode === "never") return;
  const until = mode === "15m" ? Date.now() + 15 * 60_000 : Infinity;
  for (const [id, v] of Object.entries(secrets)) if (v) cache.set(id, { value: v, until });
}
function cachedSecret(id: string): string | undefined {
  const c = cache.get(id);
  if (!c) return undefined;
  if (Date.now() > c.until || settings().rememberSecrets === "never") {
    cache.delete(id);
    return undefined;
  }
  return c.value;
}
export function forgetSecrets(ids: string[]) {
  for (const id of ids) cache.delete(id);
}
export function clearSecrets() {
  cache.clear();
}
onSettingsChange((s) => {
  if (s.rememberSecrets === "never") cache.clear();
});

// ------------------------------------------------------------------ Bitwarden

let bwUnlocked = false;
const badge = () => document.querySelector("#btn-bw") as HTMLButtonElement | null;

function setBadge(state: BwStatus["status"] | "hidden") {
  const b = badge();
  if (!b) return;
  b.style.display = state === "hidden" || state === "missing" ? "none" : "";
  b.textContent = state === "unlocked" ? "🛡 Unlocked" : "🛡 Bitwarden";
  b.classList.toggle("on", state === "unlocked");
  b.title = state === "unlocked" ? "Bitwarden is unlocked for this HubTerm session. Click to lock." : "Click to unlock Bitwarden";
}

export async function initBitwardenBadge() {
  const b = badge();
  if (!b) return;
  b.addEventListener("click", async () => {
    if (bwUnlocked) {
      await invoke("bw_lock");
      bwUnlocked = false;
      setBadge("locked");
      toast("Bitwarden locked");
    } else await ensureBitwarden();
  });
  try {
    const st = await invoke<BwStatus>("bw_status");
    bwUnlocked = st.status === "unlocked";
    setBadge(st.status);
  } catch {
    setBadge("hidden");
  }
}

function askMasterPassword(email: string | null): Promise<string | null> {
  return new Promise((resolve) => {
    const i = inp("", "password");
    const body = el("div");
    body.append(field("Master password", i), el("div", "note", `${email ? email + " — " : ""}used once to unlock the Bitwarden CLI; HubTerm keeps only the session key in memory until it closes.`));
    modal("Unlock Bitwarden", body, () => (resolve(i.value), true), "Unlock", () => resolve(null));
  });
}

/** Makes sure the Bitwarden CLI is installed, logged in and unlocked. Returns false if the user backed out. */
export async function ensureBitwarden(): Promise<boolean> {
  if (bwUnlocked) return true;
  let st: BwStatus;
  try {
    st = await invoke<BwStatus>("bw_status");
  } catch (e) {
    toast(errText(e), "error");
    return false;
  }
  if (st.status === "unlocked") {
    bwUnlocked = true;
    setBadge("unlocked");
    return true;
  }
  if (st.status === "missing") {
    const body = el("div", "confirm-text", "HubTerm reads passwords through the official Bitwarden CLI, which isn't installed yet.\n\nInstall it with:\n    winget install Bitwarden.CLI\n\nThen restart HubTerm.");
    modal("Bitwarden CLI needed", body, () => (hooks.runInShell("winget install Bitwarden.CLI", "Install Bitwarden CLI"), true), "Install in a PowerShell tab");
    return false;
  }
  if (st.status === "unauthenticated") {
    const body = el("div", "confirm-text", "The Bitwarden CLI needs to be logged in once (email, master password and any two-step code).\n\nHubTerm will open a PowerShell tab running:\n    bw login\n\nWhen it says you're logged in, try again.");
    modal("Log in to Bitwarden CLI", body, () => (hooks.runInShell("bw login", "Bitwarden login"), true), "Open PowerShell");
    return false;
  }
  setBadge("locked");
  for (;;) {
    const pw = await askMasterPassword(st.email);
    if (pw === null) return false;
    try {
      await invoke("bw_unlock", { masterPassword: pw });
      bwUnlocked = true;
      setBadge("unlocked");
      return true;
    } catch (e) {
      toast(errText(e), "error");
    }
  }
}

/**
 * Runs a backend command that may read passwords from Bitwarden (the backend fetches them for
 * linked sessions; the UI never sees vault passwords). If the vault locked meanwhile, unlock and retry once.
 */
export async function withBitwarden<T>(cmd: string, args: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(cmd, args);
  } catch (e) {
    if (!errText(e).includes("Bitwarden is locked")) throw e;
    bwUnlocked = false;
    setBadge("locked");
    if (!(await ensureBitwarden())) throw new Error("Bitwarden is locked");
    return invoke<T>(cmd, args);
  }
}

/** Search-and-pick dialog for a Bitwarden login item. */
export async function pickBitwardenItem(initialQuery: string): Promise<{ id: string; name: string } | null> {
  if (!(await ensureBitwarden())) return null;
  return new Promise((resolve) => {
    const body = el("div", "bw-pick");
    const q = inp(initialQuery, "search", "Search name, username or URL");
    const list = el("div", "bw-results");
    body.append(q, list);
    let chosen: BwItem | null = null;
    let seq = 0;
    const search = async () => {
      const mine = ++seq;
      list.replaceChildren();
      list.appendChild(el("div", "dim", "Searching…"));
      try {
        const items = await invoke<BwItem[]>("bw_search", { query: q.value.trim() });
        if (mine !== seq) return;
        list.replaceChildren();
        if (!items.length) list.appendChild(el("div", "dim", "No login items found."));
        for (const it of items) {
          const row = el("div", "bw-row");
          row.append(el("b", "", it.name), el("span", "dim", [it.username, it.uri].filter(Boolean).join(" · ")));
          row.addEventListener("click", () => {
            chosen = it;
            list.querySelectorAll(".bw-row").forEach((r) => r.classList.remove("sel"));
            row.classList.add("sel");
          });
          row.addEventListener("dblclick", () => {
            chosen = it;
            body.closest(".modal")?.querySelector<HTMLButtonElement>(".primary")?.click();
          });
          list.appendChild(row);
        }
      } catch (e) {
        if (mine === seq) list.replaceChildren(el("div", "error-text", errText(e)));
      }
    };
    let t: number | undefined;
    q.addEventListener("input", () => {
      clearTimeout(t);
      t = window.setTimeout(search, 350);
    });
    modal(
      "Choose Bitwarden item",
      body,
      () => {
        if (!chosen) {
          toast("Pick an item first");
          return false;
        }
        resolve({ id: chosen.id, name: chosen.name });
        return true;
      },
      "Use this item",
      () => resolve(null),
    );
    void search();
  });
}

// ---------------------------------------------------------------- resolving

/**
 * Collects what each hop of the connection needs. Asks only when it must:
 * SSH-agent logins need nothing, keys without a passphrase need nothing,
 * Bitwarden-linked sessions are filled from the vault, and secrets that already
 * worked during this run are reused.
 */
export async function resolveSecrets(chain: SecretCfg[]): Promise<Record<string, string> | undefined> {
  const out: Record<string, string> = {};
  const ask: SecretCfg[] = [];
  for (const c of chain) {
    if (c.auth === "agent") continue;
    const cached = cachedSecret(c.id);
    if (cached !== undefined) {
      out[c.id] = cached;
      continue;
    }
    if (c.secret_source === "bitwarden" && c.bitwarden_item) {
      // Filled in by the backend when connecting; just make sure the vault is open.
      if (!(await ensureBitwarden())) return undefined;
      continue;
    }
    if (c.auth === "key") {
      const needs = await invoke<boolean>("key_needs_passphrase", { sessionId: c.id }).catch(() => true);
      if (!needs) {
        out[c.id] = "";
        continue;
      }
    }
    ask.push(c);
  }
  if (!ask.length) return out;
  return new Promise((resolve) => {
    const body = el("div");
    const inputs: [SecretCfg, HTMLInputElement][] = [];
    for (const s of ask) {
      const label = s.auth === "password" ? `Password for ${s.username}@${s.host}` : `Key passphrase for ${s.name}`;
      const i = inp("", "password");
      inputs.push([s, i]);
      body.appendChild(field(label, i));
    }
    body.appendChild(el("div", "note", "Kept in memory until HubTerm closes, never written to disk. Tip: link the session to a Bitwarden item (Edit session) to skip this."));
    modal(
      `Connect to ${chain[0].name}`,
      body,
      () => {
        for (const [s, i] of inputs) out[s.id] = i.value;
        resolve(out);
        return true;
      },
      "Connect",
      () => resolve(undefined),
    );
  });
}



