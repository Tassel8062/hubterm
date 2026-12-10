//! Import sessions from MobaXterm (`MobaXterm.ini` or an exported `.mxtsessions` file).
//!
//! Format notes (MobaXterm ~v20+):
//! ```text
//! [Bookmarks_1]
//! SubRep=Homelab\NAS
//! ImgNum=41
//! QNAP NAS= #109#0%192.168.1.20%22%admin%%-1%-1%%%%%0%0%0%_CurrentDrive_:\keys\qnap.ppk%...#MobaFont%10%...#0# #-1
//! ```
//! A line is `Name=<flag>#<icon>#<settings>#<terminal>#<start mode>#<comment>#<tab colour>`, where
//! `<settings>` is `%`-separated and starts with the session type (0 = SSH, 7 = SFTP, 4 = RDP, …).
use crate::store::{AuthMethod, SessionConfig, SessionKind};
use serde::Serialize;
use std::collections::HashMap;

#[derive(Serialize, Clone, Debug, Default)]
pub struct MobaImport {
    pub sessions: Vec<SessionConfig>,
    pub folders: Vec<String>,
    /// Sessions that weren't imported: (name, folder, reason).
    pub skipped: Vec<(String, String, String)>,
    /// Things changed for safety during import, shown in the preview.
    pub warnings: Vec<String>,
}

/// MobaXterm files are Windows-1252; turn them into a String without losing characters.
pub fn decode(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.trim_start_matches('\u{feff}').to_string();
    }
    const HIGH: [char; 32] = [
        '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž', '\u{8f}', '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9d}', 'ž', 'Ÿ',
    ];
    bytes
        .iter()
        .map(|&b| match b {
            0x80..=0x9f => HIGH[(b - 0x80) as usize],
            _ => b as char, // ASCII and Latin-1 map directly
        })
        .collect()
}

fn unescape(s: &str) -> String {
    s.replace("__PTVIRG__", ";")
        .replace("__DBLQUO__", "\"")
        .replace("__PIPE__", "|")
        .replace("__PERCENT__", "%")
        .replace("__DIEZE__", "#")
}

/// Expands MobaXterm's path placeholders.
fn expand_path(p: &str) -> Option<String> {
    let p = p.trim();
    if p.is_empty() {
        return None;
    }
    let env = |k: &str| std::env::var(k).unwrap_or_default();
    let drive = {
        let d = env("SystemDrive");
        if d.is_empty() { "C:".to_string() } else { d }
    };
    let profile = env("USERPROFILE");
    let out = p
        .replace("_CurrentDrive_", &drive)
        .replace("_ProfileDir_", &profile)
        .replace("_MyDocuments_", &format!("{profile}\\Documents"))
        .replace("_AppDataDir_", &env("APPDATA"))
        .replace("_DesktopDir_", &format!("{profile}\\Desktop"));
    // MobaXterm writes "C:" + "\path" sometimes as "_CurrentDrive_:\path" → "C::\path".
    Some(out.replace("::\\", ":\\"))
}

fn kind_name(t: &str) -> &'static str {
    match t {
        "0" => "SSH",
        "1" => "Telnet",
        "2" => "Rsh",
        "3" => "Xdmcp",
        "4" => "RDP",
        "5" => "VNC",
        "6" => "FTP",
        "7" => "SFTP",
        "8" => "Serial",
        "9" => "File",
        "10" => "Shell",
        "11" => "Browser",
        "12" => "Mosh",
        "13" => "AWS S3",
        "14" => "WSL",
        _ => "unknown",
    }
}

