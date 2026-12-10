//! SSH key generation, inspection/conversion, and installing a public key on a server.
use anyhow::{anyhow, bail, Context, Result};
use russh::keys::ssh_key::private::{KeypairData, RsaKeypair};
use russh::keys::ssh_key::LineEnding;
use russh::keys::{decode_secret_key, Algorithm, EcdsaCurve, HashAlg, PrivateKey};
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::FileAttributes;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct KeyInfo {
    /// OpenSSH private key (encrypted when a passphrase was given). Empty when only inspecting.
    pub private_openssh: String,
    /// "ssh-ed25519 AAAA… comment" — the line that goes in authorized_keys.
    pub public_openssh: String,
    /// "SHA256:…"
    pub fingerprint: String,
    /// e.g. "ED25519", "RSA 4096", "ECDSA P-256"
    pub algorithm: String,
    pub comment: String,
    pub encrypted: bool,
}

pub const KINDS: &[&str] = &["ed25519", "rsa-3072", "rsa-4096", "ecdsa-p256", "ecdsa-p384"];
const MAX_KEY_BYTES: u64 = 1024 * 1024;

fn describe(key: &PrivateKey) -> String {
    match key.algorithm() {
        Algorithm::Ed25519 => "ED25519".into(),
        Algorithm::Rsa { .. } => match key.key_data() {
            KeypairData::Rsa(rsa) => format!("RSA {}", rsa.public().n().as_positive_bytes().map(|b| b.len() * 8).unwrap_or(0)),
            _ => "RSA".into(),
        },
        Algorithm::Ecdsa { curve } => format!("ECDSA {}", curve.as_str().replace("nistp", "P-")),
        other => other.as_str().to_string(),
    }
}

fn info(key: &PrivateKey, private_openssh: String, encrypted: bool) -> Result<KeyInfo> {
    Ok(KeyInfo {
        private_openssh,
        public_openssh: key.public_key().to_openssh()?,
        fingerprint: key.fingerprint(HashAlg::Sha256).to_string(),
        algorithm: describe(key),
        comment: key.comment().as_str_lossy().to_string(),
        encrypted,
    })
}

/// Generates a new key pair. `kind` is one of [`KINDS`].
pub fn generate(kind: &str, comment: &str, passphrase: Option<&str>) -> Result<KeyInfo> {
    let mut rng = rand::rng();
    let mut key = match kind {
        "ed25519" => PrivateKey::random(&mut rng, Algorithm::Ed25519)?,
        "ecdsa-p256" => PrivateKey::random(&mut rng, Algorithm::Ecdsa { curve: EcdsaCurve::NistP256 })?,
        "ecdsa-p384" => PrivateKey::random(&mut rng, Algorithm::Ecdsa { curve: EcdsaCurve::NistP384 })?,
        "rsa-2048" | "rsa-3072" | "rsa-4096" => {
            let bits: usize = kind[4..].parse()?;
            PrivateKey::new(KeypairData::from(RsaKeypair::random(&mut rng, bits)?), comment)?
        }
        _ => bail!("unknown key type {kind}"),
    };
    key.set_comment(comment);
    export(&key, passphrase)
}

fn export(key: &PrivateKey, passphrase: Option<&str>) -> Result<KeyInfo> {
    let pass = passphrase.filter(|p| !p.is_empty());
    let pem = match pass {
        Some(p) => key.encrypt(&mut rand::rng(), p)?.to_openssh(LineEnding::LF)?,
        None => key.to_openssh(LineEnding::LF)?,
    };
    info(key, pem.to_string(), pass.is_some())
}

/// Opens an existing private key (OpenSSH, PEM or PuTTY .ppk) and re-exports it as OpenSSH,
/// optionally with a new passphrase. Use this to convert MobaXterm/PuTTY keys.
pub fn load(path: &Path, passphrase: Option<&str>, new_passphrase: Option<&str>) -> Result<KeyInfo> {
    let meta = std::fs::metadata(path).with_context(|| format!("cannot read {}", path.display()))?;
    if meta.len() > MAX_KEY_BYTES {
        bail!("{} is too large to be an SSH private key", path.display());
    }
    let text = std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    let key = decode_secret_key(&text, passphrase.filter(|p| !p.is_empty())).map_err(|e| {
        let msg = e.to_string().to_lowercase();
        if msg.contains("encrypted") || msg.contains("decrypt") || msg.contains("passphrase") || msg.contains("mac") || msg.contains("crypto") {
            anyhow!("wrong or missing passphrase")
        } else {
            anyhow!("not a private key file I can read ({e})")
        }
    })?;
    export(&key, new_passphrase)
}

