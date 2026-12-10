use crate::sftp::{self, Progress, RemoteEntry, TransferEvent};
use crate::shells::{self, ShellInfo};
use crate::tunnels::{self, RemoteForwards, TunnelConfig, TunnelKind, TunnelStats, TunnelStatus};
use crate::store::{AuthMethod, HostKeyCheck, KnownHosts, Library, SessionConfig, SessionKind};
use anyhow::{anyhow, bail, Context, Result};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use russh::client::{self, Handle};
use russh::keys::{load_secret_key, Algorithm, HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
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
    /// State or traffic of a port-forwarding tunnel changed.
    fn tunnel(&self, _st: &TunnelStatus) {}
    /// Asks the person whether to trust a server's key. Return true if a prompt was shown; the answer
    /// then arrives through [`Manager::answer_host_key`]. Without a UI (the default), a new host is
    /// trusted on first use and a changed key is refused.
    fn host_key_prompt(&self, _p: &HostKeyPrompt) -> bool {
        false
    }
}

#[derive(serde::Serialize, Clone, Debug)]
pub struct HostKeyPrompt {
    pub id: String,
    pub host: String,
    pub port: u16,
    /// "SHA256:…"
    pub fingerprint: String,
    /// e.g. "ssh-ed25519"
    pub algorithm: String,
    /// Some(old fingerprint) when the server's key differs from the one saved earlier.
    pub expected: Option<String>,
}

/// Host-key decisions: saved keys plus the people-facing prompt for new/changed ones.
pub struct HostKeyGate {
    known_hosts: Arc<KnownHosts>,
    sink: Arc<dyn Sink>,
    pending: Mutex<HashMap<String, tokio::sync::oneshot::Sender<bool>>>,
}

impl HostKeyGate {
    /// How long a connection waits for the person to answer.
    const PROMPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

    async fn verify(&self, host: &str, port: u16, key: &russh::keys::PublicKey) -> Result<Option<String>> {
        let fp = key.fingerprint(HashAlg::Sha256).to_string();
        let expected = match self.known_hosts.check(host, port, &fp) {
            HostKeyCheck::Known => return Ok(None),
            HostKeyCheck::New => None,
            HostKeyCheck::Changed { expected } => Some(expected),
        };
        let id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).insert(id.clone(), tx);
        struct PendingGuard<'a> {
            pending: &'a Mutex<HashMap<String, tokio::sync::oneshot::Sender<bool>>>,
            id: String,
        }
        impl Drop for PendingGuard<'_> {
            fn drop(&mut self) {
                self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.id);
            }
        }
        let _guard = PendingGuard { pending: &self.pending, id: id.clone() };
        let prompt = HostKeyPrompt {
            id: id.clone(),
            host: host.to_string(),
            port,
            fingerprint: fp.clone(),
            algorithm: key.algorithm().as_str().to_string(),
            expected: expected.clone(),
        };
        if !self.sink.host_key_prompt(&prompt) {
            return match expected {
                None => {
                    self.known_hosts.remember(host, port, &fp);
                    Ok(Some(format!("New host {host}:{port} — remembered key {fp}")))
                }
                Some(expected) => bail!(
                    "HOST KEY CHANGED for {host}:{port}\n  expected {expected}\n  got      {fp}\nPossible man-in-the-middle attack. Remove the saved host key if the change is expected."
                ),
            };
        }
        let answer = tokio::time::timeout(Self::PROMPT_TIMEOUT, rx).await;
        match answer {
            Ok(Ok(true)) => {
                self.known_hosts.remember(host, port, &fp);
                Ok(Some(match expected {
                    None => format!("Trusted new host key for {host}:{port} ({fp})"),
                    Some(_) => format!("Replaced the saved host key for {host}:{port} with {fp}"),
                }))
            }
            Ok(_) => bail!("you didn't trust the host key for {host}:{port}, so HubTerm didn't connect"),
            Err(_) => bail!("no answer about the host key for {host}:{port} — connection cancelled"),
        }
    }
}

