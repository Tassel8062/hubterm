//! SFTP operations over an existing SSH connection.
use anyhow::{anyhow, bail, Context, Result};
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::FileType;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Largest file the built-in editor will open.
pub const MAX_EDIT_BYTES: u64 = 5 * 1024 * 1024;
const CHUNK: usize = 64 * 1024;

#[derive(Serialize, Clone, Debug)]
pub struct RemoteEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub is_link: bool,
    pub size: u64,
    /// Unix seconds.
    pub mtime: Option<u32>,
    /// e.g. "rwxr-xr-x"
    pub perms: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct TransferEvent {
    pub transfer_id: String,
    /// "upload" | "download"
    pub direction: &'static str,
    /// Name of the item being transferred (top-level file or folder).
    pub name: String,
    /// Local file or folder (destination for downloads, source for uploads).
    pub local_path: String,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub finished: bool,
    pub error: Option<String>,
}

pub fn join(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

pub fn parent(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) | None => "/".into(),
        Some(i) => trimmed[..i].into(),
    }
}

fn basename(path: &str) -> String {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string()
}

fn perms_string(mode: Option<u32>) -> String {
    let Some(m) = mode else { return String::new() };
    let bits = [(0o400, 'r'), (0o200, 'w'), (0o100, 'x'), (0o040, 'r'), (0o020, 'w'), (0o010, 'x'), (0o004, 'r'), (0o002, 'w'), (0o001, 'x')];
    bits.iter().map(|(b, c)| if m & b != 0 { *c } else { '-' }).collect()
}

/// A remote file name is only used locally if it can't escape the target folder.
fn safe_local_name(name: &str) -> Result<String> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        bail!("refusing unsafe remote file name {name:?}");
    }
    // Characters Windows doesn't allow in file names; ':' would also create an alternate data stream.
    // Bidi/format characters are dropped so a name like "invoice\u{202E}txt.exe" can't pose as a .txt.
    let cleaned: String = name
        .chars()
        .filter(|c| !matches!(*c as u32, 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2069 | 0xFEFF | 0x061C))
        .map(|c| if matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') || (c as u32) < 32 || c as u32 == 0x7f { '_' } else { c })
        .collect();
    let mut cleaned = cleaned.trim_end_matches(['.', ' ']).to_string();
    if cleaned.is_empty() {
        bail!("refusing unsafe remote file name {name:?}");
    }
    // Reserved device names (CON, NUL, COM1, LPT¹…) can't be normal files on Windows, even with an extension.
    let stem = cleaned.split('.').next().unwrap_or("").trim_end().to_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.chars().count() == 4
            && stem.chars().nth(3).is_some_and(|d| d.is_ascii_digit() || matches!(d, '¹' | '²' | '³')));
    if reserved {
        cleaned.insert(0, '_');
    }
    // Files Explorer acts on just by showing a folder (they can point it at a network share and
    // leak your Windows login hash). Renamed so they're kept as plain data.
    let lower = cleaned.to_lowercase();
    let trigger = lower == "desktop.ini"
        || [
            ".scf",
            ".url",
            ".lnk",
            ".library-ms",
            ".searchconnector-ms",
            ".search-ms",
            ".settingcontent-ms",
            ".website",
            ".theme",
            ".themepack",
        ]
        .iter()
        .any(|x| lower.ends_with(x));
    if trigger {
        cleaned.push_str(".txt");
    }
    Ok(cleaned)
}

/// Marks a downloaded file as coming from another computer ("Mark of the Web"), like a browser
/// download, so Windows SmartScreen and Office Protected View check it before it runs or opens.
fn mark_from_internet(path: &Path) {
    #[cfg(windows)]
    {
        let mut ads = path.as_os_str().to_owned();
        ads.push(":Zone.Identifier");
        let _ = std::fs::write(std::path::PathBuf::from(ads), "[ZoneTransfer]\r\nZoneId=3\r\n");
    }
    #[cfg(not(windows))]
    let _ = path;
}

/// Folder depth limit for recursive operations, so a server can't make us recurse forever.
const MAX_DEPTH: u32 = 64;
/// Most files + folders one download may create.
const MAX_DOWNLOAD_ITEMS: u64 = 250_000;

pub async fn home(sftp: &SftpSession) -> Result<String> {
    Ok(sftp.canonicalize(".").await?)
}

