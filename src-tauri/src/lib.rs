use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use hubterm_core::autobackup::{self, BackupConfig, Bundle};
use hubterm_core::bitwarden::{Bitwarden, BwItem, BwStatus};
use hubterm_core::grants::{is_network_path, Grants};
use hubterm_core::keys::{self, KeyInfo};
use hubterm_core::mobaxterm::{self, MobaImport};
use hubterm_core::store::BackupInfo;
use hubterm_core::{HostKeyPrompt, KnownHost, KnownHosts, Library, Manager, RemoteEntry, SessionKind, ShellInfo, Sink, TransferEvent, TunnelStatus};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use tauri::{AppHandle, Emitter, Manager as _, State};
use tauri_plugin_dialog::DialogExt;

mod jumplist;
mod rdp_launch;

// Security model: the web UI can't name local paths for the backend to read or write. Files are
// chosen in dialogs run here, or dropped on the window, and recorded in `Grants`; anything else is
// refused. Private keys stay in the backend. Links open only if they're http(s).

#[derive(Serialize, Clone)]
struct DataEvent {
    id: String,
    data: String, // base64
}

#[derive(Serialize, Clone)]
struct ClosedEvent {
    id: String,
    reason: Option<String>,
}

struct TauriSink(AppHandle);

impl Sink for TauriSink {
    fn data(&self, id: &str, bytes: &[u8]) {
        let _ = self.0.emit("term-data", DataEvent { id: id.into(), data: B64.encode(bytes) });
    }
    fn closed(&self, id: &str, reason: Option<String>) {
        let _ = self.0.emit("term-closed", ClosedEvent { id: id.into(), reason });
    }
    fn ready(&self, id: &str) {
        let _ = self.0.emit("ssh-ready", id.to_string());
    }
    fn transfer(&self, ev: &TransferEvent) {
        let _ = self.0.emit("sftp-transfer", ev.clone());
    }
    fn tunnel(&self, st: &TunnelStatus) {
        let _ = self.0.emit("tunnel-status", st.clone());
    }
    fn host_key_prompt(&self, p: &HostKeyPrompt) -> bool {
        self.0.emit("host-key-prompt", p.clone()).is_ok()
    }
}

/// What the UI is told about a key; the private part never leaves the backend.
#[derive(Serialize, Clone)]
struct KeyView {
    id: String,
    public_openssh: String,
    fingerprint: String,
    algorithm: String,
    comment: String,
    encrypted: bool,
}

struct AppState {
    settings_path: PathBuf,
    manager: Arc<Manager>,
    bitwarden: Arc<Bitwarden>,
    grants: Arc<Grants>,
    /// Private key files picked or saved in the Keys tool. Kept apart from `grants` so a key can
    /// never be used as an upload source.
    key_grants: Arc<Grants>,
    /// Keys generated or opened this run, by id, so they can be saved without passing through the UI.
    keys: Mutex<HashMap<String, KeyInfo>>,
    library_path: PathBuf,
    library: Mutex<Library>,
    backup_path: PathBuf,
    backup: Mutex<BackupConfig>,
    /// Serializes manual and scheduled backup runs so they can't collide on temp files.
    backup_run: Mutex<()>,
    /// Backup files opened for restoring, waiting for the person to confirm.
    restores: Mutex<HashMap<String, Bundle>>,
    /// Sessions opened lately, newest first (for the taskbar menu).
    recent_path: PathBuf,
    recent: Mutex<Vec<String>>,
    /// A taskbar-menu action HubTerm was started with, until the window picks it up.
    launch: Mutex<Option<jumplist::LaunchAction>>,
}

// ------------------------------------------------------------- taskbar menu

const MAX_RECENT: usize = 8;

/// Rebuilds the taskbar right-click menu from the recent list and the current session names.
fn refresh_jumplist(state: &AppState) {
    let lib = lock(&state.library).clone();
    let recent = lock(&state.recent)
        .iter()
        .filter_map(|id| lib.find(id))
        .map(|c| jumplist::RecentSession {
            id: c.id.clone(),
            name: c.name.clone(),
            detail: if c.kind == SessionKind::Rdp { format!("Remote Desktop · {}", c.host) } else if c.username.is_empty() { c.host.clone() } else { format!("{}@{}", c.username, c.host) },
            rdp: c.kind == SessionKind::Rdp,
        })
        .collect();
    jumplist::update(recent);
}

fn touch_recent(state: &AppState, id: &str) {
    {
        let mut r = lock(&state.recent);
        r.retain(|x| x != id);
        r.insert(0, id.to_string());
        r.truncate(MAX_RECENT * 2);
        if let Some(d) = state.recent_path.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::write(&state.recent_path, serde_json::to_vec(&*r).unwrap_or_default());
    }
    refresh_jumplist(state);
}

/// The action HubTerm was started with from the taskbar menu, once.
#[tauri::command]
fn launch_action_take(state: State<AppState>) -> Option<jumplist::LaunchAction> {
    lock(&state.launch).take()
}

