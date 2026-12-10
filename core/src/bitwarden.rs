//! Reads passwords from Bitwarden through its official CLI (`bw`).
//! The vault session key lives only in memory for as long as HubTerm runs.
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;

#[derive(Serialize, Clone, Debug)]
pub struct BwStatus {
    pub installed: bool,
    pub path: Option<String>,
    /// "unauthenticated" | "locked" | "unlocked" | "missing"
    pub status: String,
    pub email: Option<String>,
}

#[derive(Serialize, Clone, Debug)]
pub struct BwItem {
    pub id: String,
    pub name: String,
    pub username: Option<String>,
    pub uri: Option<String>,
}

#[derive(Deserialize)]
struct RawStatus {
    status: String,
    #[serde(rename = "userEmail")]
    user_email: Option<String>,
}

#[derive(Deserialize)]
struct RawItem {
    id: String,
    name: String,
    #[serde(rename = "type")]
    kind: u8,
    login: Option<RawLogin>,
}
#[derive(Deserialize)]
struct RawLogin {
    username: Option<String>,
    password: Option<String>,
    uris: Option<Vec<RawUri>>,
}
#[derive(Deserialize)]
struct RawUri {
    uri: Option<String>,
}

/// How to launch `bw`: either the program itself or `node <bw.js>` for npm installs.
#[derive(Clone, Debug)]
struct Launcher {
    program: PathBuf,
    prefix: Vec<String>,
    shown: String,
}

pub struct Bitwarden {
    session: Mutex<Option<String>>,
}

fn which(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|d| d.is_absolute() && !crate::grants::is_network_path(&d.to_string_lossy()))
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

fn find() -> Option<Launcher> {
    if let Some(p) = std::env::var_os("HUBTERM_BW_PATH") {
        let p = PathBuf::from(p);
        return Some(Launcher { shown: p.display().to_string(), program: p, prefix: vec![] });
    }
    let mut candidates: Vec<PathBuf> = vec![];
    if cfg!(windows) {
        candidates.extend(which("bw.exe"));
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            candidates.push(PathBuf::from(local).join(r"Microsoft\WinGet\Links\bw.exe"));
        }
    } else {
        candidates.extend(which("bw"));
    }
    if let Some(p) = candidates.into_iter().find(|p| p.is_file()) {
        return Some(Launcher { shown: p.display().to_string(), program: p, prefix: vec![] });
    }
    // npm install -g @bitwarden/cli puts a bw.cmd shim in %APPDATA%\npm; run its script with node
    // directly so nothing goes through cmd.exe (no shell quoting surprises).
    let npm_dirs: Vec<PathBuf> = std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("npm")).into_iter().collect();
    for dir in npm_dirs {
        let script = dir.join(r"node_modules\@bitwarden\cli\build\bw.js");
        if script.is_file() {
            let node = which("node.exe").or_else(|| which("node"))?;
            return Some(Launcher { program: node, prefix: vec![script.display().to_string()], shown: script.display().to_string() });
        }
    }
    None
}

impl Default for Bitwarden {
    fn default() -> Self {
        Bitwarden { session: Mutex::new(None) }
    }
}

