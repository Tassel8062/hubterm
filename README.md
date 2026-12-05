# HubTerm

All-in-one terminal + SSH session manager for Windows (Tauri 2 + Rust + xterm.js).
Current version: **1.1.0** — terminals, SSH session manager, SFTP browser + editor, SSH tunnels, Remote Desktop, key tool.

## What works
- Tabs and split panes (Ctrl+Shift+D), pane direction toggle, in-terminal search (Ctrl+Shift+F)
- Local shells auto-detected: PowerShell 7, Windows PowerShell, cmd, WSL, Git Bash (real ConPTY)
- Session tree with folders, open-session indicators, context menu (connect / edit / duplicate / delete)
- SSH: password (incl. keyboard-interactive) and private-key auth, jump hosts (ProxyJump chains)
- **Host key check** (v0.7): the first connection to a server shows its fingerprint and asks before trusting it; a
  changed key shows old vs new and defaults to Cancel. Settings → Security → Trusted servers lists and forgets them
- Session card printed above the shell prompt on every SSH connect
- Quick-connect bar (`user@host[:port]`), multi-exec (keystrokes to all open terminals)
- Output highlighting for errors / warnings / successes (toggle in toolbar)
- Passwords and passphrases are never written to disk; Settings → Security → "Remember passwords" keeps them in
  memory until HubTerm closes (default), for 15 minutes, or never
- **Security hardening** (v0.7): file dialogs run in the app backend and the UI can only touch files you picked or
  dropped; network (UNC) paths refused for keys and transfers; private keys never leave the backend; links in the
  terminal open in your browser only after you confirm the address (http/https only); saved keys are locked to your
  Windows user; imported sessions/tunnels are sanitised; limits on folder depth, tunnel connections and file sizes;
  downloaded names that Windows treats specially (CON, NUL, COM1, hidden Unicode) are made safe
- **Taskbar menu** (v1.1): right-click HubTerm on the taskbar for your recent sessions (click to connect) and quick
  tasks — new local shell, new session, quick connect, settings. HubTerm now runs as a single window: starting it
  again brings the open one forward
- **Clearer layout** (v1.0): panels and toolbar in a lighter slate, each terminal a framed card, visible divider
- **Remote Desktop (RDP)** (v0.8): RDP sessions in the session tree, opened in Windows' Remote Desktop app; full screen
  or window, all monitors, clipboard/drive/printer sharing, sound, admin session; optional SSH jump host (a private
  tunnel is made and closed with the window); password typed in Remote Desktop or taken from Bitwarden (handed over via
  Windows Credential Manager for that connection only); MobaXterm RDP sessions are imported too
- **Automatic backups** (v0.8): Settings → Sessions & backup — back up sessions, tunnels, settings and trusted servers to
  a folder you choose (OneDrive, NAS share…) hourly/6-hourly/daily/weekly, keep the newest N; File → Back up everything
  now / Restore from a backup file…
- **Copy-on-select** (v0.8): on by default; copies when you release the mouse, shows a “Copied” badge, retries if another
  program is holding the clipboard and tells you if it still can't
- **Copy-on-select fix** (v0.7): text is copied once when the mouse button is released, in order — no more lost or
  stale copies. In tmux/htop/vim (mouse mode) hold Shift while dragging
- **Agent: only this key** (v0.7): pin a session to one key from the SSH agent (fingerprint or comment)
- **Smarter prompts** (v0.4): key files are checked first and only passphrase-protected keys ask for one
- **SSH agent login** (v0.4): Bitwarden desktop's SSH agent, 1Password, the Windows OpenSSH agent, or Pageant/MobAgent
- **Save terminal output** (v0.6.2): Edit → Save output to text file… (Ctrl+Shift+S), the ⤓ on each pane, or
  right-click a tab — scrollback + screen as plain text, wrapped lines rejoined; also "Copy all output"
- **Menu bar** (v0.6.1): File / Edit / View / Tools / Help with import, export, backups, settings, copy/paste,
  zoom (Ctrl+= / Ctrl+- / Ctrl+0), sidebar toggle, full screen, keyboard shortcut list; tap Alt to open menus
  (Alt+letter stays with the shell inside terminals)
- **Settings** (v0.6, ⚙ button): dark/light app theme, terminal colour schemes (HubTerm, Dracula, One Dark, Solarized,
  Gruvbox, Light), font/size/spacing/cursor, scrollback, copy-on-select, right-click paste, confirm before closing live
  sessions, your own highlight words/regexes, default shell, SFTP options and download folder; saved to settings.json
- **Session icons** (v0.6): pick from the Material Design Icons set Home Assistant uses (curated homelab icons + search
  across 7,000+), with a colour, or use your own picture (shrunk to 64×64)
