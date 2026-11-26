use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use hubterm_core::{KnownHosts, Library, Manager, RemoteEntry, ShellInfo, Sink, TransferEvent};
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
}

struct AppState {
    manager: Arc<Manager>,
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
fn library_save(state: State<AppState>, library: Library) -> Result<(), String> {
    library.save(&state.library_path).map_err(err)?;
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

#[tauri::command]
fn forget_host(state: State<AppState>, host: String, port: u16) {
    state.manager.known_hosts().forget(&host, port);
}

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let dir = app.path().app_config_dir()?;
            let known_hosts = Arc::new(KnownHosts::load(dir.join("known_hosts.json")));
            let manager = Manager::new(Arc::new(TauriSink(app.handle().clone())), known_hosts);
            let library_path = dir.join("sessions.json");
            let library = Library::load(&library_path);
            app.manage(AppState { manager, library_path, library: Mutex::new(library) });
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
            reveal_path
        ])
        .run(tauri::generate_context!())
        .expect("error while running HubTerm");
}