pub async fn list(sftp: &SftpSession, dir: &str) -> Result<Vec<RemoteEntry>> {
    let mut out = Vec::new();
    for entry in sftp.read_dir(dir).await.with_context(|| format!("cannot open {dir}"))? {
        let name = entry.file_name();
        if name == "." || name == ".." {
            continue;
        }
        let path = join(dir, &name);
        let meta = entry.metadata();
        let is_link = entry.file_type() == FileType::Symlink;
        let mut is_dir = entry.file_type() == FileType::Dir;
        let mut size = meta.size.unwrap_or(0);
        if is_link {
            // Follow the link to see whether it points at a folder.
            if let Ok(target) = sftp.metadata(path.as_str()).await {
                is_dir = target.is_dir();
                size = target.size.unwrap_or(size);
            }
        }
        out.push(RemoteEntry { name, path, is_dir, is_link, size, mtime: meta.mtime, perms: perms_string(meta.permissions) });
    }
    out.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    Ok(out)
}

pub async fn read_for_edit(sftp: &SftpSession, path: &str) -> Result<String> {
    let meta = sftp.metadata(path).await.with_context(|| format!("cannot open {path}"))?;
    if meta.is_dir() {
        bail!("{path} is a folder");
    }
    let too_big = || anyhow!("file is larger than {} MB — download it instead", MAX_EDIT_BYTES / 1024 / 1024);
    if meta.size.unwrap_or(0) > MAX_EDIT_BYTES {
        return Err(too_big());
    }
    // Don't trust the reported size: read at most the limit (+1 byte to notice if there's more).
    let mut f = sftp.open(path).await.with_context(|| format!("cannot read {path}"))?;
    let mut bytes = Vec::new();
    (&mut f).take(MAX_EDIT_BYTES + 1).read_to_end(&mut bytes).await.with_context(|| format!("cannot read {path}"))?;
    let _ = f.shutdown().await;
    if bytes.len() as u64 > MAX_EDIT_BYTES {
        return Err(too_big());
    }
    if bytes.iter().take(8192).any(|b| *b == 0) {
        bail!("this looks like a binary file — download it instead");
    }
    String::from_utf8(bytes).map_err(|_| anyhow!("file isn't UTF-8 text, so editing could corrupt it — download it instead"))
}

pub async fn write(sftp: &SftpSession, path: &str, data: &[u8]) -> Result<()> {
    sftp.write(path, data).await.with_context(|| format!("cannot save {path}"))
}

pub async fn mkdir(sftp: &SftpSession, path: &str) -> Result<()> {
    sftp.create_dir(path).await.with_context(|| format!("cannot create folder {path}"))
}

pub async fn rename(sftp: &SftpSession, from: &str, to: &str) -> Result<()> {
    sftp.rename(from, to).await.with_context(|| format!("cannot rename {from}"))
}

/// Deletes a file, or a folder and everything in it.
pub fn remove<'a>(sftp: &'a SftpSession, path: &'a str) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
    remove_at(sftp, path, 0)
}

fn remove_at<'a>(sftp: &'a SftpSession, path: &'a str, depth: u32) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
    Box::pin(async move {
        if depth > MAX_DEPTH {
            bail!("folders nested too deeply under {path}");
        }
        let p = path.trim_end_matches('/');
        if p.is_empty() || p == "/" {
            bail!("refusing to delete /");
        }
        let meta = sftp.symlink_metadata(path).await.with_context(|| format!("cannot find {path}"))?;
        if meta.is_dir() {
            for entry in sftp.read_dir(path).await.with_context(|| format!("cannot open {path}"))? {
                let name = entry.file_name();
                if name == "." || name == ".." {
                    continue;
                }
                let child = join(path, &name);
                if entry.file_type() == FileType::Symlink {
                    sftp.remove_file(child.as_str()).await?; // remove the link, never follow it
                } else {
                    remove_at(sftp, &child, depth + 1).await?;
                }
            }
            sftp.remove_dir(path).await.with_context(|| format!("cannot delete folder {path}"))
        } else {
            sftp.remove_file(path).await.with_context(|| format!("cannot delete {path}"))
        }
    })
}

// ------------------------------------------------------------- transfers

pub struct Progress<'a> {
    pub ev: TransferEvent,
    pub cancel: Arc<AtomicBool>,
    pub emit: &'a (dyn Fn(&TransferEvent) + Send + Sync),
    last: Instant,
    /// Files and folders created so far (a server could offer endless ones).
    items: u64,
}

