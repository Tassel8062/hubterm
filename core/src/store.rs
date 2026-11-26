use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum SessionKind {
    #[default]
    Ssh,
    Local,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum AuthMethod {
    #[default]
    Password,
    Key,
    /// Keys held by an SSH agent: Bitwarden / 1Password / Windows OpenSSH agent, or Pageant (PuTTY, MobAgent).
    Agent,
}

/// One saved session. Secrets (passwords, key passphrases) are never stored here.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct SessionConfig {
    pub id: String,
    pub name: String,
    /// Folder path using '/' as separator, "" for the root.
    pub folder: String,
    pub kind: SessionKind,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: AuthMethod,
    pub key_path: Option<String>,
    /// Id of another saved SSH session to hop through (ProxyJump).
    pub jump_host_id: Option<String>,
    pub startup_command: Option<String>,
    /// For local sessions: id of a detected shell (see `shells::detect`).
    pub local_shell: Option<String>,
    /// Where the password / key passphrase comes from: None = ask, "bitwarden" = Bitwarden item.
    pub secret_source: Option<String>,
    pub bitwarden_item: Option<String>,
    /// Item name, for display only.
    pub bitwarden_name: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Library {
    /// Explicit folder list so empty folders survive a restart.
    pub folders: Vec<String>,
    pub sessions: Vec<SessionConfig>,
    pub tunnels: Vec<crate::tunnels::TunnelConfig>,
}

impl Library {
    pub fn load(path: &Path) -> Library {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        write_atomic(path, &serde_json::to_vec_pretty(self)?)
    }

    pub fn find(&self, id: &str) -> Option<&SessionConfig> {
        self.sessions.iter().find(|s| s.id == id)
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub enum HostKeyCheck {
    Known,
    New,
    Changed { expected: String },
}

/// Trust-on-first-use host key store ("host:port" -> SHA256 fingerprint).
pub struct KnownHosts {
    path: PathBuf,
    map: Mutex<HashMap<String, String>>,
}

impl KnownHosts {
    pub fn load(path: PathBuf) -> Self {
        let map = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        KnownHosts { path, map: Mutex::new(map) }
    }

    /// Checks `fingerprint` for `host:port`; stores it if the host is new.
    pub fn check_and_remember(&self, host: &str, port: u16, fingerprint: &str) -> HostKeyCheck {
        let key = format!("{host}:{port}");
        let mut map = self.map.lock().unwrap();
        match map.get(&key) {
            Some(fp) if fp == fingerprint => HostKeyCheck::Known,
            Some(fp) => HostKeyCheck::Changed { expected: fp.clone() },
            None => {
                map.insert(key, fingerprint.to_string());
                if let Ok(bytes) = serde_json::to_vec_pretty(&*map) {
                    let _ = write_atomic(&self.path, &bytes);
                }
                HostKeyCheck::New
            }
        }
    }

    pub fn forget(&self, host: &str, port: u16) {
        let mut map = self.map.lock().unwrap();
        if map.remove(&format!("{host}:{port}")).is_some() {
            if let Ok(bytes) = serde_json::to_vec_pretty(&*map) {
                let _ = write_atomic(&self.path, &bytes);
            }
        }
    }
}