fn err<E: std::fmt::Display>(e: E) -> String {
    format!("{e:#}")
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Runs blocking work (dialogs, `bw`, key generation) off the UI thread.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(f).await.map_err(err)?
}

fn save_dialog(app: &AppHandle, title: &str, default_name: &str, filter: (&str, &[&str])) -> Option<PathBuf> {
    // Only a plain file name may be suggested; the folder is the person's choice.
    let name: String = Path::new(default_name).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let path = app.dialog().file().set_title(title).set_file_name(name).add_filter(filter.0, filter.1).blocking_save_file()?;
    path.into_path().ok().filter(|p| !is_network_path(&p.to_string_lossy()))
}

fn open_dialog(app: &AppHandle, title: &str, filter: Option<(&str, &[&str])>) -> Option<PathBuf> {
    let mut d = app.dialog().file().set_title(title);
    if let Some((name, exts)) = filter {
        d = d.add_filter(name, exts);
    }
    d.blocking_pick_file()?.into_path().ok().filter(|p| !is_network_path(&p.to_string_lossy()))
}

#[tauri::command]
fn library_get(state: State<AppState>) -> Library {
    lock(&state.library).clone()
}

#[tauri::command]
fn library_save(state: State<AppState>, library: Library, force_backup: Option<bool>) -> Result<(), String> {
    if let Some(bad) = library.sessions.iter().find(|s| s.key_path.as_deref().is_some_and(is_network_path)) {
        return Err(format!("{}: key files on network shares aren't allowed — copy the key to this PC", bad.name));
    }
    library.save_with_backup_opts(&state.library_path, force_backup.unwrap_or(false)).map_err(err)?;
    *lock(&state.library) = library;
    refresh_jumplist(&state); // names may have changed or sessions been deleted
    Ok(())
}

#[tauri::command]
fn shells_list(state: State<AppState>) -> Vec<ShellInfo> {
    state.manager.list_shells()
}

#[tauri::command]
fn open_local(state: State<AppState>, shell_id: Option<String>, cols: u16, rows: u16) -> Result<String, String> {
    state.manager.open_local(shell_id.as_deref(), cols, rows).map_err(err)
}

/// Adds the passwords / passphrases of Bitwarden-linked sessions along the connection chain that
/// starts at `start` (the session, then its jump hosts). Vault passwords are fetched here and
/// never pass through the UI, and only items linked from saved sessions can be read.
async fn with_bitwarden(state: &AppState, library: &Library, start: &str, mut secrets: HashMap<String, String>) -> Result<HashMap<String, String>, String> {
    let mut wanted = vec![];
    let mut seen = std::collections::HashSet::new();
    let mut cur = Some(start.to_string());
    for _ in 0..8 {
        let Some(id) = cur.take() else { break };
        if !seen.insert(id.clone()) {
            break;
        }
        let Some(cfg) = library.find(&id) else { break };
        let linked = cfg.secret_source.as_deref() == Some("bitwarden") && cfg.auth != hubterm_core::AuthMethod::Agent;
        if let Some(item) = cfg.bitwarden_item.clone().filter(|i| linked && !i.is_empty()) {
            if secrets.get(&cfg.id).map_or(true, |s| s.is_empty()) {
                wanted.push((cfg.id.clone(), cfg.name.clone(), item));
            }
        }
        cur = cfg.jump_host_id.clone().filter(|j| !j.is_empty());
    }
    if wanted.is_empty() {
        return Ok(secrets);
    }
    let bw = state.bitwarden.clone();
    let got = blocking(move || {
        let mut out = vec![];
        for (id, name, item) in wanted {
            let pw = bw.password(&item).map_err(|e| {
                let e = e.to_string();
                if e.contains("locked") { e } else { format!("Bitwarden ({name}): {e}") }
            })?;
            out.push((id, pw));
        }
        Ok(out)
    })
    .await?;
    secrets.extend(got);
    Ok(secrets)
}

#[tauri::command]
async fn open_ssh(state: State<'_, AppState>, session_id: String, secrets: HashMap<String, String>, cols: u16, rows: u16) -> Result<String, String> {
    let library = lock(&state.library).clone();
    let secrets = with_bitwarden(&state, &library, &session_id, secrets).await?;
    let id = state.manager.open_ssh(library, &session_id, secrets, cols, rows).map_err(err)?;
    touch_recent(&state, &session_id);
    Ok(id)
}

/// Opens a Remote Desktop session in Windows' own client. A Bitwarden password is handed over
/// through Windows Credential Manager for this connection only.
#[tauri::command]
async fn rdp_open(state: State<'_, AppState>, session_id: String, secrets: HashMap<String, String>) -> Result<String, String> {
    let library = lock(&state.library).clone();
    let mut secrets = with_bitwarden(&state, &library, &session_id, secrets).await?;
    let password = secrets.remove(&session_id);
    let rdp_dir = state.settings_path.parent().map(|d| d.join("rdp")).ok_or("no config folder")?;
    let msg = rdp_launch::open(state.manager.clone(), rdp_launch::Launch { library, session_id: session_id.clone(), secrets, password, rdp_dir }).await.map_err(err)?;
    touch_recent(&state, &session_id);
    Ok(msg)
}

