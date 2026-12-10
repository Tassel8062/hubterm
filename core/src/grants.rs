//! Which local files and folders the UI may use.
//!
//! The web UI never gets to name arbitrary paths: files and folders become usable only when the
//! person drops them on the window or picks them in a dialog run by the backend. That way, even a
//! compromised UI can't read or write files the person didn't choose.
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// `\\server\share\…`, `//server/…`, `\\?\UNC\…` and other `\\?\` device paths. Opening such a
/// path makes Windows authenticate to the server, which can leak the user's login hash.
pub fn is_network_path(p: &str) -> bool {
    // Windows treats any two leading separators — `\\`, `//`, `/\`, `\/` — as a UNC or device path.
    let t: Vec<char> = p.trim_start().chars().take(4).collect();
    let sep = |c: Option<&char>| matches!(c, Some('\\') | Some('/'));
    (sep(t.first()) && sep(t.get(1))) || (sep(t.first()) && t.get(1) == Some(&'?') && t.get(2) == Some(&'?'))
}

fn normalize(p: &Path) -> Option<PathBuf> {
    if let Ok(c) = std::fs::canonicalize(p) {
        return Some(c);
    }
    if p.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return None;
    }
    let mut cur = p;
    let mut tail: Vec<&std::ffi::OsStr> = Vec::new();
    while let Some(name) = cur.file_name() {
        tail.push(name);
        let Some(parent) = cur.parent() else { break };
        cur = parent;
        if let Ok(mut base) = std::fs::canonicalize(cur) {
            for seg in tail.into_iter().rev() {
                base.push(seg);
            }
            return Some(base);
        }
    }
    Some(p.to_path_buf())
}

#[derive(Serialize, Deserialize, Default)]
struct Persisted {
    dirs: Vec<PathBuf>,
}

pub struct Grants {
    /// Where folders the person chose to keep using (e.g. their download folder) are remembered.
    path: Option<PathBuf>,
    files: Mutex<HashSet<PathBuf>>,
    dirs: Mutex<HashSet<PathBuf>>,
    persistent: Mutex<HashSet<PathBuf>>,
}

/// Strips Windows' `\\?\C:\...` verbatim local-drive prefix (never `\\?\UNC\...`) so persisted
/// canonicalized folders survive a restart while still rejecting UNC/device paths.
fn strip_verbatim_drive(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        let b = rest.as_bytes();
        if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            return PathBuf::from(rest);
        }
    }
    p.to_path_buf()
}

impl Grants {
    pub fn load(path: Option<PathBuf>) -> Self {
        let persisted: Persisted = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let dirs: HashSet<PathBuf> = persisted
            .dirs
            .iter()
            .map(|d| strip_verbatim_drive(d))
            .filter(|d| !is_network_path(&d.to_string_lossy()))
            .filter_map(|d| normalize(&d))
            .collect();
        Grants { path, files: Mutex::new(HashSet::new()), persistent: Mutex::new(dirs.clone()), dirs: Mutex::new(dirs) }
    }

    /// Allows a file or folder (and, for a folder, everything inside it) for this run.
    pub fn grant(&self, p: &Path) {
        if is_network_path(&p.to_string_lossy()) {
            return;
        }
        let Some(n) = normalize(p) else { return };
        if n.is_dir() {
            self.dirs.lock().unwrap_or_else(|e| e.into_inner()).insert(n);
        } else {
            self.files.lock().unwrap_or_else(|e| e.into_inner()).insert(n);
        }
    }

    /// Allows a folder and remembers it across restarts.
    pub fn grant_dir_persistent(&self, p: &Path) {
        if is_network_path(&p.to_string_lossy()) {
            return;
        }
        let Some(n) = normalize(p) else { return };
        self.dirs.lock().unwrap_or_else(|e| e.into_inner()).insert(n.clone());
        let mut keep = self.persistent.lock().unwrap_or_else(|e| e.into_inner());
        keep.insert(n);
        if let Some(path) = &self.path {
            let data = Persisted { dirs: keep.iter().cloned().collect() };
            if let Ok(bytes) = serde_json::to_vec_pretty(&data) {
                if let Some(dir) = path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                let _ = std::fs::write(path, bytes);
            }
        }
    }

    /// True if `p` was granted itself or lies inside a granted folder.
    pub fn allows(&self, p: &Path) -> bool {
        if is_network_path(&p.to_string_lossy()) {
            return false;
        }
        let Some(n) = normalize(p) else { return false };
        if self.files.lock().unwrap_or_else(|e| e.into_inner()).contains(&n) {
            return true;
        }
        self.dirs.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|d| n.starts_with(d))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_granted_paths_are_allowed() {
        let root = std::env::temp_dir().join(format!("hubterm-grants-{}", uuid::Uuid::new_v4()));
        let dir = root.join("picked");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/a.txt"), "x").unwrap();
        std::fs::write(root.join("dropped.txt"), "x").unwrap();
        std::fs::write(root.join("secret.txt"), "x").unwrap();
        let store = root.join("grants.json");

        let g = Grants::load(Some(store.clone()));
        assert!(!g.allows(&root.join("secret.txt")));
        g.grant(&root.join("dropped.txt"));
        assert!(g.allows(&root.join("dropped.txt")));
        assert!(!g.allows(&root.join("secret.txt")), "granting a file doesn't open its folder");
        g.grant_dir_persistent(&dir);
        assert!(g.allows(&dir.join("sub/a.txt")));
        assert!(g.allows(&dir.join("sub/new-file.txt")), "non-existent child inside granted dir is allowed");
        assert!(!g.allows(&dir.join("../secret.txt")), "no escaping with ..");
        assert!(!g.allows(&dir.join("../nonexistent.txt")), "no escaping with .. for non-existent files");

        // Folder grants survive a restart; file grants don't.
        let g2 = Grants::load(Some(store));
        assert!(g2.allows(&dir.join("sub/a.txt")));
        assert!(!g2.allows(&root.join("dropped.txt")));
    }

    #[test]
    fn network_paths_are_never_allowed() {
        assert!(is_network_path(r"\\evil\share\id_rsa"));
        assert!(is_network_path("//evil/share/id_rsa"));
        assert!(is_network_path(r"\\?\UNC\evil\share\x"));
        assert!(is_network_path(r"\\?\C:\x"));
        assert!(!is_network_path(r"C:\Users\me\.ssh\id_ed25519"));
        assert!(is_network_path(r"/\evil\s\id"));
        assert!(is_network_path(r"\/evil/s/id"));
        assert!(is_network_path(r" \\evil\s"));
        assert!(is_network_path(r"\??\UNC\evil\s"));
        assert!(is_network_path(r"\\.\pipe\x"));
        assert!(!is_network_path("/home/me/.ssh/id"));
        let g = Grants::load(None);
        g.grant(Path::new(r"\\evil\share"));
        assert!(!g.allows(Path::new(r"\\evil\share\x")));
    }
}
