//! Scheduled backups of everything HubTerm keeps (sessions, folders, tunnels, settings, trusted
//! servers) to a folder the person chose, e.g. OneDrive or a NAS share. One JSON file per backup;
//! no passwords are ever included (HubTerm doesn't store any).

use crate::store::{KnownHost, Library};
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const FORMAT: &str = "hubterm-backup";
const PREFIX: &str = "HubTerm-backup-";
const MAX_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct BackupConfig {
    pub enabled: bool,
    /// Chosen in a folder dialog (never typed in by the UI).
    pub folder: Option<String>,
    pub every_hours: u32,
    /// How many backup files to keep in the folder; older HubTerm backups are deleted.
    pub keep: u32,
    /// Unix seconds of the last successful backup.
    pub last_ok: Option<u64>,
    pub last_file: Option<String>,
    /// Unix seconds of the last attempt (success or not).
    pub last_attempt: Option<u64>,
    pub last_error: Option<String>,
}

impl Default for BackupConfig {
    fn default() -> Self {
        BackupConfig { enabled: false, folder: None, every_hours: 24, keep: 30, last_ok: None, last_file: None, last_attempt: None, last_error: None }
    }
}

impl BackupConfig {
    pub fn load(path: &Path) -> BackupConfig {
        std::fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        Ok(())
    }

    /// Cleans values coming from the UI.
    pub fn set_schedule(&mut self, enabled: bool, every_hours: u32, keep: u32) {
        self.enabled = enabled;
        self.every_hours = every_hours.clamp(1, 24 * 31);
        self.keep = keep.clamp(1, 1000);
    }

    /// Due when enabled and the interval has passed since the last success. After a failure
    /// (e.g. the NAS is off) it retries hourly rather than every minute.
    pub fn is_due(&self, now: u64) -> bool {
        if !self.enabled || self.folder.is_none() {
            return false;
        }
        let every = self.every_hours.max(1) as u64 * 3600;
        let since_ok = self.last_ok.map(|t| now.saturating_sub(t)).unwrap_or(u64::MAX);
        let since_try = self.last_attempt.map(|t| now.saturating_sub(t)).unwrap_or(u64::MAX);
        since_ok >= every && since_try >= every.min(3600)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Bundle {
    pub format: String,
    pub version: u32,
    /// Unix seconds.
    pub created: u64,
    pub app_version: String,
    pub library: Library,
    pub settings: serde_json::Value,
    pub known_hosts: Vec<KnownHost>,
}

impl Bundle {
    pub fn new(app_version: &str, library: Library, settings: serde_json::Value, known_hosts: Vec<KnownHost>) -> Bundle {
        Bundle { format: FORMAT.into(), version: 1, created: now(), app_version: app_version.into(), library, settings, known_hosts }
    }
}

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// "2026-11-27_2130" (UTC) for file names.
pub fn stamp(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}_{:02}{:02}{:02}", rem / 3600, (rem % 3600) / 60, rem % 60)
}

/// This PC's name, made safe for a file name, so several PCs can share one backup folder.
pub fn machine_tag() -> String {
    let raw = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "pc".into());
    let t: String = raw.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(32).collect();
    if t.is_empty() { "pc".into() } else { t.to_uppercase() }
}

/// Writes a backup into `folder` and deletes this PC's oldest HubTerm backups beyond `keep`
/// (backups from other PCs in the same folder are left alone).
pub fn write(folder: &Path, bundle: &Bundle, keep: u32) -> Result<PathBuf> {
    write_as(folder, bundle, keep, &machine_tag())
}

