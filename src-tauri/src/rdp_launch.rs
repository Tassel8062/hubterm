//! Opens RDP sessions in Windows' Remote Desktop client (mstsc.exe), optionally through an SSH
//! jump host, and cleans up (tunnel, .rdp file, temporary credential) when it closes.

use hubterm_core::rdp;
use hubterm_core::{Library, Manager, SessionKind, TunnelConfig, TunnelKind};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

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
    let mut tunnel_id = None;
    let (host, port, via) = match cfg.jump_host_id.as_deref().filter(|j| !j.is_empty()) {
        Some(jump) => {
            let jump_cfg = l.library.find(jump).ok_or_else(|| anyhow!("the jump host session was deleted"))?;
            let id = format!("rdp-{}", uuid::Uuid::new_v4());
            let mut lib = l.library.clone();
            lib.tunnels.push(TunnelConfig {
                id: id.clone(),
                name: format!("Remote Desktop {}", cfg.name),
                session_id: jump.to_string(),
                kind: TunnelKind::Local,
                listen_host: "127.0.0.1".into(),
                listen_port: 0,
                target_host: cfg.host.trim().to_string(),
                target_port: port,
            });
            manager.start_tunnel(lib, &id, l.secrets.clone())?;
            tunnel_id = Some(id.clone());
            // Wait for the SSH login (which may include a host-key question for the person).
            let started = Instant::now();
            let local_port = loop {
                let st = manager.tunnel_statuses().into_iter().find(|s| s.id == id);
                match st {
                    Some(s) if s.state == "running" => {
                        if let Some(p) = s.listen.as_deref().and_then(|a| a.parse::<std::net::SocketAddr>().ok()).map(|a| a.port()) {
                            break p;
                        }
                    }
                    Some(s) if s.state == "error" => bail!("SSH via {}: {}", jump_cfg.name, s.message.unwrap_or_default()),
                    None if started.elapsed() > Duration::from_secs(2) => bail!("SSH via {} failed", jump_cfg.name),
                    _ => {}
                }
                if started.elapsed() > Duration::from_secs(240) {
                    manager.stop_tunnel(&id);
                    bail!("timed out connecting to {}", jump_cfg.name);
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            };
            ("127.0.0.1".to_string(), local_port, Some(jump_cfg.name.clone()))
        }
        None => (cfg.host.trim().to_string(), port, None),
    };

    let cleanup_tunnel = |m: &Manager| {
        if let Some(id) = &tunnel_id {
            m.stop_tunnel(id);
        }
    };
    let text = match rdp::rdp_file(&host, port, &cfg.username, &opts) {
        Ok(t) => t,
        Err(e) => {
            cleanup_tunnel(&manager);
            return Err(e);
        }
    };
    std::fs::create_dir_all(&l.rdp_dir)?;
    let file = l.rdp_dir.join(format!("{}.rdp", uuid::Uuid::new_v4()));
    if let Err(e) = std::fs::write(&file, rdp::encode_utf16(&text)) {
        cleanup_tunnel(&manager);
        return Err(e.into());
    }

    let target = rdp::credential_target(&host);
    let added_credential = match l.password.as_deref().filter(|p| !p.is_empty()) {
        Some(pw) => cred::add_if_absent(&target, cfg.username.trim(), pw),
        None => false,
    };

    let child = match spawn_mstsc(&file) {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_file(&file);
            if added_credential {
                cred::remove(&target);
            }
            cleanup_tunnel(&manager);
            return Err(e);
        }
    };

    let m = manager.clone();
    std::thread::spawn(move || {
        let mut child = child;
        let _ = child.wait();
        let closed = Instant::now();
        let _ = std::fs::remove_file(&file);
        if added_credential {
            cred::remove(&target);
        }
        if let Some(id) = tunnel_id {
            // mstsc can hand the session to another process; keep the tunnel while it's in use.
            loop {
                std::thread::sleep(Duration::from_secs(3));
                let st = m.tunnel_statuses().into_iter().find(|s| s.id == id);
                let Some(st) = st else { break };
                let idle = st.active == 0 && (st.total > 0 || closed.elapsed() > Duration::from_secs(60));
                if idle {
                    m.stop_tunnel(&id);
                    break;
                }
            }
        }
    });

    Ok(match via {
        Some(j) => format!("Remote Desktop to {} opened (through {j})", cfg.host.trim()),
        None => format!("Remote Desktop to {} opened", cfg.host.trim()),
    })
}

#[cfg(windows)]
fn spawn_mstsc(file: &Path) -> anyhow::Result<std::process::Child> {
    let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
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
