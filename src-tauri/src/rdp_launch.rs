//! Opens RDP sessions in Windows' Remote Desktop client (mstsc.exe), optionally through an SSH
//! jump host, and cleans up (tunnel, .rdp file, temporary credential) when it closes.

use hubterm_core::rdp;
use hubterm_core::{Library, Manager, SessionKind, TunnelGuard};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

static PENDING_LOCK: Mutex<()> = Mutex::new(());

pub struct Launch {
    pub library: Library,
    pub session_id: String,
    /// Secrets for the SSH jump host chain (if any).
    pub secrets: HashMap<String, String>,
    /// RDP password from Bitwarden, handed to mstsc through Windows Credential Manager.
    pub password: Option<String>,
    pub rdp_dir: PathBuf,
}

/// Starts the connection and returns a description for the UI. The waiting for mstsc to close
/// happens on a background thread.
pub async fn open(manager: Arc<Manager>, l: Launch) -> anyhow::Result<String> {
    use anyhow::{anyhow, bail};
    let cfg = l.library.find(&l.session_id).cloned().ok_or_else(|| anyhow!("unknown session"))?;
    if cfg.kind != SessionKind::Rdp {
        bail!("not a Remote Desktop session");
    }
    let opts = cfg.rdp.clone().unwrap_or_default();
    rdp::validate_host(&cfg.host)?;
    rdp::validate_username(&cfg.username)?;
    let port = if cfg.port == 0 { rdp::DEFAULT_PORT } else { cfg.port };

    // Through an SSH jump host: a private tunnel on a free local port, for this window only.
    // Dropping `tunnel_guard` automatically tears the tunnel down on any early error or when mstsc exits.
    let mut tunnel_guard: Option<TunnelGuard> = None;
    let (host, port, via) = match cfg.jump_host_id.as_deref().filter(|j| !j.is_empty()) {
        Some(jump) => {
            let jump_cfg = l.library.find(jump).ok_or_else(|| anyhow!("the jump host session was deleted"))?;
            // A loopback address of its own (127.x.y.z) for every window: the saved credential
            // ("TERMSRV/<address>") can't be picked up by another jumped session, and other
            // programs can't guess where the tunnel is.
            let r = uuid::Uuid::new_v4();
            let b = r.as_bytes();
            let loopback = format!("127.{}.{}.{}", 1 + b[0] % 254, b[1], 1 + b[2] % 254);
            let (local_port, guard) = manager
                .start_ephemeral_tunnel(
                    l.library.clone(),
                    jump,
                    loopback.clone(),
                    cfg.host.trim().to_string(),
                    port,
                    l.secrets.clone(),
                )
                .await
                .map_err(|e| anyhow!("SSH via {}: {e:#}", jump_cfg.name))?;
            tunnel_guard = Some(guard);
            (loopback, local_port, Some(jump_cfg.name.clone()))
        }
        None => (cfg.host.trim().to_string(), port, None),
    };

    let text = rdp::rdp_file(&host, port, &cfg.username, &opts)?;
    std::fs::create_dir_all(&l.rdp_dir)?;
    let file = l.rdp_dir.join(format!("{}.rdp", uuid::Uuid::new_v4()));
    std::fs::write(&file, rdp::encode_utf16(&text))?;

    let target = rdp::credential_target(&host);
    let pending = l.rdp_dir.join("pending-credentials.txt");
    let added_credential = match l.password.as_deref().filter(|p| !p.is_empty()) {
        Some(pw) => {
            // Noted first, so a crash can't leave it behind (cleaned up at the next start).
            note_pending(&pending, &target, true);
            let added = cred::add_if_absent(&target, cfg.username.trim(), pw);
            if !added {
                note_pending(&pending, &target, false);
            }
            added
        }
        None => false,
    };

    let child = match spawn_mstsc(&file) {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_file(&file);
            if added_credential {
                cred::remove(&target);
                note_pending(&pending, &target, false);
            }
            return Err(e);
        }
    };

    std::thread::spawn(move || {
        let mut child = child;
        let _ = child.wait();
        let _ = std::fs::remove_file(&file);
        if added_credential {
            cred::remove(&target);
            note_pending(&pending, &target, false);
        }
        if let Some(guard) = tunnel_guard {
            // Closed with the Remote Desktop window (after a moment for it to disconnect),
            // whatever else may still be holding a connection open.
            std::thread::sleep(Duration::from_secs(5));
            drop(guard);
        }
    });

    Ok(match via {
        Some(j) => format!("Remote Desktop to {} opened (through {j})", cfg.host.trim()),
        None => format!("Remote Desktop to {} opened", cfg.host.trim()),
    })
}