#[tauri::command]
fn term_write(state: State<AppState>, id: String, data: String) -> Result<(), String> {
    let bytes = B64.decode(data).map_err(err)?;
    state.manager.write(&id, &bytes).map_err(err)
}

#[tauri::command]
fn term_resize(state: State<AppState>, id: String, cols: u16, rows: u16) -> Result<(), String> {
    state.manager.resize(&id, cols, rows).map_err(err)
}

#[tauri::command]
fn term_close(state: State<AppState>, id: String) {
    state.manager.close(&id);
}

// ------------------------------------------------------------- host keys

#[tauri::command]
fn host_key_answer(state: State<AppState>, prompt_id: String, trust: bool) {
    state.manager.answer_host_key(&prompt_id, trust);
}

/// Writes text to the Windows clipboard. Another program (clipboard history, a password manager,
/// a remote-desktop window) can hold the clipboard open for a moment, so retry briefly.
#[tauri::command]
async fn clipboard_write(app: AppHandle, text: String) -> Result<(), String> {
    use tauri_plugin_clipboard_manager::ClipboardExt;
    if text.len() > 64 * 1024 * 1024 {
        return Err("selection is too large to copy".into());
    }
    let mut last = String::new();
    for attempt in 0..8 {
        match app.clipboard().write_text(text.clone()) {
            Ok(()) => return Ok(()),
            Err(e) => last = e.to_string(),
        }
        tokio::time::sleep(std::time::Duration::from_millis(40 * (attempt + 1))).await;
    }
    Err(format!("the clipboard is in use by another program ({last})"))
}

#[tauri::command]
fn known_hosts_list(state: State<AppState>) -> Vec<KnownHost> {
    state.manager.known_hosts().list()
}

#[tauri::command]
fn forget_host(state: State<AppState>, host: String, port: u16) {
    state.manager.known_hosts().forget(&host, port);
}

// ------------------------------------------------------------------ sftp

#[tauri::command]
async fn sftp_home(state: State<'_, AppState>, id: String) -> Result<String, String> {
    state.manager.sftp_home(&id).await.map_err(err)
}

#[tauri::command]
async fn sftp_list(state: State<'_, AppState>, id: String, dir: String) -> Result<Vec<RemoteEntry>, String> {
    state.manager.sftp_list(&id, &dir).await.map_err(err)
}

#[tauri::command]
async fn sftp_read(state: State<'_, AppState>, id: String, path: String) -> Result<String, String> {
    state.manager.sftp_read(&id, &path).await.map_err(err)
}

#[tauri::command]
async fn sftp_write(state: State<'_, AppState>, id: String, path: String, text: String) -> Result<(), String> {
    state.manager.sftp_write(&id, &path, text.as_bytes()).await.map_err(err)
}

#[tauri::command]
async fn sftp_mkdir(state: State<'_, AppState>, id: String, path: String) -> Result<(), String> {
    state.manager.sftp_mkdir(&id, &path).await.map_err(err)
}

#[tauri::command]
async fn sftp_rename(state: State<'_, AppState>, id: String, from: String, to: String) -> Result<(), String> {
    state.manager.sftp_rename(&id, &from, &to).await.map_err(err)
}

#[tauri::command]
async fn sftp_remove(state: State<'_, AppState>, id: String, path: String) -> Result<(), String> {
    state.manager.sftp_remove(&id, &path).await.map_err(err)
}

/// Lets the person choose a folder. With `remember`, it stays allowed after a restart
/// (used for the download folder in Settings).
#[tauri::command]
async fn pick_folder(app: AppHandle, state: State<'_, AppState>, title: String, remember: bool) -> Result<Option<String>, String> {
    let grants = state.grants.clone();
    blocking(move || {
        let Some(dir) = app.dialog().file().set_title(title).blocking_pick_folder().and_then(|p| p.into_path().ok()) else {
            return Ok(None);
        };
        if is_network_path(&dir.to_string_lossy()) {
            return Err("network folders aren't supported".into());
        }
        if remember {
            grants.grant_dir_persistent(&dir);
        } else {
            grants.grant(&dir);
        }
        Ok(Some(dir.to_string_lossy().into_owned()))
    })
    .await
}

#[tauri::command]
async fn sftp_download(app: AppHandle, state: State<'_, AppState>, id: String, paths: Vec<String>, local_dir: Option<String>) -> Result<Vec<String>, String> {
    let dir = match local_dir {
        Some(d) => {
            let d = PathBuf::from(d);
            if !state.grants.allows(&d) {
                return Err("choose the download folder again (Settings → SSH & SFTP, or Download to…)".into());
            }
            d
        }
        None => app.path().download_dir().map_err(err)?,
    };
    state.manager.sftp_download(&id, paths, dir).await.map_err(err)
}

