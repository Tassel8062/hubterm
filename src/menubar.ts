// Windows-style menu bar: click or Alt+letter to open, arrows/Enter/Esc to navigate.
import { el } from "./ui";

export interface MenuAction {
  label: string;
  shortcut?: string;
  run: () => void;
  disabled?: () => boolean;
  checked?: () => boolean;
}
export type MenuEntry = MenuAction | "-";
export interface Menu {
  label: string;
  /** Letter used with Alt (shown underlined). */
  key: string;
  items: MenuEntry[];
}

export class MenuBar {
  private buttons: HTMLButtonElement[] = [];
  private openIndex = -1;
  private dropdown: HTMLElement | null = null;
  private active = -1; // highlighted item in the open dropdown
  /** Alt was pressed with no other key yet: releasing it opens the menus (Windows behaviour). */
  private altAlone = false;

  constructor(root: HTMLElement, private menus: Menu[]) {
    root.setAttribute("role", "menubar");
    menus.forEach((m, i) => {
      const b = el("button", "menu-top") as HTMLButtonElement;
      const k = m.label.toLowerCase().indexOf(m.key.toLowerCase());
      if (k >= 0) b.append(m.label.slice(0, k), el("u", "", m.label[k]), m.label.slice(k + 1));
      else b.textContent = m.label;
      b.setAttribute("aria-haspopup", "true");
      b.addEventListener("mousedown", (e) => {
        e.preventDefault();
        this.openIndex === i ? this.close() : this.open(i);
      });
      b.addEventListener("mouseenter", () => {
        if (this.openIndex >= 0 && this.openIndex !== i) this.open(i);
      });
      root.appendChild(b);
      this.buttons.push(b);
    });
    window.addEventListener("mousedown", (e) => {
      if (this.openIndex >= 0 && !root.contains(e.target as Node) && !this.dropdown?.contains(e.target as Node)) this.close();
    });
    window.addEventListener("blur", () => this.close());
    window.addEventListener("resize", () => this.close());
    // Capture phase so menus work even while a terminal has focus.
    window.addEventListener("keydown", (e) => this.onKey(e), true);
    window.addEventListener("keydown", (e) => {
      if (e.key === "Alt") {
        this.altAlone = !e.ctrlKey && !e.shiftKey && !e.metaKey;
        document.body.classList.add("alt-held");
      } else this.altAlone = false;
    }, true); // capture: the terminal stops some keys from bubbling
    window.addEventListener("keyup", (e) => {
      if (e.key !== "Alt") return;
      document.body.classList.remove("alt-held");
      if (this.altAlone) {
        e.preventDefault();
        this.altAlone = false;
        if (this.isOpen()) this.close();
        else this.openFirst(0);
      }
    });
    window.addEventListener("mousedown", () => (this.altAlone = false), true);
    window.addEventListener("blur", () => document.body.classList.remove("alt-held"));
  }

  isOpen() {
    return this.openIndex >= 0;
  }

  open(i: number) {
    this.closeDropdown();
    this.openIndex = i;
    this.buttons.forEach((b, j) => b.classList.toggle("open", j === i));
    const menu = this.menus[i];
    const dd = el("div", "menu-dropdown");
    dd.setAttribute("role", "menu");
    menu.items.forEach((it, idx) => {
      if (it === "-") {
        dd.appendChild(el("div", "menu-sep"));
        return;
      }
      const disabled = it.disabled?.() ?? false;
      const row = el("div", "menu-item" + (disabled ? " disabled" : ""));
      row.dataset.idx = String(idx);
      const check = el("span", "menu-check", it.checked?.() ? "✓" : "");
      row.append(check, el("span", "menu-label", it.label), el("span", "menu-shortcut", it.shortcut ?? ""));
      row.addEventListener("mouseenter", () => this.highlight(idx));
      row.addEventListener("mousedown", (e) => e.preventDefault());
      row.addEventListener("click", () => {
        if (!disabled) this.run(it);
      });
      dd.appendChild(row);
    });
    const r = this.buttons[i].getBoundingClientRect();
    dd.style.left = `${r.left}px`;
    dd.style.top = `${r.bottom}px`;
    document.body.appendChild(dd);
    const dr = dd.getBoundingClientRect();
    if (dr.right > window.innerWidth - 4) dd.style.left = `${Math.max(4, window.innerWidth - dr.width - 4)}px`;
    this.dropdown = dd;
    this.active = -1;
  }

  private closeDropdown() {
    this.dropdown?.remove();
    this.dropdown = null;
  }

  close() {
    this.closeDropdown();
    this.openIndex = -1;
    this.buttons.forEach((b) => b.classList.remove("open"));
  }

  private run(it: MenuAction) {
    this.close();
    // Let the dropdown disappear before actions that open dialogs or move focus.
    setTimeout(() => it.run(), 0);
  }

  private enabledIndexes(): number[] {
    if (this.openIndex < 0) return [];
    return this.menus[this.openIndex].items.flatMap((it, i) => (it !== "-" && !(it.disabled?.() ?? false) ? [i] : []));
  }

  private highlight(idx: number) {
    this.active = idx;
    this.dropdown?.querySelectorAll<HTMLElement>(".menu-item").forEach((r) => r.classList.toggle("active", r.dataset.idx === String(idx)));
  }

  private openFirst(i: number) {
    this.open(i);
    const first = this.enabledIndexes()[0];
    if (first !== undefined) this.highlight(first);
  }

  private onKey(e: KeyboardEvent) {
    const menuFor = (key: string) => this.menus.findIndex((m) => m.key.toLowerCase() === key.toLowerCase());
    // Alt+letter opens that menu — except inside a terminal, where Alt+F/B/T… belong to the shell
    // (word movement etc.). There, tap Alt on its own to reach the menus.
    if (e.altKey && !e.ctrlKey && !e.metaKey && e.key.length === 1 && !(document.activeElement as HTMLElement | null)?.closest(".term")) {
      const i = menuFor(e.key);
      if (i >= 0) {
        e.preventDefault();
        e.stopPropagation();
        this.openFirst(i);
        return;
      }
    }
    if (this.openIndex < 0) return;
    // With a menu open, a menu's letter switches to it.
    if (!e.altKey && !e.ctrlKey && e.key.length === 1 && menuFor(e.key) >= 0 && this.active === this.enabledIndexes()[0]) {
      e.preventDefault();
      e.stopPropagation();
      this.openFirst(menuFor(e.key));
      return;
    }
    const items = this.enabledIndexes();
    const pos = items.indexOf(this.active);
    const stop = () => {
      e.preventDefault();
      e.stopPropagation();
    };
    switch (e.key) {
      case "Escape":
        stop();
        this.close();
        break;
      case "ArrowDown":
        stop();
        if (items.length) this.highlight(items[(pos + 1) % items.length]);
        break;
      case "ArrowUp":
        stop();
        if (items.length) this.highlight(items[(pos - 1 + items.length) % items.length]);
        break;
      case "ArrowRight":
      case "ArrowLeft": {
        stop();
        const n = this.menus.length;
        this.open((this.openIndex + (e.key === "ArrowRight" ? 1 : n - 1)) % n);
        const first = this.enabledIndexes()[0];
        if (first !== undefined) this.highlight(first);
        break;
      }
      case "Enter":
      case " ": {
        stop();
        const it = this.menus[this.openIndex].items[this.active];
        if (it && it !== "-") this.run(it);
        break;
      }
      default:
        // Swallow other keys so they don't reach the terminal while a menu is open.
        if (!e.ctrlKey && !e.altKey) stop();
    }
  }
}
