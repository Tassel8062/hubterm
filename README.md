# HubTerm

All-in-one terminal + SSH session manager for Windows (Tauri 2 + Rust + xterm.js).
This is **milestone 1**: tabbed/split terminals, local shells, and a saved-session manager with SSH.

## What works in this milestone
- Tabs and split panes (Ctrl+Shift+D), pane direction toggle, in-terminal search (Ctrl+Shift+F)
- Local shells auto-detected: PowerShell 7, Windows PowerShell, cmd, WSL, Git Bash (real ConPTY)
- Session tree with folders, open-session indicators, context menu (connect / edit / duplicate / delete)
- SSH: password (incl. keyboard-interactive) and private-key auth, jump hosts (ProxyJump chains)
- Trust-on-first-use host keys; a changed key is refused with a clear warning
- Session card printed above the shell prompt on every SSH connect
- Quick-connect bar (`user@host[:port]`), multi-exec (keystrokes to all open terminals)
- Output highlighting for errors / warnings / successes (toggle in toolbar)
- Passwords and passphrases are asked per connection and never written to disk

## Not built yet (buttons are greyed out or absent)
SFTP sidebar + remote editor, tunnel manager, key generator, macros, X11 server, RDP/VNC/Telnet/FTP/Mosh,
bundled Unix toolset, master-password credential vault, text/folder diff, network utilities.

## Build on Windows
Prerequisites: Rust (stable, MSVC toolchain), Node 20+, Visual Studio Build Tools ("Desktop development with C++"),
WebView2 runtime (already present on Windows 11).

```powershell
npm install
npm run tauri dev      # run with hot reload
npm run tauri build    # installers in target\release\bundle\
```

## Getting an .exe
- **On your PC:** double-click `build.bat`. It produces `HubTerm.exe` (portable, runs directly) and an installer next to it.
- **On GitHub:** push this folder to a GitHub repo. `.github/workflows/build-windows.yml` builds on a Windows runner
  and the exe appears under the run's *Artifacts* (or on the Release page when you push a `v*` tag).

## Layout
- `core/`      UI-independent Rust: session store, PTY shells, SSH client (russh). `cargo test -p hubterm-core`
- `src-tauri/` thin Tauri shell exposing core as commands/events
- `src/`       web UI (TypeScript, xterm.js)
- Saved sessions live in `%APPDATA%\dev.hubterm.app\sessions.json`
