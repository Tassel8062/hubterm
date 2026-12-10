//! SSH port forwarding: local (-L), remote (-R) and dynamic SOCKS5 (-D).
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum TunnelKind {
    /// Listen on this PC, forward through the server to target (ssh -L).
    #[default]
    Local,
    /// Listen on the server, forward back to target reachable from this PC (ssh -R).
    Remote,
    /// SOCKS5 proxy on this PC; every connection goes out via the server (ssh -D).
    Dynamic,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct TunnelConfig {
    pub id: String,
    pub name: String,
    /// Saved SSH session the tunnel goes through.
    pub session_id: String,
    pub kind: TunnelKind,
    /// Local (Local/Dynamic) or remote (Remote) address to listen on.
    pub listen_host: String,
    pub listen_port: u16,
    /// Where connections are sent. Unused for Dynamic.
    pub target_host: String,
    pub target_port: u16,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct TunnelStatus {
    pub id: String,
    /// "starting" | "running" | "reconnecting" | "stopped" | "error"
    pub state: &'static str,
    pub message: Option<String>,
    /// Actual listening address, e.g. "127.0.0.1:8080" (useful when port 0 was requested).
    pub listen: Option<String>,
    pub active: u64,
    pub total: u64,
    pub bytes_up: u64,
    pub bytes_down: u64,
}

#[derive(Default)]
pub struct TunnelStats {
    pub active: AtomicU64,
    pub total: AtomicU64,
    /// From this PC towards the far side.
    pub up: AtomicU64,
    pub down: AtomicU64,
}

impl TunnelStats {
    pub fn snapshot(&self, id: &str, state: &'static str, message: Option<String>, listen: Option<String>) -> TunnelStatus {
        TunnelStatus {
            id: id.into(),
            state,
            message,
            listen,
            active: self.active.load(Ordering::Relaxed),
            total: self.total.load(Ordering::Relaxed),
            bytes_up: self.up.load(Ordering::Relaxed),
            bytes_down: self.down.load(Ordering::Relaxed),
        }
    }
}

/// Remote-forward targets, looked up when the server opens a forwarded-tcpip channel.
pub struct RemoteForwards {
    pub targets: Mutex<HashMap<u32, (String, u16)>>,
    pub stats: Arc<TunnelStats>,
    pub sem: Arc<tokio::sync::Semaphore>,
}

struct ActiveGuard(Arc<TunnelStats>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
    }
}

async fn pump<R, W>(mut r: R, mut w: W, counter: &AtomicU64)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        match r.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if w.write_all(&buf[..n]).await.is_err() {
                    break;
                }
                counter.fetch_add(n as u64, Ordering::Relaxed);
            }
        }
    }
    let _ = w.shutdown().await;
}

/// Copies both ways between a local socket and an SSH channel, counting bytes.
pub async fn bridge<C>(local: TcpStream, channel: C, stats: Arc<TunnelStats>, _permit: tokio::sync::OwnedSemaphorePermit)
where
    C: AsyncRead + AsyncWrite + Unpin + Send,
{
    stats.active.fetch_add(1, Ordering::Relaxed);
    stats.total.fetch_add(1, Ordering::Relaxed);
    let _guard = ActiveGuard(stats.clone());
    let _ = local.set_nodelay(true);
    let (lr, lw) = local.into_split();
    let (cr, cw) = tokio::io::split(channel);
    tokio::join!(pump(lr, cw, &stats.up), pump(cr, lw, &stats.down));
}

/// Accepts a forwarded connection from the server and connects it to the local target.
pub fn spawn_remote_forward<C>(channel: C, target: (String, u16), stats: Arc<TunnelStats>, permit: tokio::sync::OwnedSemaphorePermit)
where
    C: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let conn = tokio::time::timeout(std::time::Duration::from_secs(10), TcpStream::connect((target.0.as_str(), target.1))).await;
        if let Ok(Ok(sock)) = conn {
            bridge(sock, channel, stats, permit).await;
        }
        // On failure the channel and semaphore permit are dropped.
    });
}

// ------------------------------------------------------------------ SOCKS5

pub struct SocksRequest {
    pub host: String,
    pub port: u16,
    pub v4: bool,
}