/// Most simultaneous connections one tunnel accepts.
const MAX_TUNNEL_CONNECTIONS: u64 = 256;

/// Dropping this guard shuts down a private ephemeral tunnel (used for jumped RDP windows).
pub struct TunnelGuard(#[allow(dead_code)] tokio::sync::oneshot::Sender<()>);

struct RunningTunnel {
    stop: Arc<tokio::sync::Notify>,
    last: Arc<Mutex<TunnelStatus>>,
}

enum TunnelEnd {
    Stopped,
    Lost(String),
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
    gate: Arc<HostKeyGate>,
    transfers: Mutex<HashMap<String, Arc<AtomicBool>>>,
    tunnels: Mutex<HashMap<String, RunningTunnel>>,
}

impl Manager {
    pub fn new(sink: Arc<dyn Sink>, known_hosts: Arc<KnownHosts>) -> Arc<Self> {
        let gate = Arc::new(HostKeyGate { known_hosts: known_hosts.clone(), sink: sink.clone(), pending: Mutex::new(HashMap::new()) });
        Arc::new(Manager {
            sink,
            sessions: Mutex::new(HashMap::new()),
            known_hosts,
            gate,
            transfers: Mutex::new(HashMap::new()),
            tunnels: Mutex::new(HashMap::new()),
        })
    }

    pub fn known_hosts(&self) -> &Arc<KnownHosts> {
        &self.known_hosts
    }

    /// The person's answer to a [`HostKeyPrompt`].
    pub fn answer_host_key(&self, prompt_id: &str, trust: bool) {
        if let Some(tx) = self.gate.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(prompt_id) {
            let _ = tx.send(trust);
        }
    }

    pub fn list_shells(&self) -> Vec<ShellInfo> {
        shells::detect()
    }

    // ---------------------------------------------------------------- local

    pub fn open_local(self: &Arc<Self>, shell_id: Option<&str>, cols: u16, rows: u16) -> Result<String> {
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

        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.clone(), Entry::Local(LocalEntry { master: pair.master, writer, child }));

        let this = self.clone();
        let rid = id.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => this.sink.data(&rid, &buf[..n]),
                }
            }
            if let Some(Entry::Local(mut l)) = this.sessions.lock().unwrap_or_else(|e| e.into_inner()).remove(&rid) {
                let _ = l.child.try_wait();
            }
            this.sink.closed(&rid, None);
        });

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
        self.sessions.lock().unwrap_or_else(|e| e.into_inner()).insert(id.clone(), Entry::Ssh(tx, shared.clone()));

        let this = self.clone();
        let sid = id.clone();
        tokio::spawn(async move {
            let result = this.run_ssh(&sid, library, cfg, secrets, cols, rows, rx, &shared).await;
            *shared.handle.lock().unwrap_or_else(|e| e.into_inner()) = None;
            if let Some(sftp) = shared.sftp.lock().await.take() {
                let _ = sftp.close().await;
            }
            let reason = match result {
                Ok(()) => None,
                Err(e) => {
                    let clean = strip_ctrl(&format!("{e:#}"));
                    this.say(&sid, &format!("\x1b[31m✗ {clean}\x1b[0m"));
                    Some(format!("{e:#}"))
                }
            };
            this.sessions.lock().unwrap_or_else(|e| e.into_inner()).remove(&sid);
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
        self.say(id, &format!("\x1b[90mConnecting to {}@{}:{} …\x1b[0m", strip_ctrl(&cfg.username), strip_ctrl(&cfg.host), cfg.port));
        let mut notes = Vec::new();
        let handle = {
            let mut cancelled = false;
            let connected = tokio::select! {
                _ = async {
                    while let Some(cmd) = rx.recv().await {
                        if matches!(cmd, Cmd::Close) {
                            break;
                        }
                    }
                } => {
                    cancelled = true;
                    None
                }
                res = connect_chain(&library, &cfg, &secrets, &self.gate, &mut notes, 0, None) => Some(res?),
            };
            if cancelled {
                return Ok(());
            }
            Arc::new(connected.unwrap())
        };
        for n in &notes {
            self.say(id, &format!("\x1b[33m{}\x1b[0m", strip_ctrl(n)));
        }

        let mut channel = handle.channel_open_session().await?;
        channel.request_pty(true, "xterm-256color", cols as u32, rows as u32, 0, 0, &[]).await?;
        channel.request_shell(true).await?;

        for line in session_card(&library, &cfg) {
            self.say(id, &line);
        }
        *shared.handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle.clone());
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
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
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
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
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
        let entry = self.sessions.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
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
        let shared = match self.sessions.lock().unwrap_or_else(|e| e.into_inner()).get(id) {
            Some(Entry::Ssh(_, shared)) => shared.clone(),
            _ => bail!("not an open SSH session"),
        };
        let mut slot = shared.sftp.lock().await;
        if let Some(s) = slot.as_ref() {
            return Ok(s.clone());
        }
        let handle = shared.handle.lock().unwrap_or_else(|e| e.into_inner()).clone().ok_or_else(|| anyhow!("still connecting"))?;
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
    /// Adds a public key to ~/.ssh/authorized_keys on the server behind an open SSH tab.
    pub async fn install_public_key(&self, id: &str, public_line: &str) -> Result<String> {
        crate::keys::install_public_key(&*self.sftp(id).await?, public_line).await
    }
    pub async fn sftp_remove(&self, id: &str, path: &str) -> Result<()> {
        sftp::remove(&*self.sftp(id).await?, path).await
    }

    fn new_transfer(&self) -> (String, Arc<AtomicBool>) {
        let tid = uuid::Uuid::new_v4().to_string();
        let flag = Arc::new(AtomicBool::new(false));
        self.transfers.lock().unwrap_or_else(|e| e.into_inner()).insert(tid.clone(), flag.clone());
        (tid, flag)
    }

    pub fn cancel_transfer(&self, transfer_id: &str) {
        if let Some(flag) = self.transfers.lock().unwrap_or_else(|e| e.into_inner()).get(transfer_id) {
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
                this.transfers.lock().unwrap_or_else(|e| e.into_inner()).remove(&tid);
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
                this.transfers.lock().unwrap_or_else(|e| e.into_inner()).remove(&tid);
            }
        });
        Ok(ids)
    }
}