/// Files or a folder to upload, picked in a dialog.
#[tauri::command]
async fn upload_pick(app: AppHandle, state: State<'_, AppState>, folder: bool) -> Result<Vec<String>, String> {
    let grants = state.grants.clone();
    blocking(move || {
        let d = app.dialog().file().set_title(if folder { "Upload folder" } else { "Upload files" });
        let picked: Vec<PathBuf> = if folder {
            d.blocking_pick_folder().and_then(|p| p.into_path().ok()).into_iter().collect()
        } else {
            d.blocking_pick_files().unwrap_or_default().into_iter().filter_map(|p| p.into_path().ok()).collect()
        };
        let picked: Vec<PathBuf> = picked.into_iter().filter(|p| !is_network_path(&p.to_string_lossy())).collect();
        for p in &picked {
            grants.grant(p);
        }
        Ok(picked.into_iter().map(|p| p.to_string_lossy().into_owned()).collect())
    })
    .await
}

#[tauri::command]
async fn sftp_upload(state: State<'_, AppState>, id: String, local_paths: Vec<String>, remote_dir: String) -> Result<Vec<String>, String> {
    let paths: Vec<PathBuf> = local_paths.into_iter().map(PathBuf::from).collect();
    // A drop is recorded by the window's own drag-and-drop handler; give it a moment if the UI was quicker.
    if !paths.iter().all(|p| state.grants.allows(p)) {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
    if let Some(p) = paths.iter().find(|p| !state.grants.allows(p)) {
        return Err(format!("HubTerm only uploads files you drop on it or pick yourself ({})", p.display()));
    }
    state.manager.sftp_upload(&id, paths, remote_dir).await.map_err(err)
}

#[tauri::command]
fn cancel_transfer(state: State<AppState>, transfer_id: String) {
    state.manager.cancel_transfer(&transfer_id);
}

/// Opens Explorer with a downloaded file selected. Only for files inside the downloads folder or a
/// folder the person picked.
#[tauri::command]
fn reveal_path(app: AppHandle, state: State<AppState>, path: String) -> Result<(), String> {
    if is_network_path(&path) || path.contains('"') || path.chars().any(|c| c.is_control()) || path.ends_with('\\') {
        return Err("can't show that file".into());
    }
    let p = PathBuf::from(&path);
    let in_downloads = app.path().download_dir().ok().and_then(|d| std::fs::canonicalize(d).ok()).zip(std::fs::canonicalize(&p).ok()).is_some_and(|(d, f)| f.starts_with(d));
    if !p.exists() || !(in_downloads || state.grants.allows(&p)) {
        return Err("can't show that file".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let root = std::env::var("SystemRoot")
            .ok()
            .filter(|r| Path::new(r).is_absolute())
            .unwrap_or_else(|| r"C:\Windows".into());
        let explorer = format!(r"{root}\explorer.exe");
        // One quoted argument, so commas or spaces in the name can't be read as extra options.
        std::process::Command::new(explorer).raw_arg(format!("/select,\"{path}\"")).spawn().map_err(err)?;
    }
    #[cfg(not(windows))]
    {
        let dir = p.parent().map(|d| d.to_path_buf()).unwrap_or_default();
        std::process::Command::new("xdg-open").arg(dir).spawn().map_err(err)?;
    }
    Ok(())
}

/// Opens a link from the terminal in the default browser — web links only.
#[tauri::command]
fn open_link(url: String) -> Result<(), String> {
    let lower = url.trim().to_ascii_lowercase();
    if !(lower.starts_with("https://") || lower.starts_with("http://")) || url.chars().any(|c| c.is_control()) {
        return Err("only web links (http/https) can be opened".into());
    }
    tauri_plugin_opener::open_url(url.trim(), None::<&str>).map_err(err)
}

// --------------------------------------------------------------- tunnels

#[tauri::command]
async fn tunnel_start(state: State<'_, AppState>, tunnel_id: String, secrets: HashMap<String, String>) -> Result<(), String> {
    let library = lock(&state.library).clone();
    let session = library.tunnels.iter().find(|t| t.id == tunnel_id).map(|t| t.session_id.clone()).ok_or("unknown tunnel")?;
    let secrets = with_bitwarden(&state, &library, &session, secrets).await?;
    state.manager.start_tunnel(library, &tunnel_id, secrets).map_err(err)
}

#[tauri::command]
fn tunnel_stop(state: State<AppState>, tunnel_id: String) {
    state.manager.stop_tunnel(&tunnel_id);
}

#[tauri::command]
fn tunnel_statuses(state: State<AppState>) -> Vec<TunnelStatus> {
    state.manager.tunnel_statuses()
}

// ------------------------------------------------------------------ keys

fn remember_key(state: &AppState, info: KeyInfo) -> KeyView {
    let id = uuid::Uuid::new_v4().to_string();
    let view = KeyView {
        id: id.clone(),
        public_openssh: info.public_openssh.clone(),
        fingerprint: info.fingerprint.clone(),
        algorithm: info.algorithm.clone(),
        comment: info.comment.clone(),
        encrypted: info.encrypted,
    };
    let mut keys = lock(&state.keys);
    // Only the active key in the Keys tab needs to stay in memory.
    keys.clear();
    keys.insert(id, info);
    view
}

#[tauri::command]
async fn key_generate(state: State<'_, AppState>, kind: String, comment: String, passphrase: Option<String>) -> Result<KeyView, String> {
    // RSA 4096 can take a few seconds; keep it off the UI thread.
    let info = blocking(move || keys::generate(&kind, &comment, passphrase.as_deref()).map_err(err)).await?;
    Ok(remember_key(&state, info))
}

/// Picks a private key file (OpenSSH, PEM or PuTTY .ppk). Returns its path for `key_load`, or for a
/// session's "Key file" field.
#[tauri::command]
async fn key_file_pick(app: AppHandle, state: State<'_, AppState>) -> Result<Option<String>, String> {
    let grants = state.key_grants.clone();
    blocking(move || {
        let start = app.path().home_dir().map(|h| h.join(".ssh")).ok();
        let mut d = app.dialog().file().set_title("Choose a private key (OpenSSH, PEM or PuTTY .ppk)");
        if let Some(s) = start.filter(|s| s.is_dir()) {
            d = d.set_directory(s);
        }
        let p = d.blocking_pick_file().and_then(|p| p.into_path().ok()).filter(|p| !is_network_path(&p.to_string_lossy()));
        if let Some(p) = &p {
            grants.grant(p);
        }
        Ok(p.map(|p| p.to_string_lossy().into_owned()))
    })
    .await
}

#[tauri::command]
async fn key_load(state: State<'_, AppState>, path: String, passphrase: Option<String>) -> Result<KeyView, String> {
    let p = PathBuf::from(&path);
    if !state.key_grants.allows(&p) {
        return Err("pick the key file first".into());
    }
    // Re-exported with the same passphrase, so "Save as OpenSSH" keeps it protected.
    let info = blocking(move || keys::load(&p, passphrase.as_deref(), passphrase.as_deref()).map_err(err)).await?;
    Ok(remember_key(&state, info))
}

/// Saves a generated/opened key (private key + .pub) where the person chooses.
#[tauri::command]
async fn key_save(app: AppHandle, state: State<'_, AppState>, key_id: String, default_name: String) -> Result<Option<String>, String> {
    let info = lock(&state.keys).get(&key_id).cloned().ok_or("that key is no longer available — generate or open it again")?;
    let grants = state.key_grants.clone();
    blocking(move || {
        let start = app.path().home_dir().map(|h| h.join(".ssh")).ok();
        let name: String = Path::new(&default_name).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "id_ed25519".into());
        let mut d = app.dialog().file().set_title("Save private key").set_file_name(name);
        if let Some(s) = start {
            let _ = std::fs::create_dir_all(&s);
            d = d.set_directory(s);
        }
        let Some(path) = d.blocking_save_file().and_then(|p| p.into_path().ok()) else { return Ok(None) };
        if is_network_path(&path.to_string_lossy()) {
            return Err("network locations aren't allowed for private keys".into());
        }
        // The save dialog already asked about replacing an existing file.
        keys::save(&info, &path, true).map_err(err)?;
        grants.grant(&path);
        Ok(Some(path.to_string_lossy().into_owned()))
    })
    .await
}

#[tauri::command]
async fn key_install(state: State<'_, AppState>, id: String, public_line: String) -> Result<String, String> {
    state.manager.install_public_key(&id, &public_line).await.map_err(err)
}

/// Default key comment (user@computer).
#[tauri::command]
fn key_defaults() -> String {
    let user = std::env::var("USERNAME").or_else(|_| std::env::var("USER")).unwrap_or_else(|_| "me".into());
    let host = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "pc".into());
    format!("{user}@{}", host.to_lowercase())
}