/// True when the key file is protected by a passphrase (so the user must be asked for one).
/// Unreadable or missing files return false; the login attempt then reports the real problem.
pub fn needs_passphrase(path: &Path) -> bool {
    if crate::grants::is_network_path(&path.to_string_lossy()) {
        return false;
    }
    if std::fs::metadata(path).map(|m| m.len() > MAX_KEY_BYTES).unwrap_or(true) {
        return false;
    }
    let Ok(text) = std::fs::read_to_string(path) else { return false };
    if decode_secret_key(&text, None).is_ok() {
        return false;
    }
    let t = text.trim_start();
    if t.starts_with("PuTTY-User-Key-File-") {
        return text.lines().any(|l| l.starts_with("Encryption:") && !l.contains("none"));
    }
    if t.contains("ENCRYPTED") || t.contains("Proc-Type: 4,ENCRYPTED") {
        return true;
    }
    // OpenSSH format: encrypted keys fail to decode without a passphrase but decode with any
    // passphrase attempt failing differently; check the cipher name in the header.
    if t.starts_with("-----BEGIN OPENSSH PRIVATE KEY-----") {
        if let Ok(key) = russh::keys::ssh_key::PrivateKey::from_openssh(t) {
            return key.is_encrypted();
        }
    }
    false
}