fn field<'a>(f: &'a [&'a str], i: usize) -> &'a str {
    f.get(i).copied().unwrap_or("").trim()
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Parses the [Bookmarks*] sections. `root` is prepended to every folder (e.g. "MobaXterm"), or "" to keep folders as-is.
pub fn parse(text: &str, root: &str) -> MobaImport {
    let mut out = MobaImport::default();
    let mut in_bookmarks = false;
    let mut folder = String::new();
    // Jump hosts are created once per (host, port, user, previous_hop) and shared.
    let mut gateways: HashMap<(String, u16, String, Option<String>), String> = HashMap::new();
    let mut gateway_sessions: Vec<SessionConfig> = vec![];
    let join_root = |f: &str| -> String {
        let f = f.split('\\').map(str::trim).filter(|s| !s.is_empty()).collect::<Vec<_>>().join("/");
        match (root.is_empty(), f.is_empty()) {
            (true, _) => f,
            (false, true) => root.to_string(),
            (false, false) => format!("{root}/{f}"),
        }
    };

    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        let t = line.trim();
        if t.len() >= 2 && t.starts_with('[') && t.ends_with(']') {
            let name = &t[1..t.len() - 1];
            in_bookmarks = name == "Bookmarks" || name.starts_with("Bookmarks_");
            folder = join_root("");
            continue;
        }
        if !in_bookmarks || t.is_empty() {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        let key = key.trim();
        if key == "SubRep" {
            folder = join_root(value);
            if !folder.is_empty() && !out.folders.contains(&folder) {
                out.folders.push(folder.clone());
            }
            continue;
        }
        if key == "ImgNum" || !value.contains('#') {
            continue;
        }
        let parts: Vec<&str> = value.split('#').collect();
        // parts[0] = logout flag, [1] = icon, [2] = settings, [3] = terminal, [4] start mode, [5] comment, [6] colour
        let settings: Vec<&str> = parts.get(2).copied().unwrap_or("").split('%').collect();
        let kind = field(&settings, 0);
        let name = key.to_string();
        if kind == "4" {
            let host = field(&settings, 1).to_string();
            if host.is_empty() {
                out.skipped.push((name, folder.clone(), "no host".into()));
                continue;
            }
            out.sessions.push(SessionConfig {
                id: new_id(),
                name,
                folder: folder.clone(),
                kind: SessionKind::Rdp,
                host,
                port: field(&settings, 2).parse::<u16>().ok().filter(|p| *p > 0).unwrap_or(crate::rdp::DEFAULT_PORT),
                username: field(&settings, 3).to_string(),
                rdp: Some(Default::default()),
                ..Default::default()
            });
            continue;
        }
        if kind != "0" && kind != "7" {
            out.skipped.push((name, folder.clone(), format!("{} sessions aren't supported yet", kind_name(kind))));
            continue;
        }
        let host = field(&settings, 1).to_string();
        if host.is_empty() {
            out.skipped.push((name, folder.clone(), "no host".into()));
            continue;
        }
        let port = field(&settings, 2).parse::<u16>().ok().filter(|p| *p > 0).unwrap_or(22);
        let username = field(&settings, 3).to_string();
        let (key_idx, command) = if kind == "0" { (14, unescape(field(&settings, 7))) } else { (9, String::new()) };
        let mut key_path = expand_path(field(&settings, key_idx));
        if key_path.as_deref().is_some_and(crate::grants::is_network_path) {
            out.warnings.push(format!("{name}: key file on a network share was removed ({})", key_path.unwrap_or_default()));
            key_path = None;
        }

        let mut s = SessionConfig {
            id: new_id(),
            name: name.clone(),
            folder: folder.clone(),
            kind: SessionKind::Ssh,
            host,
            port,
            username: username.clone(),
            auth: if key_path.is_some() { AuthMethod::Key } else { AuthMethod::Password },
            key_path,
            startup_command: Some(command).filter(|c| !c.trim().is_empty()),
            ..Default::default()
        };

        // SSH gateways (jump hosts): lists separated by "__PIPE__", outermost first.
        if kind == "0" {
            let hosts: Vec<String> = field(&settings, 8).split("__PIPE__").map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect();
            let ports: Vec<&str> = field(&settings, 9).split("__PIPE__").collect();
            let users: Vec<&str> = field(&settings, 10).split("__PIPE__").collect();
            let keys: Vec<&str> = field(&settings, 15).split("__PIPE__").collect();
            let mut previous: Option<String> = None;
            for (i, gh) in hosts.iter().enumerate() {
                let gp = ports.get(i).and_then(|p| p.trim().parse::<u16>().ok()).filter(|p| *p > 0).unwrap_or(22);
                let gu = users.get(i).map(|u| u.trim().to_string()).filter(|u| !u.is_empty()).unwrap_or_else(|| username.clone());
                let k = (gh.clone(), gp, gu.clone(), previous.clone());
                let id = gateways
                    .entry(k)
                    .or_insert_with(|| {
                        let raw_gkey = keys.get(i).and_then(|k| expand_path(k));
                        let gkey = if raw_gkey.as_deref().is_some_and(crate::grants::is_network_path) {
                            out.warnings.push(format!("Jump {gu}@{gh}: key file on a network share was removed ({})", raw_gkey.unwrap_or_default()));
                            None
                        } else {
                            raw_gkey
                        };
                        let g = SessionConfig {
                            id: new_id(),
                            name: format!("Jump {gu}@{gh}"),
                            folder: join_root("Jump hosts"),
                            kind: SessionKind::Ssh,
                            host: gh.clone(),
                            port: gp,
                            username: gu.clone(),
                            auth: if gkey.is_some() { AuthMethod::Key } else { AuthMethod::Password },
                            key_path: gkey,
                            jump_host_id: previous.clone(),
                            ..Default::default()
                        };
                        let id = g.id.clone();
                        gateway_sessions.push(g);
                        id
                    })
                    .clone();
                previous = Some(id);
            }
            s.jump_host_id = previous;
        }
        out.sessions.push(s);
    }
    if !gateway_sessions.is_empty() {
        let f = join_root("Jump hosts");
        if !out.folders.contains(&f) {
            out.folders.push(f);
        }
        out.sessions.extend(gateway_sessions);
    }
    out
}

/// Places MobaXterm usually keeps its sessions on Windows.
pub fn default_locations() -> Vec<std::path::PathBuf> {
    let mut v = vec![];
    if let Some(p) = std::env::var_os("APPDATA") {
        v.push(std::path::PathBuf::from(p).join("MobaXterm").join("MobaXterm.ini"));
    }
    if let Some(p) = std::env::var_os("USERPROFILE") {
        v.push(std::path::PathBuf::from(&p).join("Documents").join("MobaXterm").join("MobaXterm.ini"));
        v.push(std::path::PathBuf::from(&p).join("OneDrive").join("Documents").join("MobaXterm").join("MobaXterm.ini"));
    }
    v.into_iter().filter(|p| p.is_file()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "[Misc]\r\nSomething=1\r\n\
[Bookmarks]\r\nSubRep=\r\nImgNum=42\r\n\
Router= #109#0%192.168.1.1%22%admin%%-1%-1%%%%%0%0%0%%%-1%0%0%0%%1080%%0%0%1#MobaFont%10%0%0%-1%15%236,236,236%30,30,30%180,180,192%0%-1%0%%xterm%-1%0%_Std_Colors_0_%80%24%0%1%-1%<none>%%0%0%-1#0# #-1\r\n\
[Bookmarks_1]\r\nSubRep=Homelab\\NAS\r\nImgNum=41\r\n\
QNAP NAS= #109#0%192.168.1.20%2222%xswan%%-1%-1%echo hi__PTVIRG__ ls%%%%0%0%0%_CurrentDrive_:\\Users\\x\\keys\\qnap.ppk%%-1%0%0%0%%1080%%0%0%1#MobaFont%10#0# #-1\r\n\
Inside box= #109#0%10.0.0.5%22%root%%-1%-1%%bastion.example.com__PIPE__10.0.0.1%22__PIPE__2200%ops__PIPE__%%0%0%%%-1%0%0%0%%1080%%0%0%1#MobaFont%10#0# #-1\r\n\
Desktop= #91#4%192.168.1.50%3389%me%0%0%0%0%-1%0%0%%%%%0%0%%-1%%-1%-1%0%-1%0%-1%0%0%0%-1%0%#MobaFont%10#0# #-1\r\n\
Files= #140#7%files.example.com%22%bob%-1%-1%%%%_CurrentDrive_:\\k\\id_rsa%0%%%%%%0#MobaFont%10#0# #-1\r\n\
[Bookmarks_2]\r\nSubRep=Caf\u{e9}\r\nImgNum=41\r\n\
Box= #109#0%box.lan%%%%-1%-1%%%%%0%0%0%%%-1#MobaFont#0# #-1\r\n";

    #[test]
    fn parses_folders_sessions_and_jump_hosts() {
        std::env::set_var("SystemDrive", "C:");
        let r = parse(SAMPLE, "MobaXterm");
        let by_name = |n: &str| r.sessions.iter().find(|s| s.name == n).unwrap_or_else(|| panic!("{n} missing: {:?}", r.sessions.iter().map(|s| &s.name).collect::<Vec<_>>()));

        let router = by_name("Router");
        assert_eq!((router.host.as_str(), router.port, router.username.as_str(), router.folder.as_str()), ("192.168.1.1", 22, "admin", "MobaXterm"));
        assert_eq!(router.auth, AuthMethod::Password);

        let nas = by_name("QNAP NAS");
        assert_eq!(nas.folder, "MobaXterm/Homelab/NAS");
        assert_eq!(nas.port, 2222);
        assert_eq!(nas.auth, AuthMethod::Key);
        assert_eq!(nas.key_path.as_deref(), Some("C:\\Users\\x\\keys\\qnap.ppk"));
        assert_eq!(nas.startup_command.as_deref(), Some("echo hi; ls"));

        // Two gateways: PC -> bastion -> 10.0.0.1:2200 -> target
        let inside = by_name("Inside box");
        let hop2 = r.sessions.iter().find(|s| Some(&s.id) == inside.jump_host_id.as_ref()).unwrap();
        assert_eq!((hop2.host.as_str(), hop2.port, hop2.username.as_str()), ("10.0.0.1", 2200, "root"), "empty gateway user falls back to session user");
        let hop1 = r.sessions.iter().find(|s| Some(&s.id) == hop2.jump_host_id.as_ref()).unwrap();
        assert_eq!((hop1.host.as_str(), hop1.username.as_str(), hop1.jump_host_id.as_deref()), ("bastion.example.com", "ops", None));
        assert_eq!(hop1.folder, "MobaXterm/Jump hosts");

        let files = by_name("Files");
        assert_eq!((files.host.as_str(), files.username.as_str()), ("files.example.com", "bob"));
        assert_eq!(files.key_path.as_deref(), Some("C:\\k\\id_rsa"));

        let boxs = by_name("Box");
        assert_eq!((boxs.port, boxs.username.as_str(), boxs.folder.as_str()), (22, "", "MobaXterm/Café"));

        let desk = by_name("Desktop");
        assert_eq!((desk.kind, desk.host.as_str(), desk.port, desk.username.as_str()), (SessionKind::Rdp, "192.168.1.50", 3389, "me"));
        assert!(r.skipped.is_empty(), "{:?}", r.skipped);
        assert!(r.folders.contains(&"MobaXterm/Homelab/NAS".to_string()));
    }

    #[test]
    fn hostile_input_is_handled() {
        // A lone "[" used to panic; network-share key paths are dropped with a warning.
        let text = "[\r\n[Bookmarks]\r\nSubRep=\r\nEvil= #109#0%10.0.0.9%22%root%%-1%-1%%%%%0%0%0%\\\\attacker\\s\\id_rsa%%-1#MobaFont#0# #-1\r\n";
        let r = parse(text, "");
        assert_eq!(r.sessions.len(), 1);
        assert_eq!(r.sessions[0].key_path, None);
        assert_eq!(r.sessions[0].auth, AuthMethod::Password);
        assert!(r.warnings[0].contains("network share"), "{:?}", r.warnings);
    }

    #[test]
    fn keeps_folders_without_root_and_decodes_cp1252() {
        let r = parse(SAMPLE, "");
        assert!(r.sessions.iter().any(|s| s.name == "Router" && s.folder.is_empty()));
        assert!(r.sessions.iter().any(|s| s.folder == "Homelab/NAS"));
        assert_eq!(decode(b"Caf\xe9 \x80"), "Café €");
        assert_eq!(decode("Café".as_bytes()), "Café");
    }
}