/// Server side of the SOCKS5 handshake (no auth, CONNECT only). Also accepts SOCKS4/4a.
pub async fn socks_handshake(sock: &mut TcpStream) -> Result<SocksRequest> {
    let ver = sock.read_u8().await?;
    match ver {
        5 => {
            let n = sock.read_u8().await? as usize;
            let mut methods = vec![0u8; n];
            sock.read_exact(&mut methods).await?;
            if !methods.contains(&0) {
                sock.write_all(&[5, 0xff]).await?;
                bail!("SOCKS client requires authentication");
            }
            sock.write_all(&[5, 0]).await?;
            let mut head = [0u8; 4];
            sock.read_exact(&mut head).await?;
            if head[0] != 5 {
                bail!("bad SOCKS5 request version");
            }
            if head[1] != 1 {
                sock.write_all(&[5, 7, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
                bail!("only SOCKS CONNECT is supported");
            }
            let host = match head[3] {
                1 => {
                    let mut a = [0u8; 4];
                    sock.read_exact(&mut a).await?;
                    std::net::Ipv4Addr::from(a).to_string()
                }
                3 => {
                    let len = sock.read_u8().await? as usize;
                    if len == 0 {
                        bail!("empty SOCKS host name");
                    }
                    let mut d = vec![0u8; len];
                    sock.read_exact(&mut d).await?;
                    String::from_utf8(d).map_err(|_| anyhow!("bad host name"))?
                }
                4 => {
                    let mut a = [0u8; 16];
                    sock.read_exact(&mut a).await?;
                    std::net::Ipv6Addr::from(a).to_string()
                }
                _ => bail!("bad SOCKS address type"),
            };
            let port = sock.read_u16().await?;
            Ok(SocksRequest { host, port, v4: false })
        }
        4 => {
            let cmd = sock.read_u8().await?;
            let port = sock.read_u16().await?;
            let mut ip = [0u8; 4];
            sock.read_exact(&mut ip).await?;
            let _user = read_cstr(sock).await?;
            let host = if ip[0] == 0 && ip[1] == 0 && ip[2] == 0 && ip[3] != 0 {
                read_cstr(sock).await? // SOCKS4a: host name follows
            } else {
                std::net::Ipv4Addr::from(ip).to_string()
            };
            if cmd != 1 {
                sock.write_all(&[0, 91, 0, 0, 0, 0, 0, 0]).await?;
                bail!("only SOCKS CONNECT is supported");
            }
            Ok(SocksRequest { host, port, v4: true })
        }
        _ => bail!("not a SOCKS request"),
    }
}

async fn read_cstr(sock: &mut TcpStream) -> Result<String> {
    let mut out = Vec::new();
    loop {
        let b = sock.read_u8().await?;
        if b == 0 {
            break;
        }
        out.push(b);
        if out.len() > 255 {
            bail!("SOCKS field too long");
        }
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// Tells the SOCKS client whether the connection worked. `v4` selects the SOCKS4 reply format.
pub async fn socks_reply(sock: &mut TcpStream, v4: bool, ok: bool) -> Result<()> {
    if v4 {
        sock.write_all(&[0, if ok { 90 } else { 91 }, 0, 0, 0, 0, 0, 0]).await?;
    } else {
        sock.write_all(&[5, if ok { 0 } else { 5 }, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
    }
    Ok(())
}

/// Friendly message for local bind failures.
pub fn bind_error(host: &str, port: u16, e: std::io::Error) -> anyhow::Error {
    match e.kind() {
        std::io::ErrorKind::AddrInUse => anyhow!("port {port} is already in use on this PC — pick another port or stop the program using it"),
        std::io::ErrorKind::PermissionDenied => anyhow!("Windows didn't allow listening on {host}:{port} (permission denied / port reserved)"),
        std::io::ErrorKind::AddrNotAvailable => anyhow!("{host} isn't an address of this PC"),
        _ => anyhow!("cannot listen on {host}:{port}: {e}"),
    }
}

pub fn describe(t: &TunnelConfig, via: &str) -> String {
    match t.kind {
        TunnelKind::Local => format!("{}:{} → {}:{} (via {via})", t.listen_host, t.listen_port, t.target_host, t.target_port),
        TunnelKind::Remote => format!("{via} {}:{} → this PC → {}:{}", t.listen_host, t.listen_port, t.target_host, t.target_port),
        TunnelKind::Dynamic => format!("SOCKS5 proxy on {}:{} (via {via})", t.listen_host, t.listen_port),
    }
}
