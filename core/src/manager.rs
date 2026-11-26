use crate::sftp::{self, Progress, RemoteEntry, TransferEvent};
use crate::shells::{self, ShellInfo};
use crate::store::{AuthMethod, HostKeyCheck, KnownHosts, Library, SessionConfig, SessionKind};
use anyhow::{anyhow, bail, Context, Result};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use russh::client::{self, Handle};
use russh::keys::{load_secret_key, HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::ChannelMsg;
use russh_sftp::client::SftpSession;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

/// Receives terminal output. Implemented by the UI layer.
pub trait Sink: Send + Sync + 'static {
    fn data(&self, id: &str, bytes: &[u8]);
    fn closed(&self, id: &str, reason: Option<String>);
    /// An SSH session finished logging in and its shell is running.
    fn ready(&self, _id: &str) {}
    /// Progress of an SFTP upload or download.
    fn transfer(&self, _ev: &TransferEvent) {}
}

enum Cmd {
    Input(Vec<u8>),
    Resize(u16, u16),
    Close,
}

struct LocalEntry {
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn Child + Send + Sync>,
}

/// State of a live SSH session that other features (SFTP) can borrow.
#[derive(Default)]
struct SshShared {
    handle: Mutex<Option<Arc<Connected>>>,
    sftp: tokio::sync::Mutex<Option<Arc<SftpSession>>>,
}

enum Entry {
    Local(LocalEntry),
    Ssh(UnboundedSender<Cmd>, Arc<SshShared>),
}

pub struct Manager {
    sink: Arc<dyn Sink>,
    sessions: Mutex<HashMap<String, Entry>>,
    known_hosts: Arc<KnownHosts>,
    transfers: Mutex<HashMap<String, Arc<AtomicBool>>>,
}

impl Manager {
    pub fn new(sink: Arc<dyn Sink>, known_hosts: Arc<KnownHosts>) -> Arc<Self> {
        Arc::new(Manager {
            sink,
            sessions: Mutex::new(HashMap::new()),
            known_hosts,
            transfers: Mutex::new(HashMap::new()),
        })
    }

    pub fn known_hosts(&self) -> &Arc<KnownHosts> {
        &self.known_hosts
    }

    pub fn list_shells(&self) -> Vec<ShellInfo> {
        shells::detect()
    }

    // ---------------------------------------------------------------- local

