// SSH tunnel manager tab: saved port forwards with start/stop and live status.
import { invoke } from "@tauri-apps/api/core";
import { withBitwarden } from "./secrets";
import { askConfirm, el, errText, field, humanSize, inp, modal, sel, toast, copyText, staticHtml, tpl } from "./ui";

export interface TunnelConfig {
  id: string;
  name: string;
  session_id: string;
  kind: "local" | "remote" | "dynamic";
  listen_host: string;
  listen_port: number;
  target_host: string;
  target_port: number;
}

export interface TunnelStatus {
  id: string;
  state: "starting" | "running" | "reconnecting" | "stopped" | "error";
  message: string | null;
  listen: string | null;
  active: number;
  total: number;
  bytes_up: number;
  bytes_down: number;
}

export interface SessionRef {
  id: string;
  name: string;
  kind: string;
  host: string;
  username: string;
}

export interface TunnelDeps {
  tunnels(): TunnelConfig[];
  sessions(): SessionRef[];
  save(): Promise<void>;
  /** Password/passphrase prompt for the session chain; undefined if cancelled. */
  secretsFor(sessionId: string): Promise<Record<string, string> | undefined>;
  onRunningCountChange(n: number): void;
}

const KIND_LABEL: Record<TunnelConfig["kind"], string> = {
  local: "Local",
  remote: "Remote",
  dynamic: "SOCKS",
};

export function describeTunnel(t: TunnelConfig, via: string): string {
  const listen = `${t.listen_host || "127.0.0.1"}:${t.listen_port}`;
  const target = `${t.target_host}:${t.target_port}`;
  if (t.kind === "local") return `This PC ${listen} → ${via} → ${target}`;
  if (t.kind === "remote") return `${via} ${listen} → this PC → ${target}`;
  return `SOCKS5 proxy on this PC ${listen} → out through ${via}`;
}

export class TunnelsView {
  private statuses = new Map<string, TunnelStatus>();
  private list = el("div", "tun-list");

  constructor(private root: HTMLElement, private deps: TunnelDeps) {
    const head = el("div", "tool-head");
    const title = el("div", "tool-title");
    title.append(el("h2", "", "SSH tunnels"), el("p", "", "Reach services through an SSH server — like ssh -L, -R and -D, saved and one click away. Tunnels keep running when you close this tab and reconnect by themselves if the connection drops."));
    const add = el("button", "primary", "＋ New tunnel");
    add.addEventListener("click", () => this.edit(null));
    head.append(title, add);
    this.root.append(head, this.list);
    void invoke<TunnelStatus[]>("tunnel_statuses")
      .then((all) => {
        for (const s of all) if (!s.id.startsWith("rdp-")) this.statuses.set(s.id, s);
        this.render();
      })
      .catch(() => {});
    this.render();
  }

  onStatus(st: TunnelStatus) {
    if (st.id.startsWith("rdp-")) return;
    if (st.state === "stopped") this.statuses.delete(st.id);
    else this.statuses.set(st.id, st);
    this.deps.onRunningCountChange([...this.statuses.values()].filter((s) => s.state === "running" || s.state === "reconnecting").length);
    if (st.state === "error") {
      const t = this.deps.tunnels().find((x) => x.id === st.id);
      toast(`Tunnel “${t?.name ?? st.id}” failed: ${st.message}`, "error");
      // Keep the error visible on the row until the user acts on it.
      this.statuses.set(st.id, st);
    }
    this.render();
  }

  private sessionName(id: string): string {
    return this.deps.sessions().find((s) => s.id === id)?.name ?? "(deleted session)";
  }

