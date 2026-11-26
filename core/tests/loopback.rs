//! End-to-end checks: a real local PTY shell, and an SSH login (password + jump host)
//! against an in-process russh server.
use hubterm_core::{AuthMethod, KnownHosts, Library, Manager, SessionConfig, SessionKind, Sink};
use russh::server::{self, Auth, Msg, Server as _, Session};
use russh::{Channel, ChannelId};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Collect {
    out: Mutex<HashMap<String, Vec<u8>>>,
    closed: Mutex<Vec<String>>,
}
impl Sink for Collect {
    fn data(&self, id: &str, bytes: &[u8]) {
        self.out.lock().unwrap().entry(id.into()).or_default().extend_from_slice(bytes);
    }
    fn closed(&self, id: &str, _r: Option<String>) {
        self.closed.lock().unwrap().push(id.into());
    }
}
impl Collect {
    fn text(&self, id: &str) -> String {
        String::from_utf8_lossy(self.out.lock().unwrap().get(id).map(|v| &v[..]).unwrap_or(&[])).into_owned()
    }
    async fn wait_for(&self, id: &str, needle: &str) -> bool {
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            if self.text(id).contains(needle) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }
}

#[derive(Clone, Default)]
struct TestServer {
    shell: Option<ChannelId>,
}
impl server::Server for TestServer {
    type Handler = Self;
    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
        TestServer::default()
    }
}
impl server::Handler for TestServer {
    type Error = russh::Error;
    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        Ok(if user == "alice" && password == "secret" { Auth::Accept } else { Auth::reject() })
    }
    async fn channel_open_session(&mut self, _c: Channel<Msg>, reply: server::ChannelOpenHandle, _s: &mut Session) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }
    async fn pty_request(&mut self, ch: ChannelId, _t: &str, _c: u32, _r: u32, _pw: u32, _ph: u32, _m: &[(russh::Pty, u32)], s: &mut Session) -> Result<(), Self::Error> {
        s.channel_success(ch)?;
        Ok(())
    }
    async fn shell_request(&mut self, ch: ChannelId, s: &mut Session) -> Result<(), Self::Error> {
        self.shell = Some(ch);
        s.channel_success(ch)?;
        s.data(ch, b"welcome-from-test-server\r\n".to_vec())?;
        Ok(())
    }
    async fn data(&mut self, ch: ChannelId, data: &[u8], s: &mut Session) -> Result<(), Self::Error> {
        if self.shell != Some(ch) {
            return Ok(());
        }
        s.data(ch, format!("echo:{}", String::from_utf8_lossy(data)).into_bytes())?;
        Ok(())
    }
    async fn channel_open_direct_tcpip(&mut self, channel: Channel<Msg>, host: &str, port: u32, _oa: &str, _op: u32, reply: server::ChannelOpenHandle, _s: &mut Session) -> Result<(), Self::Error> {
        let target = tokio::net::TcpStream::connect((host, port as u16)).await.map_err(|_| russh::Error::Disconnect)?;
        reply.accept().await;
        tokio::spawn(async move {
            let mut a = channel.into_stream();
            let mut b = target;
            let _ = tokio::io::copy_bidirectional(&mut a, &mut b).await;
        });
        Ok(())
    }
}

async fn start_server() -> u16 {
    let config = Arc::new(server::Config {
        keys: vec![russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).unwrap()],
        auth_rejection_time: Duration::from_millis(10),
        auth_rejection_time_initial: Some(Duration::from_millis(0)),
        ..Default::default()
    });
    let socket = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = socket.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mut s = TestServer::default();
        let _ = s.run_on_socket(config, &socket).await;
    });
    port
}

fn manager() -> (Arc<Manager>, Arc<Collect>, std::path::PathBuf) {
    let sink = Arc::new(Collect::default());
    let dir = std::env::temp_dir().join(format!("hubterm-test-{}", uuid::Uuid::new_v4()));
    let kh = Arc::new(KnownHosts::load(dir.join("known_hosts.json")));
    (Manager::new(sink.clone(), kh), sink, dir)
}