    pub fn open_local(&self, shell_id: Option<&str>, cols: u16, rows: u16) -> Result<String> {
        let all = shells::detect();
        let shell = shell_id
            .and_then(|id| all.iter().find(|s| s.id == id))
            .or_else(|| all.first())
            .ok_or_else(|| anyhow!("no local shell found"))?;

        let pair = native_pty_system().openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })?;
        let mut cmd = CommandBuilder::new(&shell.program);
        cmd.args(&shell.args);
        cmd.env("TERM", "xterm-256color");
        if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
            cmd.cwd(home);
        }
        let child = pair.slave.spawn_command(cmd).context("failed to start shell")?;
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader()?;
        let writer = pair.master.take_writer()?;
        let id = uuid::Uuid::new_v4().to_string();

        let sink = self.sink.clone();
        let rid = id.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => sink.data(&rid, &buf[..n]),
                }
            }
            sink.closed(&rid, None);
        });

        self.sessions
            .lock()
            .unwrap()
            .insert(id.clone(), Entry::Local(LocalEntry { master: pair.master, writer, child }));
        Ok(id)
    }

    // ------------------------------------------------------------------ ssh

    /// Opens an SSH shell session. Returns immediately with the session id; connection progress
    /// and errors are written into the terminal so the tab can show them.
    /// `secrets` maps saved-session id -> password or key passphrase (for the target and any jump hosts).
    pub fn open_ssh(
        self: &Arc<Self>,
        library: Library,
        session_id: &str,
        secrets: HashMap<String, String>,
        cols: u16,
        rows: u16,
    ) -> Result<String> {
        let cfg = library.find(session_id).ok_or_else(|| anyhow!("unknown session"))?.clone();
        if cfg.kind != SessionKind::Ssh {
            bail!("not an SSH session");
        }
        let id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = unbounded_channel();
        let shared = Arc::new(SshShared::default());
        self.sessions.lock().unwrap().insert(id.clone(), Entry::Ssh(tx, shared.clone()));

        let this = self.clone();
        let sid = id.clone();
        tokio::spawn(async move {
            let result = this.run_ssh(&sid, library, cfg, secrets, cols, rows, rx, &shared).await;
            *shared.handle.lock().unwrap() = None;
            if let Some(sftp) = shared.sftp.lock().await.take() {
                let _ = sftp.close().await;
            }
            let reason = match result {
                Ok(()) => None,
                Err(e) => {
                    this.say(&sid, &format!("\x1b[31m✗ {e:#}\x1b[0m"));
                    Some(format!("{e:#}"))
                }
            };
            this.sessions.lock().unwrap().remove(&sid);
            this.sink.closed(&sid, reason);
        });
        Ok(id)
    }

    fn say(&self, id: &str, line: &str) {
        self.sink.data(id, format!("{line}\r\n").as_bytes());
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_ssh(
        &self,
        id: &str,
        library: Library,
        cfg: SessionConfig,
        secrets: HashMap<String, String>,
        cols: u16,
        rows: u16,
        mut rx: tokio::sync::mpsc::UnboundedReceiver<Cmd>,
        shared: &SshShared,
    ) -> Result<()> {
        self.say(id, &format!("\x1b[90mConnecting to {}@{}:{} …\x1b[0m", cfg.username, cfg.host, cfg.port));
        let mut notes = Vec::new();
        let handle = Arc::new(connect_chain(&library, &cfg, &secrets, &self.known_hosts, &mut notes, 0).await?);
        for n in &notes {
            self.say(id, &format!("\x1b[33m{n}\x1b[0m"));
        }

        let mut channel = handle.channel_open_session().await?;
        channel.request_pty(true, "xterm-256color", cols as u32, rows as u32, 0, 0, &[]).await?;
        channel.request_shell(true).await?;

        for line in session_card(&library, &cfg) {
            self.say(id, &line);
        }
        *shared.handle.lock().unwrap() = Some(handle.clone());
        self.sink.ready(id);
        if let Some(cmd) = cfg.startup_command.as_deref().filter(|c| !c.trim().is_empty()) {
            channel.data(format!("{cmd}\n").as_bytes()).await?;
        }

        loop {
            tokio::select! {
                cmd = rx.recv() => match cmd {
                    Some(Cmd::Input(bytes)) => channel.data(&bytes[..]).await?,
                    Some(Cmd::Resize(c, r)) => channel.window_change(c as u32, r as u32, 0, 0).await?,
                    Some(Cmd::Close) | None => break,
                },
                msg = channel.wait() => match msg {
                    Some(ChannelMsg::Data { data }) => self.sink.data(id, &data),
                    Some(ChannelMsg::ExtendedData { data, .. }) => self.sink.data(id, &data),
                    Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => break,
                    _ => {}
                },
            }
        }
        let _ = channel.close().await;
        let _ = handle.disconnect(russh::Disconnect::ByApplication, "", "en").await;
        self.say(id, "\x1b[90m[connection closed]\x1b[0m");
        Ok(())
    }

    // --------------------------------------------------------------- common

    pub fn write(&self, id: &str, data: &[u8]) -> Result<()> {
        let mut map = self.sessions.lock().unwrap();
        match map.get_mut(id) {
            Some(Entry::Local(l)) => {
                l.writer.write_all(data)?;
                l.writer.flush()?;
            }
            Some(Entry::Ssh(tx, _)) => {
                let _ = tx.send(Cmd::Input(data.to_vec()));
            }
            None => {}
        }
        Ok(())
    }

    pub fn resize(&self, id: &str, cols: u16, rows: u16) -> Result<()> {
        let mut map = self.sessions.lock().unwrap();
        match map.get_mut(id) {
            Some(Entry::Local(l)) => {
                l.master.resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })?;
            }
            Some(Entry::Ssh(tx, _)) => {
                let _ = tx.send(Cmd::Resize(cols, rows));
            }
            None => {}
        }
        Ok(())
    }

    pub fn close(&self, id: &str) {
        let entry = self.sessions.lock().unwrap().remove(id);
        match entry {
            Some(Entry::Local(mut l)) => {
                let _ = l.child.kill();
            }
            Some(Entry::Ssh(tx, _)) => {
                let _ = tx.send(Cmd::Close);
            }
            None => {}
        }
    }

    // ----------------------------------------------------------------- sftp

    /// Returns the SFTP session for an SSH terminal, opening it on first use.
    async fn sftp(&self, id: &str) -> Result<Arc<SftpSession>> {
        let shared = match self.sessions.lock().unwrap().get(id) {
            Some(Entry::Ssh(_, shared)) => shared.clone(),
            _ => bail!("not an open SSH session"),
        };
        let mut slot = shared.sftp.lock().await;
        if let Some(s) = slot.as_ref() {
            return Ok(s.clone());
        }
        let handle = shared.handle.lock().unwrap().clone().ok_or_else(|| anyhow!("still connecting"))?;
        let channel = handle.channel_open_session().await?;
        channel.request_subsystem(true, "sftp").await?;
        let session = SftpSession::new(channel.into_stream())
            .await
            .map_err(|e| anyhow!("SFTP is not available on this server ({e})"))?;
        let session = Arc::new(session);
        *slot = Some(session.clone());
        Ok(session)
    }

    pub async fn sftp_home(&self, id: &str) -> Result<String> {
        sftp::home(&*self.sftp(id).await?).await
    }
    pub async fn sftp_list(&self, id: &str, dir: &str) -> Result<Vec<RemoteEntry>> {
        sftp::list(&*self.sftp(id).await?, dir).await
    }
    pub async fn sftp_read(&self, id: &str, path: &str) -> Result<String> {
        sftp::read_for_edit(&*self.sftp(id).await?, path).await
    }
    pub async fn sftp_write(&self, id: &str, path: &str, data: &[u8]) -> Result<()> {
        sftp::write(&*self.sftp(id).await?, path, data).await
    }
    pub async fn sftp_mkdir(&self, id: &str, path: &str) -> Result<()> {
        sftp::mkdir(&*self.sftp(id).await?, path).await
    }
    pub async fn sftp_rename(&self, id: &str, from: &str, to: &str) -> Result<()> {
        sftp::rename(&*self.sftp(id).await?, from, to).await
    }
    pub async fn sftp_remove(&self, id: &str, path: &str) -> Result<()> {
        sftp::remove(&*self.sftp(id).await?, path).await
    }

    fn new_transfer(&self) -> (String, Arc<AtomicBool>) {
        let tid = uuid::Uuid::new_v4().to_string();
        let flag = Arc::new(AtomicBool::new(false));
        self.transfers.lock().unwrap().insert(tid.clone(), flag.clone());
        (tid, flag)
    }

    pub fn cancel_transfer(&self, transfer_id: &str) {
        if let Some(flag) = self.transfers.lock().unwrap().get(transfer_id) {
            flag.store(true, Ordering::Relaxed);
        }
    }

    /// Starts downloading each remote path into `local_dir`, one after another.
    /// Returns transfer ids at once; progress arrives through `Sink::transfer`.
    pub async fn sftp_download(self: &Arc<Self>, id: &str, remote_paths: Vec<String>, local_dir: PathBuf) -> Result<Vec<String>> {
        let session = self.sftp(id).await?;
        let jobs: Vec<_> = remote_paths.into_iter().map(|p| (self.new_transfer(), p)).collect();
        let ids = jobs.iter().map(|((t, _), _)| t.clone()).collect();
        let this = self.clone();
        tokio::spawn(async move {
            let sink = this.sink.clone();
            let emit = move |ev: &TransferEvent| sink.transfer(ev);
            for ((tid, cancel), remote) in jobs {
                let ev = TransferEvent {
                    transfer_id: tid.clone(),
                    direction: "download",
                    name: remote.trim_end_matches('/').rsplit('/').next().unwrap_or("").into(),
                    local_path: local_dir.to_string_lossy().into_owned(),
                    done_bytes: 0,
                    total_bytes: 0,
                    finished: false,
                    error: None,
                };
                let mut progress = Progress::new(ev, cancel, &emit);
                let result = sftp::download(&session, &remote, &local_dir, &mut progress).await.map(|_| ());
                progress.finish(&result);
                this.transfers.lock().unwrap().remove(&tid);
            }
        });
        Ok(ids)
    }

    /// Starts uploading each local file or folder into `remote_dir`, one after another.
    pub async fn sftp_upload(self: &Arc<Self>, id: &str, local_paths: Vec<PathBuf>, remote_dir: String) -> Result<Vec<String>> {
        let session = self.sftp(id).await?;
        let jobs: Vec<_> = local_paths.into_iter().map(|p| (self.new_transfer(), p)).collect();
        let ids = jobs.iter().map(|((t, _), _)| t.clone()).collect();
        let this = self.clone();
        tokio::spawn(async move {
            let sink = this.sink.clone();
            let emit = move |ev: &TransferEvent| sink.transfer(ev);
            for ((tid, cancel), local) in jobs {
                let ev = TransferEvent {
                    transfer_id: tid.clone(),
                    direction: "upload",
                    name: local.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                    local_path: local.to_string_lossy().into_owned(),
                    done_bytes: 0,
                    total_bytes: 0,
                    finished: false,
                    error: None,
                };
                let mut progress = Progress::new(ev, cancel, &emit);
                let result = sftp::upload(&session, &local, &remote_dir, &mut progress).await.map(|_| ());
                progress.finish(&result);
                this.transfers.lock().unwrap().remove(&tid);
            }
        });
        Ok(ids)
    }
}