  render() {
    this.list.replaceChildren();
    const tunnels = this.deps.tunnels();
    if (!tunnels.length) {
      const empty = el("div", "tun-empty");
      staticHtml(empty, tpl`<p><b>No tunnels yet.</b></p>
        <p>Examples of what they're for:</p>
        <ul>
          <li><b>Local</b> — open your NAS admin page at <code>http://localhost:8080</code> through SSH, without exposing it to the network.</li>
          <li><b>SOCKS</b> — browse as if you were at home: point a browser's proxy at <code>127.0.0.1:1080</code>.</li>
          <li><b>Remote</b> — let the server reach a service on this PC (e.g. a dev web server).</li>
        </ul>`);
      this.list.appendChild(empty);
      return;
    }
    for (const t of tunnels) {
      const st = this.statuses.get(t.id);
      const state = st?.state ?? "stopped";
      const row = el("div", `tun-row ${state}`);
      const dot = el("span", "tun-dot");
      dot.title = state;
      const main = el("div", "tun-main");
      const top = el("div", "tun-top");
      top.append(el("span", "tun-name", t.name), el("span", `tun-kind ${t.kind}`, KIND_LABEL[t.kind]));
      const desc = el("div", "tun-desc", describeTunnel(t, this.sessionName(t.session_id)));
      main.append(top, desc);
      if (st && (state === "running" || state === "reconnecting")) {
        const where = state === "running" && st.listen ? `Listening on ${st.listen} · ` : "";
        main.appendChild(el("div", "tun-stats", `${where}${st.active} open / ${st.total} total connections · ↑ ${humanSize(st.bytes_up)} ↓ ${humanSize(st.bytes_down)}`));
      }
      if (st?.message) main.appendChild(el("div", "tun-msg", st.message));
      if (state === "starting") main.appendChild(el("div", "tun-stats", "Connecting…"));

      const actions = el("div", "tun-actions");
      const running = state === "running" || state === "starting" || state === "reconnecting";
      const toggle = el("button", running ? "" : "primary", running ? "Stop" : "Start");
      toggle.addEventListener("click", () => void (running ? this.stop(t) : this.start(t)));
      actions.appendChild(toggle);
      if (t.kind !== "remote") {
        const copy = el("button", "", "Copy address");
        copy.title = "Copy the local address to paste into a browser or app";
        copy.addEventListener("click", () => {
          const addr = st?.listen ?? `${t.listen_host || "127.0.0.1"}:${t.listen_port}`;
          const text = t.kind === "local" ? addr.replace(/^127\.0\.0\.1/, "localhost") : addr;
          void copyText(text).then((ok) => ok && toast("Copied " + text));
        });
        actions.appendChild(copy);
      }
      const edit = el("button", "", "Edit");
      edit.disabled = running;
      edit.title = running ? "Stop the tunnel to edit it" : "";
      edit.addEventListener("click", () => this.edit(t));
      const del = el("button", "danger-text", "Delete");
      del.disabled = running;
      del.addEventListener("click", () => void this.remove(t));
      actions.append(edit, del);
      row.append(dot, main, actions);
      this.list.appendChild(row);
    }
  }

  private async start(t: TunnelConfig) {
    const secrets = await this.deps.secretsFor(t.session_id);
    if (!secrets) return;
    try {
      this.statuses.set(t.id, { id: t.id, state: "starting", message: null, listen: null, active: 0, total: 0, bytes_up: 0, bytes_down: 0 });
      this.render();
      await withBitwarden("tunnel_start", { tunnelId: t.id, secrets });
    } catch (e) {
      this.statuses.delete(t.id);
      this.render();
      toast(errText(e), "error");
    }
  }

  private async stop(t: TunnelConfig) {
    await invoke("tunnel_stop", { tunnelId: t.id }).catch(() => {});
  }

  private async remove(t: TunnelConfig) {
    if (!(await askConfirm("Delete tunnel", `Delete tunnel “${t.name}”?`, "Delete"))) return;
    const all = this.deps.tunnels();
    const idx = all.findIndex((x) => x.id === t.id);
    if (idx >= 0) all.splice(idx, 1);
    this.statuses.delete(t.id);
    await this.deps.save();
    this.render();
  }

