use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use hubterm_core::bitwarden::{Bitwarden, BwItem, BwStatus};
use hubterm_core::keys::{self, KeyInfo};
use hubterm_core::mobaxterm::{self, MobaImport};
use hubterm_core::store::BackupInfo;
use hubterm_core::{KnownHosts, Library, Manager, RemoteEntry, ShellInfo, Sink, TransferEvent, TunnelStatus};
use serde::Serialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager as _, State};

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
}

struct AppState {
    settings_path: PathBuf,
    manager: Arc<Manager>,
    bitwarden: Arc<Bitwarden>,
    library_path: PathBuf,
    library: Mutex<Library>,
}

fn err<E: std::fmt::Display>(e: E) -> String {
    format!("{e:#}")
}

#[tauri::command]
fn library_get(state: State<AppState>) -> Library {
    state.library.lock().unwrap().clone()
}

#[tauri::command]
fn library_save(state: State<AppState>, library: Library, force_backup: Option<bool>) -> Result<(), String> {
    library.save_with_backup_opts(&state.library_path, force_backup.unwrap_or(false)).map_err(err)?;
    *state.library.lock().unwrap() = library;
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

#[tauri::command]
async fn open_ssh(
    state: State<'_, AppState>,
    session_id: String,
    secrets: HashMap<String, String>,
    cols: u16,
    rows: u16,
) -> Result<String, String> {
    let library = state.library.lock().unwrap().clone();
    state.manager.open_ssh(library, &session_id, secrets, cols, rows).map_err(err)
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

#[tauri::command]
async fn sftp_download(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    paths: Vec<String>,
    local_dir: Option<String>,
) -> Result<Vec<String>, String> {
    let dir = match local_dir {
        Some(d) => PathBuf::from(d),
        None => app.path().download_dir().map_err(err)?,
    };
    state.manager.sftp_download(&id, paths, dir).await.map_err(err)
}

#[tauri::command]
async fn sftp_upload(state: State<'_, AppState>, id: String, local_paths: Vec<String>, remote_dir: String) -> Result<Vec<String>, String> {
    let paths = local_paths.into_iter().map(PathBuf::from).collect();
    state.manager.sftp_upload(&id, paths, remote_dir).await.map_err(err)
}

#[tauri::command]
fn cancel_transfer(state: State<AppState>, transfer_id: String) {
    state.manager.cancel_transfer(&transfer_id);
}

/// Opens Explorer with the file selected (or the folder itself).
#[tauri::command]
fn reveal_path(path: String) -> Result<(), String> {
    #[cfg(windows)]
    {
        std::process::Command::new("explorer").arg(format!("/select,{path}")).spawn().map_err(err)?;
    }
    #[cfg(not(windows))]
    {
        let dir = std::path::Path::new(&path).parent().map(|p| p.to_path_buf()).unwrap_or_default();
        std::process::Command::new("xdg-open").arg(dir).spawn().map_err(err)?;
    }
    Ok(())
}

// --------------------------------------------------------------- tunnels

#[tauri::command]
fn tunnel_start(state: State<AppState>, tunnel_id: String, secrets: HashMap<String, String>) -> Result<(), String> {
    let library = state.library.lock().unwrap().clone();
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

#[tauri::command]
async fn key_generate(kind: String, comment: String, passphrase: Option<String>) -> Result<KeyInfo, String> {
    // RSA 4096 can take a few seconds; keep it off the UI thread.
    tauri::async_runtime::spawn_blocking(move || keys::generate(&kind, &comment, passphrase.as_deref()))
        .await
        .map_err(err)?
        .map_err(err)
}

#[tauri::command]
fn key_load(path: String, passphrase: Option<String>, new_passphrase: Option<String>) -> Result<KeyInfo, String> {
    keys::load(std::path::Path::new(&path), passphrase.as_deref(), new_passphrase.as_deref()).map_err(err)
}

#[tauri::command]
fn key_save(info: KeyInfo, path: String, overwrite: bool) -> Result<(), String> {
    keys::save(&info, std::path::Path::new(&path), overwrite).map_err(err)
}

#[tauri::command]
async fn key_install(state: State<'_, AppState>, id: String, public_line: String) -> Result<String, String> {
    state.manager.install_public_key(&id, &public_line).await.map_err(err)
}

/// Default folder for keys (%USERPROFILE%\.ssh) and a default comment (user@computer).
#[tauri::command]
fn key_defaults(app: AppHandle) -> (String, String) {
    let dir = app.path().home_dir().map(|h| h.join(".ssh")).unwrap_or_default();
    let user = std::env::var("USERNAME").or_else(|_| std::env::var("USER")).unwrap_or_else(|_| "me".into());
    let host = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "pc".into());
    (dir.to_string_lossy().into_owned(), format!("{user}@{}", host.to_lowercase()))
}

#[tauri::command]
fn key_needs_passphrase(path: String) -> bool {
    keys::needs_passphrase(std::path::Path::new(&path))
}

// ------------------------------------------------------------- bitwarden
// `bw` can take a few seconds (it starts Node), so every call runs off the UI thread.

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(f).await.map_err(err)?
}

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

#[tauri::command]
async fn bw_password(state: State<'_, AppState>, item_id: String) -> Result<String, String> {
    let bw = state.bitwarden.clone();
    blocking(move || bw.password(&item_id).map_err(err)).await
}

// --------------------------------------------------- import / export / backup

#[tauri::command]
fn backups_list(state: State<AppState>) -> Vec<BackupInfo> {
    Library::list_backups(&state.library_path)
}

#[tauri::command]
fn backup_load(state: State<AppState>, file: String) -> Result<Library, String> {
    Library::load_backup(&state.library_path, &file).map_err(err)
}

#[tauri::command]
fn library_export(library: Library, path: String) -> Result<(), String> {
    library.export(std::path::Path::new(&path)).map_err(err)
}

#[tauri::command]
fn library_read_file(path: String) -> Result<Library, String> {
    Library::read_export(std::path::Path::new(&path)).map_err(err)
}

#[tauri::command]
fn moba_locations() -> Vec<String> {
    mobaxterm::default_locations().into_iter().map(|p| p.to_string_lossy().into_owned()).collect()
}

#[tauri::command]
fn moba_parse(path: String, root: String) -> Result<MobaImport, String> {
    let bytes = std::fs::read(&path).map_err(err)?;
    let parsed = mobaxterm::parse(&mobaxterm::decode(&bytes), root.trim());
    if parsed.sessions.is_empty() && parsed.skipped.is_empty() {
        return Err("no MobaXterm sessions found in that file".into());
    }
    Ok(parsed)
}

// --------------------------------------------------------------- settings

/// UI settings, stored as JSON next to sessions.json. The UI owns the shape.
#[tauri::command]
fn settings_get(state: State<AppState>) -> serde_json::Value {
    std::fs::read_to_string(&state.settings_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}))
}