fn session_card(library: &Library, cfg: &SessionConfig) -> Vec<String> {
    let jump = cfg
        .jump_host_id
        .as_deref()
        .and_then(|j| library.find(j))
        .map(|j| j.name.clone())
        .unwrap_or_else(|| "none".into());
    let rows = [
        ("Host".to_string(), format!("{}@{}:{}", cfg.username, cfg.host, cfg.port)),
        ("Auth".to_string(), match cfg.auth { AuthMethod::Password => "password".into(), AuthMethod::Key => "public key".into() }),
        ("Jump host".to_string(), jump),
        ("SFTP browser".to_string(), "enabled (left sidebar)".to_string()),
        ("X11-forwarding".to_string(), "off".to_string()),
    ];
    let width = rows.iter().map(|(k, v)| k.chars().count() + v.chars().count() + 4).max().unwrap_or(30).max(38);
    let mut out = vec![format!("\x1b[36m┌{}┐\x1b[0m", "─".repeat(width))];
    out.push(format!("\x1b[36m│\x1b[0m \x1b[1m{:<w$}\x1b[36m│\x1b[0m", "SSH session", w = width - 1));
    for (k, v) in rows {
        let text = format!("• {k}: {v}");
        let pad = (width - 1).saturating_sub(text.chars().count());
        out.push(format!("\x1b[36m│\x1b[0m {text}{}\x1b[36m│\x1b[0m", " ".repeat(pad)));
    }
    out.push(format!("\x1b[36m└{}┘\x1b[0m", "─".repeat(width)));
    out
}