/// Whether a saved session's key file is passphrase-protected (looked up by session, so the UI
/// can't use this to probe arbitrary files).
#[tauri::command]
async fn key_needs_passphrase(state: State<'_, AppState>, session_id: String) -> Result<bool, String> {
    let path = lock(&state.library).find(&session_id).and_then(|c| c.key_path.clone());
    blocking(move || Ok(path.is_none_or(|p| keys::needs_passphrase(Path::new(&p))))).await
}

// ------------------------------------------------------------- bitwarden

#[tauri::command]
async fn bw_status(state: State<'_, AppState>) -> Result<BwStatus, String> {
    let bw = state.bitwarden.clone();
    blocking(move || Ok(bw.status())).await
}

#[tauri::command]
async fn bw_unlock(state: State<'_, AppState>, master_password: String) -> Result<(), String> {
    let bw = state.bitwarden.clone();
    blocking(move || bw.unlock(&master_password).map_err(err)).await
}

#[tauri::command]
fn bw_lock(state: State<AppState>) {
    state.bitwarden.lock();
}

#[tauri::command]
async fn bw_search(state: State<'_, AppState>, query: String) -> Result<Vec<BwItem>, String> {
    let bw = state.bitwarden.clone();
    blocking(move || bw.search(&query).map_err(err)).await
}

// --------------------------------------------------- import / export / backup

