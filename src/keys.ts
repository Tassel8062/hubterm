// SSH key tool tab: generate / open / convert keys, save them, install on a server.
import { invoke } from "@tauri-apps/api/core";
import { open as openDialog, save as saveDialog } from "@tauri-apps/plugin-dialog";
import { el, errText, field, inp, modal, sel, toast } from "./ui";

export interface KeyInfo {
  private_openssh: string;
  public_openssh: string;
  fingerprint: string;
  algorithm: string;
  comment: string;
  encrypted: boolean;
}

export interface KeyDeps {
  /** Open, logged-in SSH tabs the key can be installed through. */
  openSessions(): { backendId: string; label: string; cfgId: string | null }[];
  /** Saved SSH sessions that could switch to this key. */
  savedSessions(): { id: string; name: string; auth: string; key_path: string | null }[];
  useKeyForSession(sessionId: string, keyPath: string): Promise<void>;
}

const KINDS: [string, string][] = [
  ["ed25519", "Ed25519 (recommended)"],
  ["rsa-4096", "RSA 4096 (for old servers)"],
  ["rsa-3072", "RSA 3072"],
  ["ecdsa-p256", "ECDSA P-256"],
  ["ecdsa-p384", "ECDSA P-384"],
];

export class KeysView {
  private key: KeyInfo | null = null;
  private savedPath: string | null = null;
  private loadedFrom: string | null = null;
  private result = el("div", "key-result");
  private defaults: [string, string] = ["", "me@pc"];
  private kind = sel(KINDS, "ed25519");
  private comment = inp("", "text");
  private pass1 = inp("", "password", "optional, recommended");
  private pass2 = inp("", "password");
  private genBtn = el("button", "primary", "Generate key");

  constructor(private root: HTMLElement, private deps: KeyDeps) {
    const head = el("div", "tool-head");
    const title = el("div", "tool-title");
    title.append(el("h2", "", "SSH keys"), el("p", "", "Log in without typing a password. Make a key here, save it, then install it on your server with one click. You can also open an existing key — including PuTTY/MobaXterm .ppk files — to see its public key or convert it."));
    head.append(title);

    const form = el("div", "key-form");
    form.append(field("Type", this.kind), field("Comment", this.comment), field("Passphrase", this.pass1), field("Repeat", this.pass2));
    const buttons = el("div", "key-buttons");
    const loadBtn = el("button", "", "Open existing key…");
    buttons.append(this.genBtn, loadBtn);
    form.appendChild(buttons);
    this.genBtn.addEventListener("click", () => void this.generate());
    loadBtn.addEventListener("click", () => void this.load());

    this.root.append(head, form, this.result);
    void invoke<[string, string]>("key_defaults")
      .then((d) => {
        this.defaults = d;
        if (!this.comment.value) this.comment.value = d[1];
      })
      .catch(() => {});
    this.renderResult();
  }

  private async generate() {
    if (this.pass1.value !== this.pass2.value) return toast("The passphrases don't match", "error");
    this.genBtn.disabled = true;
    this.genBtn.textContent = this.kind.value.startsWith("rsa") ? "Generating… (RSA takes a few seconds)" : "Generating…";
    try {
      this.key = await invoke<KeyInfo>("key_generate", { kind: this.kind.value, comment: this.comment.value.trim(), passphrase: this.pass1.value || null });
      this.savedPath = null;
      this.loadedFrom = null;
      this.renderResult();
    } catch (e) {
      toast(errText(e), "error");
    }
    this.genBtn.disabled = false;
    this.genBtn.textContent = "Generate key";
  }

  private async load() {
    const path = await openDialog({ title: "Open private key", defaultPath: this.defaults[0] || undefined, filters: [{ name: "Private keys", extensions: ["*", "ppk", "pem", "key"] }] });
    if (typeof path !== "string") return;
    const tryLoad = async (pass: string | null) => invoke<KeyInfo>("key_load", { path, passphrase: pass, newPassphrase: pass });
    try {
      this.key = await tryLoad(null);
    } catch (e) {
      if (!errText(e).includes("passphrase")) return toast(errText(e), "error");
      const pass = await new Promise<string | null>((resolve) => {
        const i = inp("", "password");
        const body = el("div");
        body.appendChild(field("Passphrase", i));
        modal("Key is protected", body, () => (resolve(i.value), true), "Open", () => resolve(null));
      });
      if (pass === null) return;
      try {
        this.key = await tryLoad(pass);
      } catch (e2) {
        return toast(errText(e2), "error");
      }
    }
    // The file itself can be used to log in (OpenSSH, PEM and PuTTY/MobaXterm .ppk all work).
    this.savedPath = path;
    this.loadedFrom = path;
    this.renderResult();
  }