// ------------------------------------------------------------------ handler

struct ClientHandler {
    host: String,
    port: u16,
    known_hosts: Arc<KnownHosts>,
    /// Filled in during the handshake so the caller can show it to the person.
    note: Arc<Mutex<Option<String>>>,
}

impl client::Handler for ClientHandler {
    type Error = anyhow::Error;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        let fp = key.public_key().fingerprint(HashAlg::Sha256).to_string();
        match self.known_hosts.check_and_remember(&self.host, self.port, &fp) {
            HostKeyCheck::Known => Ok(true),
            HostKeyCheck::New => {
                *self.note.lock().unwrap() =
                    Some(format!("New host {}:{} — remembered key {fp}", self.host, self.port));
                Ok(true)
            }
            HostKeyCheck::Changed { expected } => bail!(
                "HOST KEY CHANGED for {}:{}\n  expected {expected}\n  got      {fp}\nPossible man-in-the-middle attack. Remove the saved host key if the change is expected.",
                self.host,
                self.port
            ),
        }
    }
}

type Connected = Handle<ClientHandler>;

async fn authenticate(handle: &mut Connected, cfg: &SessionConfig, secret: Option<&str>) -> Result<()> {
    match cfg.auth {
        AuthMethod::Password => {
            let pw = secret.ok_or_else(|| anyhow!("password required"))?;
            let res = handle.authenticate_password(cfg.username.clone(), pw.to_string()).await?;
            if res.success() {
                return Ok(());
            }
            // Many servers only offer keyboard-interactive; answer every prompt with the password.
            let mut step = handle
                .authenticate_keyboard_interactive_start(cfg.username.clone(), None::<String>)
                .await?;
            for _ in 0..4 {
                match step {
                    client::KeyboardInteractiveAuthResponse::Success => return Ok(()),
                    client::KeyboardInteractiveAuthResponse::Failure { .. } => break,
                    client::KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
                        let answers = prompts.iter().map(|_| pw.to_string()).collect();
                        step = handle.authenticate_keyboard_interactive_respond(answers).await?;
                    }
                }
            }
            bail!("authentication failed for {}", cfg.username)
        }
        AuthMethod::Key => {
            let path = cfg.key_path.as_deref().ok_or_else(|| anyhow!("no key file configured"))?;
            let key = load_secret_key(path, secret.filter(|s| !s.is_empty()))
                .with_context(|| format!("could not load key {path}"))?;
            let hash = handle.best_supported_rsa_hash().await?.flatten();
            let res = handle
                .authenticate_publickey(cfg.username.clone(), PrivateKeyWithHashAlg::new(Arc::new(key), hash))
                .await?;
            if res.success() {
                Ok(())
            } else {
                bail!("public key rejected by server")
            }
        }
    }
}