#[tauri::command]
async fn backups_list(state: State<'_, AppState>) -> Result<Vec<BackupInfo>, String> {
    let path = state.library_path.clone();
    blocking(move || Ok(Library::list_backups(&path))).await
}

#[tauri::command]
fn backup_load(state: State<AppState>, file: String) -> Result<Library, String> {
    Library::load_backup(&state.library_path, &file).map_err(err)
}

#[tauri::command]
async fn library_export(app: AppHandle, library: Library, default_name: String) -> Result<Option<String>, String> {
    blocking(move || {
        let Some(path) = save_dialog(&app, "Export sessions", &default_name, ("HubTerm sessions", &["json"])) else { return Ok(None) };
        library.export(&path).map_err(err)?;
        Ok(Some(path.to_string_lossy().into_owned()))
    })
    .await
}

#[derive(Serialize)]
struct ImportedLibrary {
    library: Library,
    warnings: Vec<String>,
    /// Startup commands and Bitwarden links in the file; the UI drops them unless the person says
    /// the file is their own.
    startup_commands: usize,
    bitwarden_links: usize,
}

#[tauri::command]
async fn library_import_pick(app: AppHandle) -> Result<Option<ImportedLibrary>, String> {
    blocking(move || {
        let Some(path) = open_dialog(&app, "Import HubTerm sessions", Some(("HubTerm sessions", &["json"]))) else { return Ok(None) };
        let (library, warnings) = Library::read_export(&path).map_err(err)?;
        let (startup_commands, bitwarden_links) = library.personal_counts();
        Ok(Some(ImportedLibrary { library, warnings, startup_commands, bitwarden_links }))
    })
    .await
}

#[tauri::command]
fn moba_locations() -> Vec<String> {
    mobaxterm::default_locations().into_iter().map(|p| p.to_string_lossy().into_owned()).collect()
}

/// Parses MobaXterm sessions from one of the detected locations, or from a file picked here.
#[tauri::command]
async fn moba_parse(app: AppHandle, choice: Option<String>, root: String) -> Result<Option<MobaImport>, String> {
    blocking(move || {
        let path = match choice {
            Some(c) => {
                let c = PathBuf::from(c);
                if !mobaxterm::default_locations().contains(&c) {
                    return Err("pick the MobaXterm file again".into());
                }
                c
            }
            None => match open_dialog(&app, "MobaXterm.ini or exported .mxtsessions file", Some(("MobaXterm sessions", &["ini", "mxtsessions"]))) {
                Some(p) => p,
                None => return Ok(None),
            },
        };
        if std::fs::metadata(&path).map_err(err)?.len() > 20 * 1024 * 1024 {
            return Err("that file is too large to be a MobaXterm settings file".into());
        }
        let bytes = std::fs::read(&path).map_err(err)?;
        let parsed = mobaxterm::parse(&mobaxterm::decode(&bytes), root.trim());
        if parsed.sessions.is_empty() && parsed.skipped.is_empty() {
            return Err("no MobaXterm sessions found in that file".into());
        }
        Ok(Some(parsed))
    })
    .await
}

// --------------------------------------------------------------- settings

/// UI settings, stored as JSON next to sessions.json. The UI owns the shape.
#[tauri::command]
fn settings_get(state: State<AppState>) -> serde_json::Value {
    std::fs::read_to_string(&state.settings_path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| serde_json::json!({}))
}

fn write_settings(path: &Path, settings: &serde_json::Value) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(settings).map_err(err)?;
    if bytes.len() > 2 * 1024 * 1024 {
        return Err("settings too large".into());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(err)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes).map_err(err)?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err(e));
    }
    Ok(())
}

// ---------------------------------------------------------------- backups

/// Writes a backup now and records the outcome; tells the UI either way.
fn run_backup(app: &AppHandle, state: &AppState) -> Result<String, String> {
    let _run_guard = lock(&state.backup_run);
    let (folder, keep) = {
        let c = lock(&state.backup);
        (c.folder.clone(), c.keep)
    };
    let Some(folder) = folder else { return Err("choose a backup folder first".into()) };
    let bundle = Bundle::new(&app.package_info().version.to_string(), lock(&state.library).clone(), settings_get_inner(state), state.manager.known_hosts().list());
    let result = autobackup::write(Path::new(&folder), &bundle, keep).map_err(err);
    let snapshot = {
        let mut c = lock(&state.backup);
        let now = autobackup::now();
        c.last_attempt = Some(now);
        match &result {
            Ok(p) => {
                c.last_ok = Some(now);
                c.last_file = Some(p.to_string_lossy().into_owned());
                c.last_error = None;
            }
            Err(e) => c.last_error = Some(e.clone()),
        }
        let _ = c.save(&state.backup_path);
        c.clone()
    };
    let _ = app.emit("backup-status", snapshot);
    result.map(|p| p.to_string_lossy().into_owned())
}

#[tauri::command]
fn backup_config_get(state: State<AppState>) -> BackupConfig {
    lock(&state.backup).clone()
}