impl Manager {
    // -------------------------------------------------------------- tunnels

    pub fn tunnel_statuses(&self) -> Vec<TunnelStatus> {
        self.tunnels.lock().unwrap_or_else(|e| e.into_inner()).values().map(|t| t.last.lock().unwrap_or_else(|e| e.into_inner()).clone()).collect()
    }

    pub fn stop_tunnel(&self, tunnel_id: &str) {
        if let Some(t) = self.tunnels.lock().unwrap_or_else(|e| e.into_inner()).get(tunnel_id) {
            t.stop.notify_one();
        }
    }

    /// Starts a saved tunnel. Status changes arrive through `Sink::tunnel`.
    /// It reconnects by itself if an established connection drops.
    pub fn start_tunnel(self: &Arc<Self>, library: Library, tunnel_id: &str, secrets: HashMap<String, String>) -> Result<()> {
        let cfg = library.tunnels.iter().find(|t| t.id == tunnel_id).cloned().ok_or_else(|| anyhow!("unknown tunnel"))?;
        let session = library.find(&cfg.session_id).cloned().ok_or_else(|| anyhow!("the SSH session this tunnel uses was deleted"))?;
        if session.kind != SessionKind::Ssh {
            bail!("tunnels need an SSH session");
        }
        let stop = Arc::new(tokio::sync::Notify::new());
        let last = Arc::new(Mutex::new(TunnelStatus { id: cfg.id.clone(), state: "starting", ..Default::default() }));
        {
            let mut map = self.tunnels.lock().unwrap_or_else(|e| e.into_inner());
            if map.contains_key(&cfg.id) {
                bail!("tunnel is already running");
            }
            map.insert(cfg.id.clone(), RunningTunnel { stop: stop.clone(), last: last.clone() });
        }
        let this = self.clone();
        tokio::spawn(async move {
            let stats = Arc::new(TunnelStats::default());
            let publish = |state: &'static str, msg: Option<String>, listen: Option<String>| {
                let st = stats.snapshot(&cfg.id, state, msg, listen);
                *last.lock().unwrap_or_else(|e| e.into_inner()) = st.clone();
                this.sink.tunnel(&st);
            };
            let mut ever_ran = false;
            loop {
                publish(if ever_ran { "reconnecting" } else { "starting" }, None, None);
                let result = this.run_tunnel_once(&library, &session, &cfg, &secrets, &stats, &stop, &mut ever_ran, &publish).await;
                match result {
                    Ok(TunnelEnd::Stopped) => {
                        publish("stopped", None, None);
                        break;
                    }
                    Err(e) => {
                        publish("error", Some(format!("{e:#}")), None);
                        break;
                    }
                    Ok(TunnelEnd::Lost(why)) => {
                        publish("reconnecting", Some(format!("{why} — retrying in 5 s")), None);
                        tokio::select! {
                            _ = stop.notified() => { publish("stopped", None, None); break; }
                            _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {}
                        }
                    }
                }
            }
            this.tunnels.lock().unwrap_or_else(|e| e.into_inner()).remove(&cfg.id);
        });
        Ok(())
    }

    /// Opens a private local port-forward tunnel (used for jumped Remote Desktop windows) without
    /// registering it in the user's saved tunnels list or emitting tunnel-status UI events.
    /// Dropping the returned guard shuts the tunnel down cleanly.
    pub async fn start_ephemeral_tunnel(
        self: &Arc<Self>,
        library: Library,
        session_id: &str,
        listen_host: String,
        target_host: String,
        target_port: u16,
        secrets: HashMap<String, String>,
    ) -> Result<(u16, TunnelGuard)> {
        let session = library.find(session_id).cloned().ok_or_else(|| anyhow!("the jump host session was deleted"))?;
        if session.kind != SessionKind::Ssh {
            bail!("jump host must be an SSH session");
        }
        let mut notes = Vec::new();
        let handle = Arc::new(connect_chain(&library, &session, &secrets, &self.gate, &mut notes, 0, None).await?);
        let listener = tokio::net::TcpListener::bind((listen_host.as_str(), 0))
            .await
            .map_err(|e| tunnels::bind_error(&listen_host, 0, e))?;
        let local_port = listener.local_addr()?.port();
        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let stats = Arc::new(TunnelStats::default());
            let sem = Arc::new(tokio::sync::Semaphore::new(MAX_TUNNEL_CONNECTIONS as usize));
            let mut conns = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    accepted = listener.accept() => {
                        let Ok((sock, peer)) = accepted else { continue };
                        while conns.try_join_next().is_some() {}
                        let Ok(permit) = sem.clone().try_acquire_owned() else {
                            drop(sock);
                            continue;
                        };
                        let handle = handle.clone();
                        let stats = stats.clone();
                        let th = target_host.clone();
                        conns.spawn(async move {
                            if let Ok(ch) = handle
                                .channel_open_direct_tcpip(th, target_port as u32, peer.ip().to_string(), peer.port() as u32)
                                .await
                            {
                                tunnels::bridge(sock, ch.into_stream(), stats, permit).await;
                            }
                        });
                    }
                }
            }
            conns.abort_all();
            drop(listener);
            let _ = handle.disconnect(russh::Disconnect::ByApplication, "", "en").await;
        });
        Ok((local_port, TunnelGuard(stop_tx)))
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_tunnel_once(
        &self,
        library: &Library,
        session: &SessionConfig,
        cfg: &TunnelConfig,
        secrets: &HashMap<String, String>,
        stats: &Arc<TunnelStats>,
        stop: &Arc<tokio::sync::Notify>,
        ever_ran: &mut bool,
        publish: &(dyn Fn(&'static str, Option<String>, Option<String>) + Send + Sync),
    ) -> Result<TunnelEnd> {
        let sem = Arc::new(tokio::sync::Semaphore::new(MAX_TUNNEL_CONNECTIONS as usize));
        let forwards = (cfg.kind == TunnelKind::Remote).then(|| {
            Arc::new(RemoteForwards { targets: Mutex::new(HashMap::new()), stats: stats.clone(), sem: sem.clone() })
        });
        let mut notes = Vec::new();
        let connected = tokio::select! {
            _ = stop.notified() => return Ok(TunnelEnd::Stopped),
            res = connect_chain(library, session, secrets, &self.gate, &mut notes, 0, forwards.clone()) => res,
        };
        let handle = match connected {
            Ok(h) => Arc::new(h),
            // After a drop, keep retrying (network may be down); first connection errors are final.
            Err(e) if *ever_ran => return Ok(TunnelEnd::Lost(format!("{e:#}"))),
            Err(e) => return Err(e),
        };
        let mut conns = tokio::task::JoinSet::new();
        let host = if cfg.listen_host.trim().is_empty() { "127.0.0.1".to_string() } else { cfg.listen_host.trim().to_string() };

        let mut remote_label = None;
        let mut bound_remote_port: Option<u32> = None;
        let listener = match cfg.kind {
            TunnelKind::Local | TunnelKind::Dynamic => {
                let l = tokio::net::TcpListener::bind((host.as_str(), cfg.listen_port))
                    .await
                    .map_err(|e| tunnels::bind_error(&host, cfg.listen_port, e))?;
                publish("running", None, Some(l.local_addr()?.to_string()));
                Some(l)
            }
            TunnelKind::Remote => {
                let port = handle
                    .tcpip_forward(host.clone(), cfg.listen_port as u32)
                    .await
                    .map_err(|e| anyhow!("the server refused to listen on {host}:{} ({e}). Check AllowTcpForwarding / GatewayPorts in its sshd_config", cfg.listen_port))?;
                let port = if port == 0 { cfg.listen_port as u32 } else { port };
                bound_remote_port = Some(port);
                let target = (cfg.target_host.clone(), cfg.target_port);
                if let Some(f) = &forwards {
                    let mut t = f.targets.lock().unwrap_or_else(|e| e.into_inner());
                    t.insert(port, target.clone());
                    t.insert(cfg.listen_port as u32, target);
                }
                let label = format!("{host}:{port} on {}", session.name);
                publish("running", None, Some(label.clone()));
                remote_label = Some(label);
                None
            }
        };
        *ever_ran = true;

        let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
        let mut last_seen = (u64::MAX, 0, 0, 0);
        let listen_label = listener.as_ref().and_then(|l| l.local_addr().ok()).map(|a| a.to_string()).or(remote_label);
        let end = loop {
            tokio::select! {
                _ = stop.notified() => break TunnelEnd::Stopped,
                _ = tick.tick() => {
                    if handle.is_closed() {
                        break TunnelEnd::Lost("SSH connection lost".into());
                    }
                    while conns.try_join_next().is_some() {}
                    let now = (stats.active.load(Ordering::Relaxed), stats.total.load(Ordering::Relaxed), stats.up.load(Ordering::Relaxed), stats.down.load(Ordering::Relaxed));
                    if now != last_seen {
                        last_seen = now;
                        publish("running", None, listen_label.clone());
                    }
                }
                accepted = async { listener.as_ref().unwrap().accept().await }, if listener.is_some() => {
                    let Ok((mut sock, peer)) = accepted else { continue };
                    // Don't let a flood of connections exhaust the PC or the server.
                    let Ok(permit) = sem.clone().try_acquire_owned() else {
                        drop(sock);
                        continue;
                    };
                    let handle = handle.clone();
                    let stats = stats.clone();
                    let kind = cfg.kind;
                    let (th, tp) = (cfg.target_host.clone(), cfg.target_port);
                    conns.spawn(async move {
                        let (host, port, v4) = if kind == TunnelKind::Dynamic {
                            // A client that never finishes the SOCKS handshake is dropped after 10 s.
                            match tokio::time::timeout(std::time::Duration::from_secs(10), tunnels::socks_handshake(&mut sock)).await {
                                Ok(Ok(req)) => (req.host, req.port, req.v4),
                                _ => return,
                            }
                        } else {
                            (th, tp, false)
                        };
                        let channel = handle
                            .channel_open_direct_tcpip(host, port as u32, peer.ip().to_string(), peer.port() as u32)
                            .await;
                        match channel {
                            Ok(ch) => {
                                if kind == TunnelKind::Dynamic && tunnels::socks_reply(&mut sock, v4, true).await.is_err() {
                                    return;
                                }
                                tunnels::bridge(sock, ch.into_stream(), stats, permit).await;
                            }
                            Err(_) => {
                                if kind == TunnelKind::Dynamic {
                                    let _ = tunnels::socks_reply(&mut sock, v4, false).await;
                                }
                            }
                        }
                    });
                }
            }
        };
        conns.abort_all();
        drop(listener);
        if cfg.kind == TunnelKind::Remote {
            let _ = handle.cancel_tcpip_forward(host.clone(), bound_remote_port.unwrap_or(cfg.listen_port as u32)).await;
        }
        let _ = handle.disconnect(russh::Disconnect::ByApplication, "", "en").await;
        Ok(end)
    }
}

fn strip_ctrl(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

fn session_card(library: &Library, cfg: &SessionConfig) -> Vec<String> {
    let jump = cfg
        .jump_host_id
        .as_deref()
        .and_then(|j| library.find(j))
        .map(|j| strip_ctrl(&j.name))
        .unwrap_or_else(|| "none".into());
    let rows = [
        ("Host".to_string(), format!("{}@{}:{}", strip_ctrl(&cfg.username), strip_ctrl(&cfg.host), cfg.port)),
        ("Auth".to_string(), match cfg.auth { AuthMethod::Password => "password".into(), AuthMethod::Key => "public key".into(), AuthMethod::Agent => "SSH agent".into() }),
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
    gate: Arc<HostKeyGate>,
    /// Filled in during the handshake so the caller can show it to the person.
    note: Arc<Mutex<Option<String>>>,
    /// Dropped together with this connection; tells the jump host connection to close too.
    _jump_guard: Option<tokio::sync::oneshot::Sender<()>>,
    /// Set for tunnel connections that use remote (-R) forwarding.
    forwards: Option<Arc<RemoteForwards>>,
}

impl client::Handler for ClientHandler {
    type Error = anyhow::Error;

    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: russh::Channel<client::Msg>,
        _connected_address: &str,
        connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: client::ChannelOpenHandle,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        let Some(fwd) = self.forwards.clone() else { return Ok(()) }; // dropping `reply` rejects
        let target = fwd.targets.lock().unwrap_or_else(|e| e.into_inner()).get(&connected_port).cloned();
        if let Some(target) = target {
            // Same cap as local tunnels: a server can't make this PC open endless connections.
            let Ok(permit) = fwd.sem.clone().try_acquire_owned() else {
                return Ok(()); // dropping `reply` rejects
            };
            reply.accept().await;
            tunnels::spawn_remote_forward(channel.into_stream(), target, fwd.stats.clone(), permit);
        }
        Ok(())
    }

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        if let Some(note) = self.gate.verify(&self.host, self.port, &key.public_key()).await? {
            *self.note.lock().unwrap_or_else(|e| e.into_inner()) = Some(note);
        }
        Ok(true)
    }
}

type Connected = Handle<ClientHandler>;

/// Tries every key the agent offers. The server is asked first whether it accepts a key, so the agent
/// (and e.g. Bitwarden's approval prompt) is only asked to sign with a key that will work.
/// Returns Ok(true) on success, Ok(false) if no key was accepted.
async fn auth_with_agent<S>(handle: &mut Connected, user: &str, only_key: Option<&str>, mut agent: russh::keys::agent::client::AgentClient<S>, keys_seen: &mut usize, keys_tried: &mut usize) -> Result<bool>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let identities = agent.request_identities().await.map_err(|e| anyhow!("SSH agent didn't answer: {e}"))?;
    *keys_seen += identities.len();
    for id in identities {
        let key = id.public_key().into_owned();
        // If the session names one key (fingerprint or comment), don't offer the others to this server.
        if let Some(want) = only_key.filter(|w| !w.trim().is_empty()) {
            let fp = key.fingerprint(HashAlg::Sha256).to_string();
            let comment = key.comment().to_string();
            if !(fp == want.trim() || comment.eq_ignore_ascii_case(want.trim())) {
                continue;
            }
        }
        *keys_tried += 1;
        let hash = if matches!(key.algorithm(), Algorithm::Rsa { .. }) { handle.best_supported_rsa_hash().await?.flatten() } else { None };
        match handle.authenticate_publickey_with(user, key, hash, &mut agent).await {
            Ok(r) if r.success() => return Ok(true),
            Ok(_) => continue,
            Err(e) => bail!("the SSH agent refused to sign ({e}) — did you approve the request in Bitwarden / your agent?"),
        }
    }
    Ok(false)
}