impl<'a> Progress<'a> {
    pub fn new(ev: TransferEvent, cancel: Arc<AtomicBool>, emit: &'a (dyn Fn(&TransferEvent) + Send + Sync)) -> Self {
        Progress { ev, cancel, emit, last: Instant::now() - Duration::from_secs(1), items: 0 }
    }
    fn add(&mut self, n: u64) -> Result<()> {
        if self.cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        self.ev.done_bytes += n;
        if self.last.elapsed() >= Duration::from_millis(120) {
            self.last = Instant::now();
            (self.emit)(&self.ev);
        }
        Ok(())
    }
    pub fn finish(mut self, result: &Result<()>) {
        self.ev.finished = true;
        self.ev.error = result.as_ref().err().map(|e| format!("{e:#}"));
        (self.emit)(&self.ev);
    }
}

/// Total size of a remote file or folder (recursive, depth-limited).
fn remote_size<'a>(sftp: &'a SftpSession, path: &'a str) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<u64>> + Send + 'a>> {
    remote_size_at(sftp, path, 0)
}

fn remote_size_at<'a>(sftp: &'a SftpSession, path: &'a str, depth: u32) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<u64>> + Send + 'a>> {
    Box::pin(async move {
        if depth > MAX_DEPTH {
            bail!("folders nested too deeply under {path}");
        }
        let meta = sftp.metadata(path).await?;
        if !meta.is_dir() {
            return Ok(meta.size.unwrap_or(0));
        }
        let mut total = 0u64;
        for e in list(sftp, path).await? {
            if e.is_link && e.is_dir {
                continue; // don't follow folder links (could loop)
            }
            total = total.saturating_add(if e.is_dir { remote_size_at(sftp, &e.path, depth + 1).await? } else { e.size });
        }
        Ok(total)
    })
}

fn local_size(path: &Path, depth: u32) -> Result<u64> {
    if depth > MAX_DEPTH {
        bail!("folders nested too deeply under {}", path.display());
    }
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Ok(0);
    }
    if meta.is_dir() {
        let mut total = 0u64;
        for e in std::fs::read_dir(path)? {
            total = total.saturating_add(local_size(&e?.path(), depth + 1)?);
        }
        Ok(total)
    } else {
        Ok(meta.len())
    }
}

/// Picks "name", "name (1)", "name (2)"… so downloads never overwrite local files.
pub fn unique_local_path(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    (1..)
        .map(|n| dir.join(format!("{stem} ({n}){ext}")))
        .find(|p| !p.exists())
        .unwrap()
}

/// Downloads a remote file or folder into `local_dir`. Returns the local path created.
pub async fn download(sftp: &SftpSession, remote: &str, local_dir: &Path, progress: &mut Progress<'_>) -> Result<PathBuf> {
    let name = safe_local_name(&basename(remote))?;
    let target = unique_local_path(local_dir, &name);
    progress.ev.local_path = target.to_string_lossy().into_owned();
    progress.ev.total_bytes = remote_size(sftp, remote).await.unwrap_or(0);
    download_into(sftp, remote, &target, progress, 0).await?;
    Ok(target)
}

fn download_into<'a>(sftp: &'a SftpSession, remote: &'a str, target: &'a Path, progress: &'a mut Progress<'_>, depth: u32) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
    Box::pin(async move {
        if depth > MAX_DEPTH {
            bail!("folders nested too deeply under {remote}");
        }
        progress.items += 1;
        if progress.items > MAX_DOWNLOAD_ITEMS {
            bail!("stopped after {MAX_DOWNLOAD_ITEMS} files and folders — download smaller parts");
        }
        let meta = if depth == 0 {
            sftp.metadata(remote).await
        } else {
            sftp.symlink_metadata(remote).await
        }
        .with_context(|| format!("cannot open {remote}"))?;
        if meta.is_dir() {
            tokio::fs::create_dir(target).await.with_context(|| format!("cannot create {}", target.display()))?;
            for e in list(sftp, remote).await? {
                if e.is_link && e.is_dir {
                    continue;
                }
                // Names that clash after cleaning, or only differ by case on Windows, get " (1)" etc.
                let child = unique_local_path(target, &safe_local_name(&e.name)?);
                download_into(sftp, &e.path, &child, progress, depth + 1).await?;
            }
            return Ok(());
        }
        let mut src = sftp.open(remote).await.with_context(|| format!("cannot read {remote}"))?;
        // create_new: never overwrite a file that appeared in the meantime.
        let mut dst = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(target)
            .await
            .with_context(|| format!("cannot write {}", target.display()))?;
        let mut buf = vec![0u8; CHUNK];
        let result: Result<()> = async {
            loop {
                let n = src.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                dst.write_all(&buf[..n]).await?;
                progress.add(n as u64)?;
            }
            dst.flush().await?;
            Ok(())
        }
        .await;
        let _ = src.shutdown().await;
        if result.is_err() {
            drop(dst);
            let _ = std::fs::remove_file(target); // don't leave half-written files behind
        } else {
            mark_from_internet(target);
        }
        result
    })
}