#[tauri::command]
fn backup_config_set(state: State<AppState>, enabled: bool, every_hours: u32, keep: u32) -> Result<BackupConfig, String> {
    let mut c = lock(&state.backup);
    if enabled && c.folder.is_none() {
        return Err("choose a backup folder first".into());
    }
    c.set_schedule(enabled, every_hours, keep);
    c.save(&state.backup_path).map_err(err)?;
    Ok(c.clone())
}

/// The backup folder is picked here (a network share or OneDrive folder is fine — you chose it).
#[tauri::command]
async fn backup_folder_pick(app: AppHandle) -> Result<Option<BackupConfig>, String> {
    let a = app.clone();
    let dir = blocking(move || Ok(a.dialog().file().set_title("Folder for HubTerm backups").blocking_pick_folder().and_then(|p| p.into_path().ok()))).await?;
    let Some(dir) = dir else { return Ok(None) };
    let state = app.state::<AppState>();
    let mut c = lock(&state.backup);
    c.folder = Some(dir.to_string_lossy().into_owned());
    c.last_error = None;
    c.last_attempt = None;
    c.save(&state.backup_path).map_err(err)?;
    Ok(Some(c.clone()))
}

#[tauri::command]
async fn backup_now(app: AppHandle) -> Result<String, String> {
    let a = app.clone();
    blocking(move || {
        let state = a.state::<AppState>();
        run_backup(&a, &state)
    })
    .await
}

#[derive(Serialize)]
struct RestorePreview {
    token: String,
    file: String,
    created: u64,
    app_version: String,
    sessions: usize,
    folders: usize,
    tunnels: usize,
    known_hosts: usize,
    has_settings: bool,
    startup_commands: usize,
    bitwarden_links: usize,
}

#[tauri::command]
async fn backup_restore_pick(app: AppHandle) -> Result<Option<RestorePreview>, String> {
    let a = app.clone();
    let start = lock(&app.state::<AppState>().backup).folder.clone();
    let picked = blocking(move || {
        let mut d = a.dialog().file().set_title("Restore HubTerm backup").add_filter("HubTerm backup", &["json"]);
        if let Some(f) = start {
            d = d.set_directory(f);
        }
        Ok(d.blocking_pick_file().and_then(|p| p.into_path().ok()))
    })
    .await?;
    let Some(path) = picked else { return Ok(None) };
    let bundle = blocking({
        let path = path.clone();
        move || autobackup::read(&path).map_err(err)
    })
    .await?;
    let token = uuid::Uuid::new_v4().to_string();
    let preview = RestorePreview {
        token: token.clone(),
        file: path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        created: bundle.created,
        app_version: bundle.app_version.clone(),
        sessions: bundle.library.sessions.len(),
        folders: bundle.library.folders.len(),
        tunnels: bundle.library.tunnels.len(),
        known_hosts: bundle.known_hosts.len(),
        has_settings: bundle.settings.as_object().is_some_and(|o| !o.is_empty()),
        startup_commands: bundle.library.personal_counts().0,
        bitwarden_links: bundle.library.personal_counts().1,
    };
    let state = app.state::<AppState>();
    let mut restores = lock(&state.restores);
    restores.clear();
    restores.insert(token, bundle);
    Ok(Some(preview))
}

/// Restores the chosen parts. The current sessions are backed up first (⋯ → Restore backup).
#[tauri::command]
fn backup_restore_apply(state: State<AppState>, token: String, sessions: bool, settings: bool, known_hosts: bool, keep_personal: bool) -> Result<Vec<String>, String> {
    let Some(mut bundle) = lock(&state.restores).remove(&token) else { return Err("open the backup file again".into()) };
    let mut warnings = vec![];
    if sessions {
        warnings.extend(bundle.library.sanitize_imported());
        if !keep_personal {
            bundle.library.strip_personal();
        }
        bundle.library.save_with_backup_opts(&state.library_path, true).map_err(err)?;
        *lock(&state.library) = bundle.library;
        refresh_jumplist(&state);
    }
    if settings && bundle.settings.is_object() {
        if !keep_personal {
            // A badly written regular expression can freeze the terminal on every line of output.
            if let Some(rules) = bundle.settings.get_mut("highlightRules").and_then(|v| v.as_array_mut()) {
                rules.retain(|r| r.get("regex") != Some(&serde_json::Value::Bool(true)));
            }
        }
        write_settings(&state.settings_path, &bundle.settings)?;
    }
    if known_hosts {
        // Only servers not trusted yet are added. A backup can't replace a key you already trust:
        // a backup folder on a share could have been edited by someone else.
        warnings.extend(state.manager.known_hosts().remember_missing(&bundle.known_hosts));
    }
    Ok(warnings)
}

fn settings_get_inner(state: &AppState) -> serde_json::Value {
    std::fs::read_to_string(&state.settings_path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| serde_json::json!({}))
}

#[tauri::command]
fn settings_save(state: State<AppState>, settings: serde_json::Value) -> Result<(), String> {
    write_settings(&state.settings_path, &settings)
}