fn ssh_cfg(port: u16) -> SessionConfig {
    SessionConfig {
        id: "s1".into(),
        name: "test".into(),
        kind: SessionKind::Ssh,
        host: "127.0.0.1".into(),
        port,
        username: "alice".into(),
        auth: AuthMethod::Password,
        ..Default::default()
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn local_shell_runs_commands() {
    let (m, sink, _) = manager();
    let id = m.open_local(Some("sh"), 80, 24).unwrap();
    m.write(&id, b"echo hub$((20+22))term\n").unwrap();
    assert!(sink.wait_for(&id, "hub42term").await, "output was: {}", sink.text(&id));
    m.resize(&id, 100, 30).unwrap();
    m.close(&id);
}

#[tokio::test(flavor = "multi_thread")]
async fn ssh_password_login_and_io() {
    let port = start_server().await;
    let (m, sink, _) = manager();
    let cfg = ssh_cfg(port);
    let lib = Library { folders: vec![], sessions: vec![cfg] };
    let secrets = HashMap::from([("s1".to_string(), "secret".to_string())]);
    let id = m.open_ssh(lib, "s1", secrets, 80, 24).unwrap();
    assert!(sink.wait_for(&id, "welcome-from-test-server").await, "output: {}", sink.text(&id));
    assert!(sink.text(&id).contains("SSH session"), "session card missing");
    m.write(&id, b"ping").unwrap();
    assert!(sink.wait_for(&id, "echo:ping").await, "output: {}", sink.text(&id));
    m.close(&id);
}

#[tokio::test(flavor = "multi_thread")]
async fn ssh_wrong_password_reports_error() {
    let port = start_server().await;
    let (m, sink, _) = manager();
    let lib = Library { folders: vec![], sessions: vec![ssh_cfg(port)] };
    let secrets = HashMap::from([("s1".to_string(), "nope".to_string())]);
    let id = m.open_ssh(lib, "s1", secrets, 80, 24).unwrap();
    assert!(sink.wait_for(&id, "authentication failed").await, "output: {}", sink.text(&id));
}

#[tokio::test(flavor = "multi_thread")]
async fn ssh_host_key_change_is_rejected() {
    let port1 = start_server().await;
    let (m, sink, _) = manager();
    let lib = Library { folders: vec![], sessions: vec![ssh_cfg(port1)] };
    let secrets = HashMap::from([("s1".to_string(), "secret".to_string())]);
    let a = m.open_ssh(lib.clone(), "s1", secrets.clone(), 80, 24).unwrap();
    assert!(sink.wait_for(&a, "welcome-from-test-server").await);
    m.close(&a);
    // Same host:port key slot, but a brand new server key -> must be refused.
    let port2 = start_server().await;
    let mut cfg2 = ssh_cfg(port2);
    cfg2.id = "s2".into();
    m.known_hosts().forget("127.0.0.1", port2);
    m.known_hosts().check_and_remember("127.0.0.1", port2, "SHA256:bogus");
    let lib2 = Library { folders: vec![], sessions: vec![cfg2] };
    let secrets2 = HashMap::from([("s2".to_string(), "secret".to_string())]);
    let b = m.open_ssh(lib2, "s2", secrets2, 80, 24).unwrap();
    assert!(sink.wait_for(&b, "HOST KEY CHANGED").await, "output: {}", sink.text(&b));
}

#[tokio::test(flavor = "multi_thread")]
async fn ssh_through_jump_host() {
    let jump_port = start_server().await;
    let target_port = start_server().await;
    let (m, sink, _) = manager();
    let mut jump = ssh_cfg(jump_port);
    jump.id = "j".into();
    jump.name = "jump".into();
    let mut target = ssh_cfg(target_port);
    target.id = "t".into();
    target.jump_host_id = Some("j".into());
    let lib = Library { folders: vec![], sessions: vec![jump, target] };
    let secrets = HashMap::from([("j".to_string(), "secret".to_string()), ("t".to_string(), "secret".to_string())]);
    let id = m.open_ssh(lib, "t", secrets, 80, 24).unwrap();
    assert!(sink.wait_for(&id, "welcome-from-test-server").await, "output: {}", sink.text(&id));
    assert!(sink.text(&id).contains("jump"), "card should name the jump host");
    m.write(&id, b"hi").unwrap();
    assert!(sink.wait_for(&id, "echo:hi").await);
    m.close(&id);
}