fn ssh_config() -> Arc<client::Config> {
    Arc::new(client::Config {
        nodelay: true,
        keepalive_interval: Some(std::time::Duration::from_secs(30)),
        ..Default::default()
    })
}

/// Connects to `cfg`, hopping through `jump_host_id` first when configured (recursively).
fn connect_chain<'a>(
    library: &'a Library,
    cfg: &'a SessionConfig,
    secrets: &'a HashMap<String, String>,
    known_hosts: &'a Arc<KnownHosts>,
    notes: &'a mut Vec<String>,
    depth: u8,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Connected>> + Send + 'a>> {
    Box::pin(async move {
        if depth > 4 {
            bail!("jump host chain too deep");
        }
        let note = Arc::new(Mutex::new(None));
        let handler = ClientHandler {
            host: cfg.host.clone(),
            port: cfg.port,
            known_hosts: known_hosts.clone(),
            note: note.clone(),
        };
        let mut handle = match cfg.jump_host_id.as_deref().filter(|j| !j.is_empty()) {
            Some(jump_id) => {
                let jump = library.find(jump_id).ok_or_else(|| anyhow!("jump host no longer exists"))?;
                let jump_handle = connect_chain(library, jump, secrets, known_hosts, notes, depth + 1).await?;
                let channel = jump_handle
                    .channel_open_direct_tcpip(cfg.host.clone(), cfg.port as u32, "127.0.0.1", 0)
                    .await
                    .with_context(|| format!("jump host {} could not reach {}:{}", jump.name, cfg.host, cfg.port))?;
                // Keep the jump connection alive for as long as the tunnelled session lives.
                tokio::spawn(async move {
                    let _keep = jump_handle;
                    std::future::pending::<()>().await;
                });
                client::connect_stream(ssh_config(), channel.into_stream(), handler).await?
            }
            None => client::connect(ssh_config(), (cfg.host.as_str(), cfg.port), handler).await?,
        };
        if let Some(n) = note.lock().unwrap().take() {
            notes.push(n);
        }
        authenticate(&mut handle, cfg, secrets.get(&cfg.id).map(|s| s.as_str())).await?;
        Ok(handle)
    })
}
