import { invoke } from "@tauri-apps/api/core";
// Small shared UI helpers: toasts, modals, prompts, context menus.

export const $ = <T extends HTMLElement>(sel: string) => document.querySelector(sel) as T;

// Trusted Types: the CSP only lets HTML into the page through this policy, and only from the fixed
// markup written in HubTerm's own code (never from server output, file names or settings).
type TTPolicy = { createHTML(s: string): string };
const ttPolicy: TTPolicy | null =
  (window as unknown as { trustedTypes?: { createPolicy(n: string, p: { createHTML(s: string): string }): TTPolicy } }).trustedTypes?.createPolicy("hubterm-static", { createHTML: (s) => s }) ?? null;

/** Tag for fixed markup: staticHtml(el, tpl`<b>…</b>`). Interpolation isn't possible by design. */
export const tpl = (s: TemplateStringsArray): TemplateStringsArray => s;

/** Sets fixed markup from HubTerm's source. Never pass text that came from outside. */
export function staticHtml(target: HTMLElement, markup: TemplateStringsArray): void {
  if (markup.length !== 1) throw new Error("staticHtml takes fixed markup only");
  target.innerHTML = (ttPolicy ? ttPolicy.createHTML(markup[0]) : markup[0]) as string;
}

export function el<K extends keyof HTMLElementTagNameMap>(tag: K, cls = "", text = ""): HTMLElementTagNameMap[K] {
  const e = document.createElement(tag);
  if (cls) e.className = cls;
  if (text) e.textContent = text;
  return e;
}

export function toast(msg: string, kind: "info" | "error" = "info") {
  const t = el("div", "toast" + (kind === "error" ? " error" : ""), msg);
  document.body.appendChild(t);
  setTimeout(() => t.remove(), kind === "error" ? 6000 : 3500);
}

export function errText(e: unknown): string {
  return typeof e === "string" ? e : e instanceof Error ? e.message : JSON.stringify(e);
}