/// Uploads a local file or folder into `remote_dir`. Existing remote files are overwritten.
pub async fn upload(sftp: &SftpSession, local: &Path, remote_dir: &str, progress: &mut Progress<'_>) -> Result<String> {
    let name = local
        .file_name()
        .ok_or_else(|| anyhow!("invalid local path"))?
        .to_string_lossy()
        .into_owned();
    let remote = join(remote_dir, &name);
    let local_owned = local.to_path_buf();
    progress.ev.total_bytes = tokio::task::spawn_blocking(move || local_size(&local_owned, 0))
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or(0);
    upload_into(sftp, local, &remote, progress, 0).await?;
    Ok(remote)
}

fn upload_into<'a>(sftp: &'a SftpSession, local: &'a Path, remote: &'a str, progress: &'a mut Progress<'_>, depth: u32) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
    Box::pin(async move {
        if depth > MAX_DEPTH {
            bail!("folders nested too deeply under {}", local.display());
        }
        let meta = tokio::fs::symlink_metadata(local).await.with_context(|| format!("cannot read {}", local.display()))?;
        if meta.file_type().is_symlink() {
            return Ok(());
        }
        if meta.is_dir() {
            if !sftp.try_exists(remote).await.unwrap_or(false) {
                mkdir(sftp, remote).await?;
            }
            let mut rd = tokio::fs::read_dir(local).await?;
            while let Some(e) = rd.next_entry().await? {
                let child = join(remote, &e.file_name().to_string_lossy());
                upload_into(sftp, &e.path(), &child, progress, depth + 1).await?;
            }
            return Ok(());
        }
        let mut src = tokio::fs::File::open(local).await?;
        let mut dst = sftp.create(remote).await.with_context(|| format!("cannot write {remote}"))?;
        let mut buf = vec![0u8; CHUNK];
        let result: Result<()> = async {
            loop {
                let n = src.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                dst.write_all(&buf[..n]).await?;
                progress.add(n as u64)?;
            }
            dst.flush().await?;
            Ok(())
        }
        .await;
        let _ = dst.shutdown().await;
        if result.is_err() {
            let _ = sftp.remove_file(remote).await;
        }
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(join("/", "a"), "/a");
        assert_eq!(join("/home/x", "a"), "/home/x/a");
        assert_eq!(parent("/home/x/"), "/home");
        assert_eq!(parent("/home"), "/");
        assert_eq!(parent("/"), "/");
        assert_eq!(basename("/a/b.txt"), "b.txt");
    }

    #[test]
    fn unsafe_names_rejected() {
        assert_eq!(safe_local_name("desktop.ini").unwrap(), "desktop.ini.txt");
        assert_eq!(safe_local_name("Share.URL").unwrap(), "Share.URL.txt");
        assert_eq!(safe_local_name("notes.txt").unwrap(), "notes.txt");
        assert!(safe_local_name("..").is_err());
        assert!(safe_local_name("a/b").is_err());
        assert!(safe_local_name("a\\b").is_err());
        assert_eq!(safe_local_name("log:1?.txt").unwrap(), "log_1_.txt");
        assert!(safe_local_name("...").is_err());
        assert_eq!(safe_local_name("NUL").unwrap(), "_NUL");
        assert_eq!(safe_local_name("con.txt").unwrap(), "_con.txt");
        assert_eq!(safe_local_name("COM1.log").unwrap(), "_COM1.log");
        assert_eq!(safe_local_name("LPT¹").unwrap(), "_LPT¹");
        assert_eq!(safe_local_name("console.txt").unwrap(), "console.txt");
        assert_eq!(safe_local_name("COM10").unwrap(), "COM10");
        assert_eq!(safe_local_name("invoice\u{202E}txt.exe").unwrap(), "invoicetxt.exe");
        assert_eq!(safe_local_name("a\u{7f}b").unwrap(), "a_b");
    }

    #[test]
    fn perms() {
        assert_eq!(perms_string(Some(0o100755)), "rwxr-xr-x");
        assert_eq!(perms_string(Some(0o640)), "rw-r-----");
    }
}