  private renderResult() {
    const loadedFrom = this.loadedFrom;
    const r = this.result;
    r.innerHTML = "";
    const k = this.key;
    if (!k) {
      r.appendChild(el("div", "key-hint", "Your public key will appear here. The public key is safe to share; the private key stays on this PC."));
      return;
    }
    const meta = el("div", "key-meta");
    meta.append(el("span", "badge", k.algorithm), el("span", "fp", k.fingerprint), el("span", "dim", k.encrypted ? "passphrase-protected" : "no passphrase"));
    if (loadedFrom) meta.appendChild(el("span", "dim", `opened from ${loadedFrom}`));
    const pub = el("textarea", "key-pub") as HTMLTextAreaElement;
    pub.readOnly = true;
    pub.value = k.public_openssh;
    pub.addEventListener("focus", () => pub.select());

    const steps = el("div", "key-steps");
    const step = (n: number, title: string, desc: string, ...buttons: HTMLElement[]) => {
      const s = el("div", "key-step");
      const t = el("div", "key-step-text");
      t.append(el("b", "", `${n}. ${title}`), el("span", "", desc));
      const b = el("div", "key-step-btns");
      b.append(...buttons);
      s.append(t, b);
      steps.appendChild(s);
    };

    const copy = el("button", "", "Copy public key");
    copy.addEventListener("click", () => {
      void navigator.clipboard.writeText(k.public_openssh);
      toast("Public key copied");
    });
    const saveBtn = el("button", this.savedPath ? "" : "primary", this.savedPath ? "Save again…" : "Save key files…");
    saveBtn.addEventListener("click", () => void this.save());
    const isFile = !!loadedFrom || !!this.savedPath;
    step(
      1,
      loadedFrom ? "Key file" : "Save",
      loadedFrom
        ? `Using ${loadedFrom}. “Save as OpenSSH…” makes a converted copy if another program needs one.`
        : this.savedPath
          ? `Saved: ${this.savedPath} (+ .pub)`
          : "Writes the private key and a .pub file, by default to your .ssh folder.",
      saveBtn,
      copy,
    );
    if (loadedFrom) saveBtn.textContent = "Save as OpenSSH…";
    if (loadedFrom) saveBtn.className = "";

    const installBtn = el("button", "primary", "Install on server…");
    installBtn.addEventListener("click", () => void this.install());
    step(2, "Install on a server", "Adds the public key to ~/.ssh/authorized_keys through an open SSH tab.", installBtn);

    const useBtn = el("button", isFile ? "primary" : "", "Use for a saved session…");
    useBtn.disabled = !this.savedPath;
    useBtn.title = this.savedPath ? "" : "Save the key files first";
    useBtn.addEventListener("click", () => void this.useForSession());
    step(3, "Log in with it", "Switches a saved session from password to this key.", useBtn);

    r.append(meta, pub, steps);
  }

  private async save() {
    const k = this.key;
    if (!k) return;
    const sep = this.defaults[0].includes("\\") ? "\\" : "/";
    const base = "id_" + (k.algorithm.startsWith("ED") ? "ed25519" : k.algorithm.startsWith("RSA") ? "rsa" : "ecdsa");
    const path = await saveDialog({ title: "Save private key", defaultPath: this.defaults[0] ? this.defaults[0] + sep + base : base });
    if (!path) return;
    try {
      // The Windows save dialog already asked about replacing an existing file.
      await invoke("key_save", { info: k, path, overwrite: true });
      this.savedPath = path;
      toast(`Saved ${path} and ${path}.pub`);
      this.loadedFrom = null;
      this.renderResult();
    } catch (e) {
      toast(errText(e), "error");
    }
  }

  private async install() {
    const k = this.key;
    if (!k) return;
    const open = this.deps.openSessions();
    if (!open.length) return toast("Open an SSH session (with your password) first, then install the key through it.", "error");
    const pick = sel(open.map((o) => [o.backendId, o.label] as [string, string]), open[0].backendId);
    const body = el("div");
    body.append(field("Server", pick), el("div", "note", "Uses the logged-in account on that server. Your existing authorized_keys entries are kept."));
    modal(
      "Install public key",
      body,
      async () => {
        try {
          const msg = await invoke<string>("key_install", { id: pick.value, publicLine: k.public_openssh });
          toast(`Public key ${msg}`);
          const chosen = open.find((o) => o.backendId === pick.value);
          if (this.savedPath && chosen?.cfgId) {
            const saved = this.deps.savedSessions().find((s) => s.id === chosen.cfgId);
            if (saved && saved.auth !== "key") void this.offerSwitch(chosen.cfgId, saved.name);
          }
          return true;
        } catch (e) {
          toast(errText(e), "error");
          return false;
        }
      },
      "Install",
    );
  }

  private async offerSwitch(sessionId: string, name: string) {
    const body = el("div", "confirm-text", `Switch “${name}” to log in with this key from now on?\n\nTry it with a new tab before closing your current one.`);
    modal(
      "Use key for this session?",
      body,
      async () => {
        await this.deps.useKeyForSession(sessionId, this.savedPath!);
        toast(`“${name}” now uses ${this.savedPath}`);
        return true;
      },
      "Switch to key",
    );
  }

  private async useForSession() {
    if (!this.savedPath) return;
    const saved = this.deps.savedSessions();
    if (!saved.length) return toast("No saved SSH sessions", "error");
    const pick = sel(saved.map((s) => [s.id, `${s.name}${s.auth === "key" ? " (key: " + (s.key_path ?? "") + ")" : " (password)"}`] as [string, string]), saved[0].id);
    const body = el("div");
    body.appendChild(field("Session", pick));
    modal(
      "Use key for session",
      body,
      async () => {
        await this.deps.useKeyForSession(pick.value, this.savedPath!);
        toast("Session updated");
        return true;
      },
      "Use this key",
    );
  }
}