export function humanSize(n: number): string {
  if (n < 1024) return `${n} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let v = n / 1024;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i++;
  }
  return `${v < 10 ? v.toFixed(1) : Math.round(v)} ${units[i]}`;
}

/**
 * Shows a modal dialog. `onOk` returns true to close. `onCancel` runs when dismissed without OK.
 */
export interface ModalOptions {
  /**
   * For security decisions: Enter never confirms (it cancels), Cancel has focus, and the confirm
   * button only becomes clickable after a moment, so a stray key press or click can't accept.
   */
  cautious?: boolean;
}

export function modal(title: string, body: HTMLElement, onOk: () => boolean | Promise<boolean>, okLabel = "Save", onCancel?: () => void, opts: ModalOptions = {}): void {
  const back = el("div", "backdrop");
  const box = el("div", "modal");
  const actions = el("div", "actions");
  const cancel = el("button", "", "Cancel");
  const ok = el("button", "primary", okLabel);
  actions.append(cancel, ok);
  box.append(el("h3", "", title), body, actions);
  back.appendChild(box);
  $("#modal-root").appendChild(back);
  let finished = false;
  const close = (viaOk: boolean) => {
    if (finished) return;
    finished = true;
    back.remove();
    if (!viaOk) onCancel?.();
  };
  cancel.addEventListener("click", () => close(false));
  back.addEventListener("mousedown", (e) => e.target === back && close(false));
  let busy = false;
  const submit = async () => {
    if (busy || finished) return;
    busy = true;
    ok.disabled = true;
    try {
      if (await onOk()) close(true);
    } finally {
      busy = false;
      if (!finished) ok.disabled = false;
    }
  };
  ok.addEventListener("click", submit);
  box.addEventListener("keydown", (e) => {
    e.stopPropagation();
    if (e.key === "Escape") close(false);
    if (e.key !== "Enter") return;
    if (opts.cautious) {
      e.preventDefault();
      close(false);
      return;
    }
    // Enter in a text box or list confirms; on a focused button it just presses that button.
    const tag = (e.target as HTMLElement).tagName;
    if (tag === "INPUT" || tag === "SELECT") {
      e.preventDefault();
      void submit();
    }
  });
  if (opts.cautious) {
    ok.disabled = true;
    setTimeout(() => (ok.disabled = false), 1500);
    cancel.focus();
    return;
  }
  const first = box.querySelector("input,select") as HTMLInputElement | null;
  if (first) {
    first.focus();
    if (first.select) first.select();
  } else ok.focus();
}

export function field(label: string, input: HTMLElement): HTMLElement {
  const row = el("div", "row");
  row.append(el("label", "", label), input);
  return row;
}

export function inp(value = "", type = "text", ph = ""): HTMLInputElement {
  const i = document.createElement("input");
  i.type = type;
  i.value = value;
  i.placeholder = ph;
  i.spellcheck = false;
  return i;
}

export function sel(options: [string, string][], value: string): HTMLSelectElement {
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

/** In-app replacement for window.prompt (which WebView2 may not show). */
export function askText(title: string, label: string, initial = ""): Promise<string | null> {
  return new Promise((resolve) => {
    const i = inp(initial);
    const body = el("div");
    body.appendChild(field(label, i));
    modal(
      title,
      body,
      () => {
        resolve(i.value);
        return true;
      },
      "OK",
      () => resolve(null),
    );
  });
}

/** In-app replacement for window.confirm. */
export function askConfirm(title: string, message: string, okLabel = "OK"): Promise<boolean> {
  return new Promise((resolve) => {
    const body = el("div", "confirm-text", message);
    modal(
      title,
      body,
      () => {
        resolve(true);
        return true;
      },
      okLabel,
      () => resolve(false),
    );
  });
}

export interface MenuItem {
  label: string;
  danger?: boolean;
  disabled?: boolean;
  run: () => void;
}

export function contextMenu(e: MouseEvent, items: (MenuItem | "-")[]) {
  e.preventDefault();
  e.stopPropagation();
  document.querySelectorAll(".ctx").forEach((n) => n.remove());
  const m = el("div", "ctx");
  for (const it of items) {
    if (it === "-") {
      m.appendChild(el("hr"));
      continue;
    }
    const d = el("div", (it.danger ? "danger" : "") + (it.disabled ? " disabled" : ""), it.label);
    if (!it.disabled)
      d.addEventListener("click", () => {
        m.remove();
        it.run();
      });
    m.appendChild(d);
  }
  document.body.appendChild(m);
  const r = m.getBoundingClientRect();
  m.style.left = Math.min(e.clientX, window.innerWidth - r.width - 6) + "px";
  m.style.top = Math.min(e.clientY, window.innerHeight - r.height - 6) + "px";
  const close = () => {
    m.remove();
    window.removeEventListener("mousedown", onDown, true);
  };
  const onDown = (ev: MouseEvent) => {
    if (!m.contains(ev.target as Node)) close();
  };
  setTimeout(() => window.addEventListener("mousedown", onDown, true), 0);
}

// ------------------------------------------------------------------ clipboard

let clipChain: Promise<void> = Promise.resolve();

/**
 * Copies text using Windows' native clipboard. Writes are queued so they land in the order they
 * were made — otherwise an earlier, slower write could overwrite a newer selection.
 */
/**
 * Puts text on the Windows clipboard. Writes go through the app backend (which retries while
 * another program holds the clipboard open) and happen in order. Resolves true on success;
 * on failure shows why, once, and resolves false.
 */
export function copyText(text: string): Promise<boolean> {
  const run = clipChain.then(async () => {
    if (!text) return false;
    try {
      await invoke("clipboard_write", { text });
      return true;
    } catch (e) {
      try {
        await navigator.clipboard.writeText(text);
        return true;
      } catch {
        toast(`Couldn't copy: ${errText(e) || "the clipboard is busy"}`, "error");
        return false;
      }
    }
  });
  clipChain = run.then(
    () => undefined,
    () => undefined,
  );
  return run;
}

export async function readClipboard(): Promise<string> {
  await clipChain; // a paste right after a copy should see the copied text
  try {
    const { readText } = await import("@tauri-apps/plugin-clipboard-manager");
    return (await readText()) ?? "";
  } catch {
    return navigator.clipboard.readText();
  }
}