impl Bitwarden {
    fn run(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Result<String> {
        let l = find().ok_or_else(|| anyhow!("the Bitwarden CLI isn't installed — run: winget install Bitwarden.CLI"))?;
        let mut cmd = Command::new(&l.program);
        cmd.args(&l.prefix).args(args).arg("--nointeraction");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        if let Some(s) = self.session.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            cmd.env("BW_SESSION", s);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let out = cmd.output().with_context(|| format!("could not run {}", l.shown))?;
        if !out.status.success() {
            // bw prints warnings on stderr too; the actual error is the last line.
            let err = String::from_utf8_lossy(&out.stderr).lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string();
            let err = if err.is_empty() { String::from_utf8_lossy(&out.stdout).trim().to_string() } else { err };
            bail!("{}", if err.is_empty() { format!("bw exited with {}", out.status) } else { err });
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    pub fn status(&self) -> BwStatus {
        let Some(l) = find() else {
            return BwStatus { installed: false, path: None, status: "missing".into(), email: None };
        };
        match self.run(&["status"], &[]).ok().and_then(|o| serde_json::from_str::<RawStatus>(&o).ok()) {
            Some(raw) => {
                // `bw status` reports "unlocked" only when our session key is valid.
                if raw.status != "unlocked" {
                    *self.session.lock().unwrap_or_else(|e| e.into_inner()) = None;
                }
                BwStatus { installed: true, path: Some(l.shown), status: raw.status, email: raw.user_email }
            }
            None => BwStatus { installed: true, path: Some(l.shown), status: "unauthenticated".into(), email: None },
        }
    }

    /// Unlocks the vault with the master password; keeps the session key in memory only.
    pub fn unlock(&self, master_password: &str) -> Result<()> {
        // The password goes through an environment variable of the child process, never the command line.
        let key = self
            .run(&["unlock", "--passwordenv", "HUBTERM_BW_PASSWORD", "--raw"], &[("HUBTERM_BW_PASSWORD", master_password)])
            .map_err(|e| {
                let m = e.to_string();
                if m.to_lowercase().contains("invalid master password") { anyhow!("wrong master password") } else { e }
            })?;
        if key.is_empty() || key.contains(' ') {
            bail!("unexpected answer from bw unlock");
        }
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Some(key);
        let _ = self.run(&["sync"], &[]); // pick up items added since the last sync
        Ok(())
    }

    pub fn lock(&self) {
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn require_unlocked(&self) -> Result<()> {
        if self.session.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
            bail!("Bitwarden is locked");
        }
        Ok(())
    }

    /// Login items matching `query` (name, username or URL).
    pub fn search(&self, query: &str) -> Result<Vec<BwItem>> {
        self.require_unlocked()?;
        let search_arg = format!("--search={query}");
        let out = self.run(&["list", "items", &search_arg], &[])?;
        let raw: Vec<RawItem> = serde_json::from_str(&out).context("unexpected output from bw list")?;
        Ok(raw
            .into_iter()
            .filter(|i| i.kind == 1)
            .map(|i| {
                let login = i.login.as_ref();
                BwItem {
                    id: i.id,
                    name: i.name,
                    username: login.and_then(|l| l.username.clone()),
                    uri: login.and_then(|l| l.uris.as_ref()).and_then(|u| u.first()).and_then(|u| u.uri.clone()),
                }
            })
            .take(50)
            .collect())
    }

    /// The password of a login item, by id.
    pub fn password(&self, item_id: &str) -> Result<String> {
        self.require_unlocked()?;
        if item_id.is_empty() || item_id.starts_with('-') {
            bail!("invalid Bitwarden item id");
        }
        let out = self.run(&["get", "item", item_id], &[]).map_err(|e| {
            if e.to_string().to_lowercase().contains("not found") { anyhow!("the Bitwarden item linked to this session no longer exists") } else { e }
        })?;
        let item: RawItem = serde_json::from_str(&out).context("unexpected output from bw get item")?;
        item.login
            .and_then(|l| l.password)
            .filter(|p| !p.is_empty())
            .ok_or_else(|| anyhow!("the Bitwarden item “{}” has no password", item.name))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const FAKE_BW: &str = r#"#!/bin/sh
echo "$@" >> "$(dirname "$0")/argv.log"
case "$1" in
  status) if [ "$BW_SESSION" = "SESSKEY" ]; then echo '{"status":"unlocked","userEmail":"me@example.com"}'; else echo '{"status":"locked","userEmail":"me@example.com"}'; fi ;;
  unlock) if [ "$HUBTERM_BW_PASSWORD" = "master" ]; then echo SESSKEY; else echo "Invalid master password." >&2; exit 1; fi ;;
  sync) echo "Syncing complete." ;;
  list) [ "$BW_SESSION" = "SESSKEY" ] || exit 1
        echo '[{"id":"i1","name":"QNAP admin","type":1,"login":{"username":"admin","password":"pw1","uris":[{"uri":"ssh://192.168.1.20"}]}},{"id":"n1","name":"a note","type":2}]' ;;
  get)  [ "$BW_SESSION" = "SESSKEY" ] || exit 1
        if [ "$3" = "i1" ]; then echo '{"id":"i1","name":"QNAP admin","type":1,"login":{"username":"admin","password":"pw1"}}';
        elif [ "$3" = "i2" ]; then echo '{"id":"i2","name":"empty","type":1,"login":{"username":"x","password":null}}';
        else echo "Not found." >&2; exit 1; fi ;;
esac
"#;

    #[test]
    fn unlock_search_and_fetch_with_fake_cli() {
        let dir = std::env::temp_dir().join(format!("hubterm-bw-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let bw = dir.join("bw");
        std::fs::write(&bw, FAKE_BW).unwrap();
        std::fs::set_permissions(&bw, std::fs::Permissions::from_mode(0o755)).unwrap();
        // SAFETY: only this test reads HUBTERM_BW_PATH.
        unsafe { std::env::set_var("HUBTERM_BW_PATH", &bw) };

        let b = Bitwarden::default();
        let st = b.status();
        assert!(st.installed);
        assert_eq!(st.status, "locked");
        assert_eq!(st.email.as_deref(), Some("me@example.com"));
        assert!(b.search("qnap").unwrap_err().to_string().contains("locked"));

        assert_eq!(b.unlock("nope").unwrap_err().to_string(), "wrong master password");
        b.unlock("master").unwrap();
        assert_eq!(b.status().status, "unlocked");

        let items = b.search("qnap").unwrap();
        assert_eq!(items.len(), 1, "only login items");
        assert_eq!(items[0].username.as_deref(), Some("admin"));
        assert_eq!(items[0].uri.as_deref(), Some("ssh://192.168.1.20"));
        assert_eq!(b.password("i1").unwrap(), "pw1");
        assert!(b.password("i2").unwrap_err().to_string().contains("no password"));
        assert!(b.password("zzz").unwrap_err().to_string().contains("no longer exists"));
        assert!(b.password("--help").is_err(), "ids can't smuggle options");

        let argv = std::fs::read_to_string(dir.join("argv.log")).unwrap();
        assert!(!argv.contains("master"), "master password must never be on the command line: {argv}");

        b.lock();
        assert!(b.password("i1").is_err());
    }
}