/// Adds or removes a credential target in the list of ones HubTerm created.
fn note_pending(file: &Path, target: &str, add: bool) {
    let _guard = PENDING_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut list: Vec<String> = std::fs::read_to_string(file).unwrap_or_default().lines().filter(|l| !l.is_empty() && *l != target).map(String::from).collect();
    if add {
        list.push(target.to_string());
    }
    if list.is_empty() {
        let _ = std::fs::remove_file(file);
    } else {
        let _ = std::fs::write(file, list.join("\n") + "\n");
    }
}

/// At start-up: removes credentials and .rdp files a previous run couldn't clean up (crash, power cut).
pub fn cleanup_leftovers(rdp_dir: &Path) {
    let pending = rdp_dir.join("pending-credentials.txt");
    for t in std::fs::read_to_string(&pending).unwrap_or_default().lines() {
        if t.starts_with("TERMSRV/") {
            cred::remove(t);
        }
    }
    let _ = std::fs::remove_file(&pending);
    if let Ok(rd) = std::fs::read_dir(rdp_dir) {
        for e in rd.flatten() {
            if e.path().extension().is_some_and(|x| x == "rdp") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

#[cfg(windows)]
fn spawn_mstsc(file: &Path) -> anyhow::Result<std::process::Child> {
    let root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let exe = root.join("System32").join("mstsc.exe");
    std::process::Command::new(&exe).arg(file).spawn().map_err(|e| anyhow::anyhow!("couldn't start Remote Desktop ({}): {e}", exe.display()))
}

#[cfg(not(windows))]
fn spawn_mstsc(_file: &Path) -> anyhow::Result<std::process::Child> {
    anyhow::bail!("Remote Desktop needs Windows")
}

/// A temporary "TERMSRV/<host>" entry in Windows Credential Manager, so mstsc logs in with the
/// password from Bitwarden without it ever touching a file. Never replaces one you saved yourself.
#[cfg(windows)]
mod cred {
    use windows_sys::Win32::Security::Credentials::{CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST_SESSION, CRED_TYPE_GENERIC};

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn add_if_absent(target: &str, user: &str, password: &str) -> bool {
        let t = wide(target);
        unsafe {
            let mut existing: *mut CREDENTIALW = std::ptr::null_mut();
            if CredReadW(t.as_ptr(), CRED_TYPE_GENERIC, 0, &mut existing) != 0 {
                CredFree(existing as *const _);
                return false;
            }
            let mut u = wide(user);
            let mut tt = t.clone();
            let mut blob: Vec<u8> = password.encode_utf16().flat_map(|c| c.to_le_bytes()).collect();
            let mut c: CREDENTIALW = std::mem::zeroed();
            c.Type = CRED_TYPE_GENERIC;
            c.TargetName = tt.as_mut_ptr();
            c.UserName = u.as_mut_ptr();
            c.CredentialBlobSize = blob.len() as u32;
            c.CredentialBlob = blob.as_mut_ptr();
            c.Persist = CRED_PERSIST_SESSION;
            let ok = CredWriteW(&c, 0) != 0;
            blob.iter_mut().for_each(|b| *b = 0);
            ok
        }
    }

    pub fn remove(target: &str) {
        let t = wide(target);
        unsafe {
            CredDeleteW(t.as_ptr(), CRED_TYPE_GENERIC, 0);
        }
    }
}

#[cfg(not(windows))]
mod cred {
    pub fn add_if_absent(_target: &str, _user: &str, _password: &str) -> bool {
        false
    }
    pub fn remove(_target: &str) {}
}