- **Import from MobaXterm** (v0.5): reads MobaXterm.ini or an exported .mxtsessions file — folders, host, port, user,
  key file, startup command and SSH gateways (jump hosts); preview with duplicates skipped
- **Export / import / backups** (v0.5): export all sessions or one folder to a JSON file (no passwords), import it back
  (merge or replace); automatic backups before deletes and imports (newest 30), restore from the ⋯ menu
- **Bitwarden passwords** (v0.4): link a session to a Bitwarden login item; unlocked once per run via the official
  `bw` CLI (`winget install Bitwarden.CLI`), session key kept only in memory
- **SFTP sidebar** (v0.2): opens automatically after an SSH login, on the same connection (no second login)
  - browse, hidden-files toggle, editable path bar, keyboard (Enter, Backspace, F2, F5, Delete, Ctrl+A)
  - drag files/folders from Windows Explorer onto it to upload (drop on a folder row to upload into it)
  - download / download-to (folders too), progress bars, cancel, “Show in folder”; never overwrites local files
  - rename, new folder, delete (recursive, with confirmation), copy path
- **Remote file editor** (v0.2): double-click a text file to edit it in a tab with syntax highlighting; Ctrl+S saves
- **SSH tunnels** (v0.3): saved Local (-L), Remote (-R) and SOCKS4/5 (-D) forwards through any saved session (jump hosts
  included); start/stop, live connection and traffic counters, automatic reconnect, clear errors for busy ports
- **SSH keys** (v0.3): generate Ed25519 / RSA / ECDSA with passphrase, open existing OpenSSH/PEM/PuTTY .ppk keys and
  convert them, save with locked-down permissions, install the public key on a server in one click, switch a session to it

## Security model (v1.0)

HubTerm assumes servers, files you import and anything shown in a terminal may be hostile.

- **Server identity** — first connection shows the host key and asks; a changed key shows old vs new. On these prompts
  Enter cancels and the trust button only works after a short pause, so a stray key press can't accept.
- **Passwords** — never written to disk. Bitwarden passwords are fetched by the app backend, only for items linked to
  saved sessions, and never pass through the window. RDP passwords go to Windows Credential Manager for that one
  connection (a unique entry per window) and are removed when it closes, or at the next start after a crash.
- **Files** — the window can only use files you picked in a dialog or dropped on it; key files have separate
  permission and can never be uploaded. Network (UNC) paths are refused for keys and transfers, in every spelling.
- **Downloads** — get Windows' "from the internet" mark (SmartScreen / Office Protected View apply); names Windows
  treats specially (CON, NUL, hidden Unicode, desktop.ini, .url/.lnk/.scf) are made harmless; size and count limits.
- **Imports and restores** — network key paths removed, tunnels limited to this PC (remote tunnels to the server
  itself), RDP drive sharing off; startup commands and Bitwarden links are dropped unless you tick "this file is my
  own"; trusted server keys are only ever added, never replaced.
- **Window content** — strict Content Security Policy with Trusted Types: text from servers, file names and settings
  can never be turned into page markup. Links open in your browser only after you confirm the address (http/https).
- **Limits** — folder depth, files per download, tunnel connections (both directions), authorized_keys size.
- **Build** — GitHub Actions pinned to exact commits, read-only token except for publishing, dependency audit.

Not a boundary: anything that can already run code as you on this PC. Tunnels listen on loopback addresses, which
other programs on the same PC can reach — SOCKS has no password.

## Not built yet (buttons are greyed out or absent)
Dragging files *out* to Explorer (use Download), macros, X11 server, VNC/Telnet/FTP/Mosh,
bundled Unix toolset, text/folder diff, network utilities.

## Build on Windows
Prerequisites: Rust (stable, MSVC toolchain), Node 20+, Visual Studio Build Tools ("Desktop development with C++"),
WebView2 runtime (already present on Windows 11).

```powershell
npm install
npm run tauri dev      # run with hot reload
npm run tauri build    # installers in target\release\bundle\
```

## Getting an .exe
Every push to `main` publishes a GitHub Release with **x64** and **ARM64** (Surface / Snapdragon) builds.

- **On your PC:** double-click `build.bat`. It produces `HubTerm.exe` (portable, runs directly) and an installer next to it.
- **On GitHub:** push this folder to a GitHub repo. `.github/workflows/build-windows.yml` builds on a Windows runner
  and the exe appears under the run's *Artifacts* (or on the Release page when you push a `v*` tag).

## Layout
- `core/`      UI-independent Rust: session store, PTY shells, SSH client (russh). `cargo test -p hubterm-core`
- `src-tauri/` thin Tauri shell exposing core as commands/events
- `src/`       web UI (TypeScript, xterm.js)
- Saved sessions live in `%APPDATA%\dev.hubterm.app\sessions.json`