  edit(existing: TunnelConfig | null, preset?: Partial<TunnelConfig>) {
    const ssh = this.deps.sessions().filter((s) => s.kind === "ssh");
    if (!ssh.length) return toast("Save an SSH session first — tunnels go through one.", "error");
    const t: TunnelConfig = existing
      ? { ...existing }
      : { id: crypto.randomUUID(), name: "", session_id: ssh[0].id, kind: "local", listen_host: "127.0.0.1", listen_port: 8080, target_host: "127.0.0.1", target_port: 80, ...preset };
    const body = el("div", "tun-form");
    const kind = sel(
      [
        ["local", "Local — reach a service behind the server"],
        ["dynamic", "SOCKS proxy — send apps through the server"],
        ["remote", "Remote — let the server reach this PC"],
      ],
      t.kind,
    );
    const name = inp(t.name, "text", "e.g. NAS admin page");
    const via = sel(ssh.map((s) => [s.id, `${s.name} (${s.username}@${s.host})`] as [string, string]), t.session_id);
    const lHost = inp(t.listen_host, "text", "127.0.0.1");
    const lPort = inp(String(t.listen_port), "number");
    const tHost = inp(t.target_host, "text", "127.0.0.1");
    const tPort = inp(String(t.target_port), "number");
    const listenRow = el("div", "pair");
    listenRow.append(lHost, el("span", "", ":"), lPort);
    const targetRow = el("div", "pair");
    targetRow.append(tHost, el("span", "", ":"), tPort);
    const listenField = field("Listen on", listenRow);
    const targetField = field("Forward to", targetRow);
    const explain = el("div", "tun-explain");
    const warn = el("div", "tun-warn");
    body.append(field("Type", kind), field("Name", name), field("Through", via), listenField, targetField, explain, warn);

    const sync = () => {
      const k = kind.value as TunnelConfig["kind"];
      targetField.style.display = k === "dynamic" ? "none" : "";
      (listenField.firstChild as HTMLElement).textContent = k === "remote" ? "Server listens on" : "Listen on (this PC)";
      (targetField.firstChild as HTMLElement).textContent = k === "remote" ? "Send to (from this PC)" : "Forward to (from server)";
      const viaName = ssh.find((s) => s.id === via.value)?.name ?? "the server";
      const L = `${lHost.value || "127.0.0.1"}:${lPort.value || "?"}`;
      const T = `${tHost.value || "?"}:${tPort.value || "?"}`;
      explain.textContent =
        k === "local"
          ? `Connections to ${L} on this PC travel through ${viaName} and arrive at ${T}. “127.0.0.1” in Forward to means ${viaName} itself.`
          : k === "remote"
            ? `${viaName} listens on ${L}; connections to it come back through SSH to ${T} as seen from this PC.`
            : `Set an app's SOCKS5 proxy to ${L}. Its traffic leaves from ${viaName}, so it can reach anything ${viaName} can.`;
      const open = ["0.0.0.0", "::", "*"].includes(lHost.value.trim());
      warn.textContent = open ? (k === "remote" ? "The server will accept connections from other machines (needs GatewayPorts on the server)." : "Other devices on your network will be able to use this tunnel.") : "";
    };
    for (const i of [kind, via, lHost, lPort, tHost, tPort]) i.addEventListener("input", sync);
    sync();

    modal(existing ? "Edit tunnel" : "New tunnel", body, async () => {
      t.kind = kind.value as TunnelConfig["kind"];
      t.session_id = via.value;
      t.listen_host = lHost.value.trim() || "127.0.0.1";
      t.listen_port = parseInt(lPort.value, 10);
      t.target_host = tHost.value.trim();
      t.target_port = parseInt(tPort.value, 10);
      const portOk = (p: number) => Number.isInteger(p) && p >= 1 && p <= 65535;
      if (!portOk(t.listen_port)) return (toast("Listen port must be 1–65535", "error"), false);
      if (t.kind !== "dynamic" && (!t.target_host || !portOk(t.target_port))) return (toast("Enter where to forward to (host and port 1–65535)", "error"), false);
      if (t.kind === "dynamic") {
        t.target_host = "";
        t.target_port = 0;
      }
      t.name = name.value.trim() || (t.kind === "dynamic" ? `SOCKS ${t.listen_port}` : `${t.listen_port} → ${t.target_host}:${t.target_port}`);
      const all = this.deps.tunnels();
      const i = all.findIndex((x) => x.id === t.id);
      if (i >= 0) all[i] = t;
      else all.push(t);
      await this.deps.save();
      this.render();
      return true;
    });
  }
}