pub fn write_as(folder: &Path, bundle: &Bundle, keep: u32, machine: &str) -> Result<PathBuf> {
    if !folder.is_dir() {
        bail!("the backup folder {} isn't available", folder.display());
    }
    let mine = format!("{PREFIX}{machine}-");
    let mut path = folder.join(format!("{mine}{}Z.json", stamp(bundle.created)));
    let mut n = 2;
    while path.exists() {
        path = folder.join(format!("{mine}{}Z-{n:03}.json", stamp(bundle.created)));
        n += 1;
    }
    let tmp = path.with_extension("partial");
    if let Err(e) = std::fs::write(&tmp, serde_json::to_vec_pretty(bundle)?) {
        let _ = std::fs::remove_file(&tmp);
        return Err(anyhow::Error::from(e).context(format!("couldn't write to {}", folder.display())));
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    prune(folder, keep.max(1) as usize, &mine);
    Ok(path)
}

/// Only this PC's HubTerm backup files are ever deleted, oldest first.
fn prune(folder: &Path, keep: usize, mine: &str) {
    let Ok(rd) = std::fs::read_dir(folder) else { return };
    let mut ours: Vec<PathBuf> = rd
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(mine) && n.ends_with(".json")))
        .collect();
    // Names carry a sortable UTC time (and a zero-padded counter for same-second backups).
    ours.sort();
    let extra = ours.len().saturating_sub(keep);
    for p in ours.into_iter().take(extra) {
        let _ = std::fs::remove_file(p);
    }
}

pub fn read(path: &Path) -> Result<Bundle> {
    let meta = std::fs::metadata(path)?;
    if meta.len() > MAX_BYTES {
        bail!("that file is too large to be a HubTerm backup");
    }
    let text = std::fs::read_to_string(path)?;
    let b: Bundle = serde_json::from_str(&text).map_err(|_| anyhow::anyhow!("that isn't a HubTerm backup file"))?;
    if b.format != FORMAT {
        bail!("that isn't a HubTerm backup file");
    }
    if !b.settings.is_object() && !b.settings.is_null() {
        bail!("the backup's settings are damaged");
    }
    Ok(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps_dates() {
        assert_eq!(stamp(0), "1970-01-01_000000");
        assert_eq!(stamp(1_795_901_400), "2026-11-28_213000");
        assert_eq!(stamp(951_782_400), "2000-02-29_000000");
    }

    #[test]
    fn due_rules() {
        let mut c = BackupConfig { enabled: true, folder: Some("x".into()), every_hours: 24, ..Default::default() };
        assert!(c.is_due(10_000_000), "never ran");
        c.last_ok = Some(10_000_000);
        c.last_attempt = c.last_ok;
        assert!(!c.is_due(10_000_000 + 23 * 3600));
        assert!(c.is_due(10_000_000 + 24 * 3600));
        c.last_attempt = Some(10_000_000 + 24 * 3600); // failed attempt
        assert!(!c.is_due(10_000_000 + 24 * 3600 + 1800), "retry hourly after a failure");
        assert!(c.is_due(10_000_000 + 25 * 3600));
        c.enabled = false;
        assert!(!c.is_due(u64::MAX / 2));
    }

    #[test]
    fn writes_reads_and_prunes() {
        let dir = std::env::temp_dir().join(format!("hubterm-ab-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("my-notes.json"), "{}").unwrap();
        let mut lib = Library::default();
        lib.folders.push("Homelab".into());
        let mut paths = vec![];
        for i in 0..4 {
            let mut b = Bundle::new("0.8.0", lib.clone(), serde_json::json!({"fontSize": 14}), vec![KnownHost { host: "nas".into(), port: 22, fingerprint: "SHA256:x".into() }]);
            b.created = 1_795_901_400 + i * 3600;
            paths.push(write_as(&dir, &b, 3, "PC1").unwrap());
        }
        // Another PC's backups in the same folder are never pruned by this one.
        let other = write_as(&dir, &Bundle::new("0.8.0", lib.clone(), serde_json::json!({}), vec![]), 1, "PC2").unwrap();
        assert!(other.file_name().unwrap().to_str().unwrap().starts_with("HubTerm-backup-PC2-"));
        assert!(!paths[0].exists(), "oldest pruned");
        assert!(paths[1].exists() && paths[3].exists());
        assert!(dir.join("my-notes.json").exists(), "other files untouched");
        let back = read(&paths[3]).unwrap();
        assert_eq!(back.library.folders, vec!["Homelab".to_string()]);
        assert_eq!(back.known_hosts[0].fingerprint, "SHA256:x");
        assert!(read(&dir.join("my-notes.json")).is_err());
        assert!(write(&dir.join("missing"), &back, 3).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
