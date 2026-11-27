# HubTerm

All-in-one terminal + SSH session manager for Windows (Tauri 2 + Rust + xterm.js).
Current version: **0.6.2** — terminals, SSH session manager, SFTP browser + editor, SSH tunnels, key tool.

## What works
- Tabs and split panes (Ctrl+Shift+D), pane direction toggle, in-terminal search (Ctrl+Shift+F)
- Local shells auto-detected: PowerShell 7, Windows PowerShell, cmd, WSL, Git Bash (real ConPTY)
- Session tree with folders, open-session indicators, context menu (connect / edit / duplicate / delete)
- SSH: password (incl. keyboard-interactive) and private-key auth, jump hosts (ProxyJump chains)
- Trust-on-first-use host keys; a changed key is refused with a clear warning
- Session card printed above the shell prompt on every SSH connect
- Quick-connect bar (`user@host[:port]`), multi-exec (keystrokes to all open terminals)
- Output highlighting for errors / warnings / successes (toggle in toolbar)
- Passwords and passphrases are never written to disk; they are kept in memory until HubTerm closes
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

## Not built yet (buttons are greyed out or absent)
Dragging files *out* to Explorer (use Download), macros, X11 server, RDP/VNC/Telnet/FTP/Mosh,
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
