// Session icons: Material Design Icons (the set Home Assistant uses) or your own picture.
import { invoke } from "@tauri-apps/api/core";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { SUGGESTED_ICONS } from "./icon-suggestions";
import { el, errText, modal, toast } from "./ui";

export type SessionIcon = { kind: "mdi"; name: string; path: string; color?: string | null } | { kind: "image"; data: string };

export const ICON_COLORS: [string, string][] = [
  ["", "Default"],
  ["#5eead4", "Teal"],
  ["#03a9f4", "Blue"],
  ["#4ade80", "Green"],
  ["#facc15", "Yellow"],
  ["#fb923c", "Orange"],
  ["#f87171", "Red"],
  ["#c084fc", "Purple"],
  ["#f472b6", "Pink"],
  ["#94a3b8", "Grey"],
];

const SVG_NS = "http://www.w3.org/2000/svg";

function svgIcon(path: string, color?: string | null, size = 16): SVGSVGElement {
  const svg = document.createElementNS(SVG_NS, "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.setAttribute("width", String(size));
  svg.setAttribute("height", String(size));
  svg.setAttribute("aria-hidden", "true");
  const p = document.createElementNS(SVG_NS, "path");
  p.setAttribute("d", path);
  p.setAttribute("fill", color || "currentColor");
  svg.appendChild(p);
  return svg;
}

/** Icon element for a session; falls back to a server / console icon. */
export function renderIcon(icon: unknown, fallback: "ssh" | "local", size = 16): HTMLElement {
  const wrap = el("span", "sess-icon");
  const i = icon as SessionIcon | null | undefined;
  if (i && i.kind === "image" && typeof i.data === "string" && i.data.startsWith("data:image/")) {
    const img = document.createElement("img");
    img.src = i.data;
    img.width = img.height = size;
    img.alt = "";
    wrap.appendChild(img);
  } else if (i && i.kind === "mdi" && typeof i.path === "string") {
    wrap.appendChild(svgIcon(i.path, i.color, size));
  } else {
    wrap.appendChild(svgIcon(SUGGESTED_ICONS[fallback === "ssh" ? "server" : "console"], null, size));
    wrap.classList.add("default");
  }
  return wrap;
}

let fullSet: Record<string, string> | null = null;
async function loadAll(): Promise<Record<string, string>> {
  if (fullSet) return fullSet;
  const mod = (await import("@mdi/js")) as unknown as Record<string, string>;
  fullSet = {};
  for (const [k, v] of Object.entries(mod)) {
    if (!k.startsWith("mdi") || typeof v !== "string") continue;
    fullSet[k.slice(3).replace(/^[A-Z]/, (c) => c.toLowerCase()).replace(/[A-Z]/g, (c) => "-" + c.toLowerCase())] = v;
  }
  return fullSet;
}

/** Shrinks any picture to a 64×64 PNG so sessions.json stays small. */
async function shrinkImage(dataUrl: string): Promise<string> {
  const img = new Image();
  img.src = dataUrl;
  await img.decode();
  const size = 64;
  const c = document.createElement("canvas");
  c.width = c.height = size;
  const ctx = c.getContext("2d")!;
  const scale = Math.min(size / img.naturalWidth, size / img.naturalHeight) || 1;
  const w = img.naturalWidth * scale;
  const h = img.naturalHeight * scale;
  ctx.drawImage(img, (size - w) / 2, (size - h) / 2, w, h);
  return c.toDataURL("image/png");
}

/**
 * Icon picker. Resolves with the new icon, `null` to reset to the default, or `undefined` if cancelled.
 */
export function pickIcon(current: unknown): Promise<SessionIcon | null | undefined> {
  return new Promise((resolve) => {
    const cur = current as SessionIcon | null | undefined;
    let chosen: SessionIcon | null = cur ?? null;
    let color = cur && cur.kind === "mdi" ? cur.color ?? "" : "";
    const body = el("div", "icon-picker");
    const preview = el("div", "icon-preview");
    const search = document.createElement("input");
    search.type = "search";
    search.placeholder = "Search 7,000+ icons — e.g. nas, router, docker, home-assistant";
    const grid = el("div", "icon-grid");
    const colors = el("div", "icon-colors");
    const actions = el("div", "icon-actions");
    const imageBtn = el("button", "", "Use a picture…");
    imageBtn.type = "button";
    const resetBtn = el("button", "", "Default icon");
    resetBtn.type = "button";
    actions.append(imageBtn, resetBtn);
    body.append(preview, search, grid, colors, actions, el("div", "note", "Icons: Material Design Icons by Pictogrammers (Apache 2.0)."));

    const showPreview = () => {
      preview.innerHTML = "";
      const shown = chosen && chosen.kind === "mdi" ? { ...chosen, color } : chosen;
      preview.append(renderIcon(shown, "ssh", 40), el("span", "dim", chosen ? (chosen.kind === "mdi" ? chosen.name : "your picture") : "default"));
    };
    const fill = (entries: [string, string][]) => {
      grid.innerHTML = "";
      if (!entries.length) grid.appendChild(el("div", "dim", "No icons match."));
      for (const [name, path] of entries) {
        const b = el("button", "icon-cell" + (chosen?.kind === "mdi" && chosen.name === name ? " sel" : ""));
        b.type = "button";
        b.title = name;
        b.appendChild(svgIcon(path, color || null, 24));
        b.addEventListener("click", () => {
          chosen = { kind: "mdi", name, path, color: color || null };
          grid.querySelectorAll(".icon-cell.sel").forEach((x) => x.classList.remove("sel"));
          b.classList.add("sel");
          showPreview();
        });
        b.addEventListener("dblclick", () => (document.querySelector(".backdrop:last-child .modal .primary") as HTMLButtonElement | null)?.click());
        grid.appendChild(b);
      }
    };
    const suggested = () => fill(Object.entries(SUGGESTED_ICONS));
    let seq = 0;
    search.addEventListener("input", async () => {
      const q = search.value.trim().toLowerCase().replace(/\s+/g, "-");
      if (!q) return suggested();
      const mine = ++seq;
      grid.innerHTML = "";
      grid.appendChild(el("div", "dim", "Loading icons…"));
      const all = await loadAll();
      if (mine !== seq) return;
      const hits = Object.entries(all).filter(([n]) => n.includes(q));
      hits.sort((a, b) => (a[0].startsWith(q) ? 0 : 1) - (b[0].startsWith(q) ? 0 : 1) || a[0].length - b[0].length);
      fill(hits.slice(0, 160));
    });
    for (const [c, label] of ICON_COLORS) {
      const sw = el("button", "swatch" + (c === color ? " sel" : ""));
      sw.type = "button";
      sw.title = label;
      sw.style.background = c || "var(--text)";
      sw.addEventListener("click", () => {
        color = c;
        colors.querySelectorAll(".swatch").forEach((x) => x.classList.remove("sel"));
        sw.classList.add("sel");
        if (chosen?.kind === "mdi") chosen = { ...chosen, color: c || null };
        grid.querySelectorAll("path").forEach((p) => p.setAttribute("fill", c || "currentColor"));
        showPreview();
      });
      colors.appendChild(sw);
    }
    imageBtn.addEventListener("click", async () => {
      const path = await openDialog({ title: "Choose a picture", filters: [{ name: "Images", extensions: ["png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "svg"] }] });
      if (typeof path !== "string") return;
      try {
        const data = await shrinkImage(await invoke<string>("read_image_file", { path }));
        chosen = { kind: "image", data };
        showPreview();
      } catch (e) {
        toast(errText(e) || "Couldn't read that picture", "error");
      }
    });
    resetBtn.addEventListener("click", () => {
      chosen = null;
      showPreview();
    });
    suggested();
    showPreview();
    modal(
      "Session icon",
      body,
      () => {
        resolve(chosen && chosen.kind === "mdi" ? { ...chosen, color: color || null } : chosen);
        return true;
      },
      "Use icon",
      () => resolve(undefined),
    );
    setTimeout(() => search.focus(), 0);
  });
}