async fn authenticate_agent(handle: &mut Connected, cfg: &SessionConfig) -> Result<()> {
    use russh::keys::agent::client::AgentClient;
    let mut problems: Vec<String> = Vec::new();
    let mut keys_seen = 0usize;
    let mut keys_tried = 0usize;

    // Explicit socket (tests, or a non-default agent).
    #[cfg(unix)]
    if let Some(path) = std::env::var_os("HUBTERM_SSH_AUTH_SOCK").or_else(|| std::env::var_os("SSH_AUTH_SOCK")) {
        match AgentClient::connect_uds(&path).await {
            Ok(agent) => {
                if auth_with_agent(handle, &cfg.username, cfg.agent_key.as_deref(), agent, &mut keys_seen, &mut keys_tried).await? {
                    return Ok(());
                }
            }
            Err(e) => problems.push(format!("agent socket: {e}")),
        }
    }
    #[cfg(windows)]
    {
        // Bitwarden, 1Password and the Windows OpenSSH agent all serve this pipe.
        match AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent").await {
            Ok(agent) => {
                if auth_with_agent(handle, &cfg.username, cfg.agent_key.as_deref(), agent, &mut keys_seen, &mut keys_tried).await? {
                    return Ok(());
                }
            }
            Err(_) => problems.push("no OpenSSH-style agent is running (Bitwarden desktop with SSH agent enabled, or the Windows OpenSSH Authentication Agent service)".into()),
        }
        // Pageant / MobAgent.
        match AgentClient::connect_pageant().await {
            Ok(agent) => {
                if auth_with_agent(handle, &cfg.username, cfg.agent_key.as_deref(), agent, &mut keys_seen, &mut keys_tried).await? {
                    return Ok(());
                }
            }
            Err(_) => problems.push("Pageant isn't running".into()),
        }
    }
    if keys_seen > 0 && keys_tried == 0 {
        if let Some(want) = cfg.agent_key.as_deref().map(str::trim).filter(|w| !w.is_empty()) {
            bail!("none of the {keys_seen} key(s) in your SSH agent matched “{want}” — check the “Only this key” setting on this session");
        }
    }
    if keys_tried > 0 {
        bail!(
            "the server didn't accept any of the {keys_tried} key(s) your SSH agent offered — add the right public key to ~/.ssh/authorized_keys for {} (SSH keys tab → Install on server)",
            cfg.username
        );
    }
    if problems.is_empty() {
        bail!("no SSH agent found");
    }
    bail!("no SSH agent keys available: {}. In Bitwarden: Settings → enable SSH agent, unlock the vault and add an SSH key item.", problems.join("; "))
}