#[tauri::command]
fn settings_save(state: State<AppState>, settings: serde_json::Value) -> Result<(), String> {
    if let Some(dir) = state.settings_path.parent() {
        std::fs::create_dir_all(dir).map_err(err)?;
    }
    let tmp = state.settings_path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&settings).map_err(err)?).map_err(err)?;
    std::fs::rename(&tmp, &state.settings_path).map_err(err)
}

/// Reads a picture for a session icon (the UI shrinks it to a small PNG before storing it).
#[tauri::command]
fn read_image_file(path: String) -> Result<String, String> {
    let p = std::path::Path::new(&path);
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
    let meta = std::fs::metadata(p).map_err(err)?;
    if meta.len() > 5 * 1024 * 1024 {
        return Err("image is larger than 5 MB".into());
    }
    let bytes = std::fs::read(p).map_err(err)?;
    Ok(format!("data:{mime};base64,{}", B64.encode(bytes)))
}

/// Saves text the user chose to export (e.g. terminal output) to a path picked in a save dialog.
#[tauri::command]
fn write_text_file(path: String, contents: String) -> Result<(), String> {
    std::fs::write(&path, contents.as_bytes()).map_err(err)
}

#[tauri::command]
fn forget_host(state: State<AppState>, host: String, port: u16) {
    state.manager.known_hosts().forget(&host, port);
}

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .setup(|app| {
            let dir = app.path().app_config_dir()?;
            let known_hosts = Arc::new(KnownHosts::load(dir.join("known_hosts.json")));
            let manager = Manager::new(Arc::new(TauriSink(app.handle().clone())), known_hosts);
            let library_path = dir.join("sessions.json");
            let library = Library::load(&library_path);
            app.manage(AppState { settings_path: dir.join("settings.json"), manager, bitwarden: Arc::new(Bitwarden::default()), library_path, library: Mutex::new(library) });
            Ok(())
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
            forget_host,
            sftp_home,
            sftp_list,
            sftp_read,
            sftp_write,
            sftp_mkdir,
            sftp_rename,
            sftp_remove,
            sftp_download,
            sftp_upload,
            cancel_transfer,
            reveal_path,
            tunnel_start,
            tunnel_stop,
            tunnel_statuses,
            key_generate,
            key_load,
            key_save,
            key_install,
            key_defaults,
            key_needs_passphrase,
            bw_status,
            bw_unlock,
            bw_lock,
            bw_search,
            bw_password,
            backups_list,
            backup_load,
            library_export,
            library_read_file,
            moba_locations,
            moba_parse,
            settings_get,
            settings_save,
            read_image_file,
            write_text_file
        ])
        .run(tauri::generate_context!())
        .expect("error while running HubTerm");
}
