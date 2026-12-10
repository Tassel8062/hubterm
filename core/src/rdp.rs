//! Remote Desktop sessions: builds the .rdp file that Windows' own Remote Desktop client
//! (mstsc.exe) opens. No secrets ever go into the file.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

pub const DEFAULT_PORT: u16 = 3389;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct RdpOptions {
    /// "fullscreen" or "window".
    pub display: String,
    /// Window size when `display` is "window".
    pub width: u32,
    pub height: u32,
    /// Use all monitors (full screen only).
    pub multimon: bool,
    /// Scale / resize the remote desktop with the window.
    pub fit: bool,
    pub clipboard: bool,
    /// Make this PC's drives available on the remote computer.
    pub drives: bool,
    pub printers: bool,
    /// "local" (play here), "remote" (leave on the remote computer) or "off".
    pub audio: String,
    /// Connect to the console / admin session (mstsc /admin).
    pub admin: bool,
}

impl Default for RdpOptions {
    fn default() -> Self {
        RdpOptions {
            display: "fullscreen".into(),
            width: 1600,
            height: 900,
            multimon: false,
            fit: true,
            clipboard: true,
            drives: false,
            printers: false,
            audio: "local".into(),
            admin: false,
        }
    }
}

/// Host names / IPs only: an .rdp file is line-based, so anything else could smuggle in settings.
pub fn validate_host(host: &str) -> Result<()> {
    let h = host.trim();
    if h.is_empty() || h.len() > 253 {
        bail!("enter the computer's name or IP address");
    }
    if !h.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '[' | ']' | '%')) {
        bail!("“{h}” isn't a valid computer name or IP address");
    }
    Ok(())
}

pub fn validate_username(user: &str) -> Result<()> {
    if user.len() > 256 || user.chars().any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')) {
        bail!("the user name contains characters Remote Desktop can't use");
    }
    Ok(())
}

/// Address for "full address:s:" — IPv6 literals need brackets when a port follows.
pub fn address(host: &str, port: u16) -> String {
    let h = host.trim();
    let h = if h.matches(':').count() >= 2 && !h.starts_with('[') { format!("[{h}]") } else { h.to_string() };
    if port == DEFAULT_PORT || port == 0 {
        h
    } else {
        format!("{h}:{port}")
    }
}

/// Contents of the .rdp file. `host`/`port` are where mstsc connects (127.0.0.1 and a local port
/// when the connection goes through an SSH tunnel).
pub fn rdp_file(host: &str, port: u16, username: &str, o: &RdpOptions) -> Result<String> {
    validate_host(host)?;
    validate_username(username)?;
    let b = |v: bool| if v { 1 } else { 0 };
    let full = o.display != "window";
    let mut lines = vec![
        format!("full address:s:{}", address(host, port)),
        format!("screen mode id:i:{}", if full { 2 } else { 1 }),
        format!("use multimon:i:{}", b(full && o.multimon)),
        format!("desktopwidth:i:{}", o.width.clamp(640, 7680)),
        format!("desktopheight:i:{}", o.height.clamp(480, 4320)),
        format!("smart sizing:i:{}", b(o.fit)),
        format!("dynamic resolution:i:{}", b(o.fit)),
        "session bpp:i:32".into(),
        format!(
            "audiomode:i:{}",
            match o.audio.as_str() {
                "remote" => 1,
                "off" => 2,
                _ => 0,
            }
        ),
        format!("redirectclipboard:i:{}", b(o.clipboard)),
        format!("redirectprinters:i:{}", b(o.printers)),
        format!("drivestoredirect:s:{}", if o.drives { "*" } else { "" }),
        "redirectsmartcards:i:0".into(),
        "redirectcomports:i:0".into(),
        format!("administrative session:i:{}", b(o.admin)),
        "autoreconnection enabled:i:1".into(),
        // 2 = warn when the remote computer's identity can't be verified (mstsc's default).
        "authentication level:i:2".into(),
        "negotiate security layer:i:1".into(),
        "prompt for credentials:i:0".into(),
        "displayconnectionbar:i:1".into(),
        "networkautodetect:i:1".into(),
        "bandwidthautodetect:i:1".into(),
        "connection type:i:7".into(),
    ];
    if !username.trim().is_empty() {
        lines.push(format!("username:s:{}", username.trim()));
    }
    Ok(lines.join("\r\n") + "\r\n")
}

/// mstsc writes and reads .rdp files as UTF-16LE with a byte-order mark.
pub fn encode_utf16(text: &str) -> Vec<u8> {
    let mut out = vec![0xFF, 0xFE];
    for u in text.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

/// Windows Credential Manager target that mstsc looks up for a computer.
pub fn credential_target(host: &str) -> String {
    format!("TERMSRV/{}", host.trim().trim_start_matches('[').trim_end_matches(']'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_a_file() {
        let o = RdpOptions { display: "window".into(), width: 1280, height: 720, drives: true, audio: "off".into(), admin: true, ..Default::default() };
        let f = rdp_file("pc.lan", 3390, "HOME\\me", &o).unwrap();
        assert!(f.contains("full address:s:pc.lan:3390\r\n"));
        assert!(f.contains("screen mode id:i:1\r\n"));
        assert!(f.contains("desktopwidth:i:1280\r\n"));
        assert!(f.contains("drivestoredirect:s:*\r\n"));
        assert!(f.contains("audiomode:i:2\r\n"));
        assert!(f.contains("administrative session:i:1\r\n"));
        assert!(f.contains("username:s:HOME\\me\r\n"));
        assert!(!f.contains("password"));
        let d = rdp_file("10.0.0.5", 3389, "", &RdpOptions::default()).unwrap();
        assert!(d.contains("full address:s:10.0.0.5\r\n") && d.contains("screen mode id:i:2") && !d.contains("username"));
        assert_eq!(address("fe80::1", 3390), "[fe80::1]:3390");
        assert_eq!(credential_target("[fe80::1]"), "TERMSRV/fe80::1");
        assert_eq!(&encode_utf16("a")[..], &[0xFF, 0xFE, b'a', 0]);
    }

    #[test]
    fn refuses_injection() {
        let o = RdpOptions::default();
        assert!(rdp_file("pc.lan\r\nalternate shell:s:cmd", 3389, "", &o).is_err());
        assert!(rdp_file("pc lan", 3389, "", &o).is_err());
        assert!(rdp_file("pc.lan", 3389, "me\nalternate shell:s:cmd", &o).is_err());
        assert!(rdp_file("", 3389, "", &o).is_err());
    }
}