/// Writes the private key and `<path>.pub`. Refuses to overwrite unless asked.
pub fn save(info: &KeyInfo, path: &Path, overwrite: bool) -> Result<()> {
    let pub_path = public_path(path);
    if !overwrite && (path.exists() || pub_path.exists()) {
        bail!("{} already exists", if path.exists() { path.display() } else { pub_path.display() });
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Create the file empty, lock it down to this user, and only then write the secret into it.
    std::fs::write(path, b"").with_context(|| format!("cannot write {}", path.display()))?;
    if let Err(e) = restrict_permissions(path) {
        let _ = std::fs::remove_file(path);
        return Err(e.context("couldn't make the key file private to your account, so it wasn't saved"));
    }
    std::fs::write(path, info.private_openssh.as_bytes()).with_context(|| format!("cannot write {}", path.display()))?;
    std::fs::write(&pub_path, format!("{}\n", info.public_openssh)).with_context(|| format!("cannot write {}", pub_path.display()))?;
    Ok(())
}

pub fn public_path(path: &Path) -> std::path::PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(".pub");
    p.into()
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

/// Windows OpenSSH refuses keys other users can read; limit the file to the current user.
#[cfg(windows)]
fn restrict_permissions(path: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let system_root = std::env::var("SystemRoot")
        .ok()
        .filter(|r| Path::new(r).is_absolute())
        .unwrap_or_else(|| r"C:\Windows".into());
    let run = |exe: &str, args: &[&std::ffi::OsStr]| -> Result<String> {
        let out = std::process::Command::new(format!(r"{system_root}\System32\{exe}")).args(args).creation_flags(CREATE_NO_WINDOW).output()?;
        if !out.status.success() {
            bail!("{exe} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    };
    // The account's SID works for local, domain and Microsoft/Entra accounts alike.
    let who = run("whoami.exe", &["/user".as_ref(), "/fo".as_ref(), "csv".as_ref(), "/nh".as_ref()])?;
    let sid = who.trim().rsplit(',').next().unwrap_or("").trim_matches('"').to_string();
    if !sid.starts_with("S-1-") {
        bail!("couldn't find your Windows account id");
    }
    let grant = format!("*{sid}:F");
    run("icacls.exe", &[path.as_os_str(), "/inheritance:r".as_ref(), "/grant:r".as_ref(), grant.as_ref()])?;
    Ok(())
}

/// "type base64" — what identifies a key in authorized_keys, ignoring options and comment.
fn key_id(line: &str) -> Option<String> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    let i = parts.iter().position(|p| p.starts_with("ssh-") || p.starts_with("ecdsa-") || p.starts_with("sk-"))?;
    Some(format!("{} {}", parts[i], parts.get(i + 1)?))
}

/// Appends `public_line` to ~/.ssh/authorized_keys on the server (creating it with safe permissions).
/// Returns a short description of what happened.
pub async fn install_public_key(sftp: &SftpSession, public_line: &str) -> Result<String> {
    let public_line = public_line.trim();
    if public_line.contains(['\r', '\n']) {
        bail!("SSH public key must be a single line");
    }
    russh::keys::PublicKey::from_openssh(public_line)
        .map_err(|_| anyhow!("that doesn't look like an SSH public key"))?;
    let id = key_id(public_line).ok_or_else(|| anyhow!("that doesn't look like an SSH public key"))?;
    let home = sftp.canonicalize(".").await?;
    let dir = crate::sftp::join(&home, ".ssh");
    let file = crate::sftp::join(&dir, "authorized_keys");

    if !sftp.try_exists(dir.as_str()).await.unwrap_or(false) {
        sftp.create_dir(dir.as_str()).await.with_context(|| format!("cannot create {dir}"))?;
    }
    let _ = sftp.set_metadata(dir.as_str(), FileAttributes { permissions: Some(0o700), ..FileAttributes::empty() }).await;

    let existing = if sftp.try_exists(file.as_str()).await.unwrap_or(false) {
        let meta = sftp.metadata(file.as_str()).await.with_context(|| format!("cannot read {file}"))?;
        if meta.size.unwrap_or(0) > 1024 * 1024 {
            bail!("{file} is unexpectedly large (over 1 MB) — not changing it");
        }
        // Read at most 1 MB + 1 byte, whatever size the server claimed.
        let mut f = sftp.open(file.as_str()).await.with_context(|| format!("cannot read {file}"))?;
        let mut bytes = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut tokio::io::AsyncReadExt::take(&mut f, 1024 * 1024 + 1), &mut bytes).await.with_context(|| format!("cannot read {file}"))?;
        if bytes.len() > 1024 * 1024 {
            bail!("{file} is unexpectedly large (over 1 MB) — not changing it");
        }
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        String::new()
    };
    if existing.lines().any(|l| key_id(l).as_deref() == Some(id.as_str())) {
        return Ok(format!("already in {file}"));
    }
    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(public_line);
    updated.push('\n');
    sftp.write(file.as_str(), updated.as_bytes()).await.with_context(|| format!("cannot write {file}"))?;
    let _ = sftp.set_metadata(file.as_str(), FileAttributes { permissions: Some(0o600), ..FileAttributes::empty() }).await;
    Ok(format!("added to {file}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generate_all_kinds_and_reload() {
        let dir = std::env::temp_dir().join(format!("hubterm-keys-{}", uuid::Uuid::new_v4()));
        for kind in ["ed25519", "ecdsa-p256", "rsa-2048"] {
            let k = generate(kind, "me@pc", Some("pw")).unwrap();
            assert!(k.encrypted);
            assert!(k.private_openssh.starts_with("-----BEGIN OPENSSH PRIVATE KEY-----"));
            assert!(k.public_openssh.ends_with(" me@pc"), "{}", k.public_openssh);
            assert!(k.fingerprint.starts_with("SHA256:"));
            let path = dir.join(format!("id_{kind}"));
            save(&k, &path, false).unwrap();
            assert!(save(&k, &path, false).is_err(), "no silent overwrite");
            assert!(public_path(&path).exists());
            // wrong passphrase is reported as such
            let err = load(&path, Some("nope"), None).unwrap_err().to_string();
            assert!(err.contains("passphrase"), "{kind}: {err}");
            // right passphrase gives the same key; re-export without passphrase
            let again = load(&path, Some("pw"), None).unwrap();
            assert_eq!(again.fingerprint, k.fingerprint);
            assert!(!again.encrypted);
            // and the result can be used by the SSH login code
            decode_secret_key(&again.private_openssh, None).unwrap();
        }
        assert!(needs_passphrase(&dir.join("id_ed25519")));
        let plain = generate("ed25519", "x", None).unwrap();
        save(&plain, &dir.join("plain"), false).unwrap();
        assert!(!needs_passphrase(&dir.join("plain")));
        assert!(!needs_passphrase(&dir.join("missing")));
        let fx = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        assert!(needs_passphrase(&fx.join("id_ed25519_enc.ppk")));
        assert!(!needs_passphrase(&fx.join("id_ed25519.ppk")));
        assert_eq!(generate("ed25519", "x", None).unwrap().algorithm, "ED25519");
        assert_eq!(generate("rsa-2048", "x", None).unwrap().algorithm, "RSA 2048");
        assert_eq!(generate("ecdsa-p256", "x", None).unwrap().algorithm, "ECDSA P-256");
    }

    #[test]
    fn authorized_keys_matching() {
        assert_eq!(key_id("ssh-ed25519 AAAA me").as_deref(), Some("ssh-ed25519 AAAA"));
        assert_eq!(key_id("from=\"10.0.0.1\" ssh-rsa BBBB other").as_deref(), Some("ssh-rsa BBBB"));
        assert_eq!(key_id("# comment"), None);
    }
}