async fn authenticate(handle: &mut Connected, cfg: &SessionConfig, secret: Option<&str>) -> Result<()> {
    match cfg.auth {
        AuthMethod::Agent => authenticate_agent(handle, cfg).await,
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
            if crate::grants::is_network_path(path) {
                bail!("key files on network shares aren't allowed ({path}) — copy the key to this PC");
            }
            if !std::path::Path::new(path).exists() {
                bail!("key file not found: {path}");
            }
            let key = load_secret_key(path, secret.filter(|s| !s.is_empty())).map_err(|e| {
                let msg = e.to_string().to_lowercase();
                if secret.map_or(true, |s| s.is_empty()) && (msg.contains("encrypted") || msg.contains("passphrase")) {
                    anyhow!("key {path} is protected — enter its passphrase when connecting")
                } else if msg.contains("decrypt") || msg.contains("mac") || msg.contains("crypto") || msg.contains("passphrase") || msg.contains("encrypted") || msg.contains("padding") {
                    anyhow!("wrong passphrase for key {path}")
                } else {
                    anyhow!("could not load key {path}: {e}")
                }
            })?;
            let hash = if matches!(key.algorithm(), Algorithm::Rsa { .. }) { handle.best_supported_rsa_hash().await?.flatten() } else { None };
            let res = handle
                .authenticate_publickey(cfg.username.clone(), PrivateKeyWithHashAlg::new(Arc::new(key), hash))
                .await?;
            if res.success() {
                Ok(())
            } else {
                bail!("public key rejected by server — make sure its public key is in ~/.ssh/authorized_keys for {} on the server (SSH keys tab → Install on server)", cfg.username)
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
    gate: &'a Arc<HostKeyGate>,
    notes: &'a mut Vec<String>,
    depth: u8,
    forwards: Option<Arc<RemoteForwards>>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Connected>> + Send + 'a>> {
    Box::pin(async move {
        if depth > 4 {
            bail!("jump host chain too deep");
        }
        let note = Arc::new(Mutex::new(None));
        let mut handler = ClientHandler {
            host: cfg.host.clone(),
            port: cfg.port,
            gate: gate.clone(),
            note: note.clone(),
            _jump_guard: None,
            forwards,
        };
        let mut handle = match cfg.jump_host_id.as_deref().filter(|j| !j.is_empty()) {
            Some(jump_id) => {
                let jump = library.find(jump_id).ok_or_else(|| anyhow!("jump host no longer exists"))?;
                let jump_handle = connect_chain(library, jump, secrets, gate, notes, depth + 1, None).await?;
                let channel = jump_handle
                    .channel_open_direct_tcpip(cfg.host.clone(), cfg.port as u32, "127.0.0.1", 0)
                    .await
                    .with_context(|| format!("jump host {} could not reach {}:{}", jump.name, cfg.host, cfg.port))?;
                // Keep the jump connection open exactly as long as the connection through it.
                let (guard, released) = tokio::sync::oneshot::channel::<()>();
                handler._jump_guard = Some(guard);
                tokio::spawn(async move {
                    let _ = released.await;
                    let _ = jump_handle.disconnect(russh::Disconnect::ByApplication, "", "en").await;
                });
                client::connect_stream(ssh_config(), channel.into_stream(), handler).await?
            }
            None => tokio::time::timeout(
                std::time::Duration::from_secs(30),
                client::connect(ssh_config(), (cfg.host.as_str(), cfg.port), handler),
            )
            .await
            .map_err(|_| anyhow!("connection to {}:{} timed out", cfg.host, cfg.port))??,
        };
        if let Some(n) = note.lock().unwrap_or_else(|e| e.into_inner()).take() {
            notes.push(n);
        }
        authenticate(&mut handle, cfg, secrets.get(&cfg.id).map(|s| s.as_str())).await?;
        Ok(handle)
    })
}