/// Picks a picture for a session icon (the UI shrinks it to a small PNG before storing it).
#[tauri::command]
async fn icon_image_pick(app: AppHandle) -> Result<Option<String>, String> {
    blocking(move || {
        let Some(p) = open_dialog(&app, "Choose a picture", Some(("Images", &["png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "svg"]))) else {
            return Ok(None);
        };
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
        let mime = match ext.as_str() {
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "gif" => "image/gif",
            "webp" => "image/webp",
            "bmp" => "image/bmp",
            "ico" => "image/x-icon",
            "svg" => "image/svg+xml",
            _ => return Err("use a PNG, JPG, GIF, WebP, BMP, ICO or SVG image".into()),
        };
        if std::fs::metadata(&p).map_err(err)?.len() > 5 * 1024 * 1024 {
            return Err("image is larger than 5 MB".into());
        }
        let bytes = std::fs::read(&p).map_err(err)?;
        Ok(Some(format!("data:{mime};base64,{}", B64.encode(bytes))))
    })
    .await
}

/// Saves text (e.g. terminal output) where the person chooses.
#[tauri::command]
async fn save_text_file(app: AppHandle, default_name: String, contents: String) -> Result<Option<String>, String> {
    blocking(move || {
        let Some(path) = save_dialog(&app, "Save terminal output", &default_name, ("Text file", &["txt", "log"])) else { return Ok(None) };
        std::fs::write(&path, contents.as_bytes()).map_err(err)?;
        Ok(Some(path.to_string_lossy().into_owned()))
    })
    .await
}

pub fn run() {
    tauri::Builder::default()
        // One HubTerm at a time: starting it again (e.g. from the taskbar menu) hands the
        // request to the running window instead.
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.unminimize();
                let _ = w.show();
                let _ = w.set_focus();
            }
            if let Some(action) = jumplist::parse_args(argv) {
                let _ = app.emit("launch-action", action);
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .setup(|app| {
            let dir = app.path().app_config_dir()?;
            let known_hosts = Arc::new(KnownHosts::load(dir.join("known_hosts.json")));
            let manager = Manager::new(Arc::new(TauriSink(app.handle().clone())), known_hosts);
            let library_path = dir.join("sessions.json");
            let library = Library::load(&library_path);
            app.manage(AppState {
                settings_path: dir.join("settings.json"),
                manager,
                bitwarden: Arc::new(Bitwarden::default()),
                grants: Arc::new(Grants::load(Some(dir.join("grants.json")))),
                key_grants: Arc::new(Grants::load(None)),
                keys: Mutex::new(HashMap::new()),
                library_path,
                library: Mutex::new(library),
                backup: Mutex::new(BackupConfig::load(&dir.join("backup.json"))),
                backup_path: dir.join("backup.json"),
                backup_run: Mutex::new(()),
                restores: Mutex::new(HashMap::new()),
                recent: Mutex::new(std::fs::read(dir.join("recent.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()),
                recent_path: dir.join("recent.json"),
                launch: Mutex::new(jumplist::parse_args(std::env::args().skip(1))),
            });
            refresh_jumplist(&app.state::<AppState>());
            rdp_launch::cleanup_leftovers(&dir.join("rdp"));
            // Scheduled backups: check once a minute (also catches up after the PC was off).
            let handle = app.handle().clone();
            std::thread::spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_secs(if cfg!(debug_assertions) { 10 } else { 60 }));
                let state = handle.state::<AppState>();
                let due = lock(&state.backup).is_due(autobackup::now());
                if due {
                    let _ = run_backup(&handle, &state);
                }
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            // Files dropped from Explorer become uploadable (only those).
            if let tauri::WindowEvent::DragDrop(tauri::DragDropEvent::Drop { paths, .. }) = event {
                let state = window.state::<AppState>();
                for p in paths {
                    state.grants.grant(p);
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            library_get,
            library_save,
            shells_list,
            open_local,
            open_ssh,
            term_write,
            term_resize,
            term_close,
            host_key_answer,
            clipboard_write,
            launch_action_take,
            backup_config_get,
            backup_config_set,
            backup_folder_pick,
            backup_now,
            backup_restore_pick,
            backup_restore_apply,
            rdp_open,
            known_hosts_list,
            forget_host,
            sftp_home,
            sftp_list,
            sftp_read,
            sftp_write,
            sftp_mkdir,
            sftp_rename,
            sftp_remove,
            pick_folder,
            sftp_download,
            upload_pick,
            sftp_upload,
            cancel_transfer,
            reveal_path,
            open_link,
            tunnel_start,
            tunnel_stop,
            tunnel_statuses,
            key_generate,
            key_file_pick,
            key_load,
            key_save,
            key_install,
            key_defaults,
            key_needs_passphrase,
            bw_status,
            bw_unlock,
            bw_lock,
            bw_search,
            backups_list,
            backup_load,
            library_export,
            library_import_pick,
            moba_locations,
            moba_parse,
            settings_get,
            settings_save,
            icon_image_pick,
            save_text_file
        ])
        .run(tauri::generate_context!())
        .expect("error while running HubTerm");
}
