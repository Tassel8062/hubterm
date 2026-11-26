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
    channels: Arc<Mutex<HashMap<ChannelId, Channel<Msg>>>>,
    /// Folder that "." resolves to for SFTP.
    root: Arc<std::path::PathBuf>,
}
impl server::Server for TestServer {
    type Handler = Self;
    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
        TestServer { shell: None, channels: Default::default(), root: self.root.clone() }
    }
}
impl server::Handler for TestServer {
    type Error = russh::Error;
    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        Ok(if user == "alice" && password == "secret" { Auth::Accept } else { Auth::reject() })
    }
    async fn channel_open_session(&mut self, c: Channel<Msg>, reply: server::ChannelOpenHandle, _s: &mut Session) -> Result<(), Self::Error> {
        self.channels.lock().unwrap().insert(c.id(), c);
        reply.accept().await;
        Ok(())
    }
    async fn subsystem_request(&mut self, ch: ChannelId, name: &str, s: &mut Session) -> Result<(), Self::Error> {
        let channel = self.channels.lock().unwrap().remove(&ch);
        match (name, channel) {
            ("sftp", Some(channel)) => {
                s.channel_success(ch)?;
                let fs = FsSftp { root: (*self.root).clone(), handles: HashMap::new(), next: 0 };
                tokio::spawn(russh_sftp::server::run(channel.into_stream(), fs));
            }
            _ => s.channel_failure(ch)?,
        }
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
    start_server_at(std::env::temp_dir()).await
}

async fn start_server_at(root: std::path::PathBuf) -> u16 {
    let config = Arc::new(server::Config {
        keys: vec![russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).unwrap()],
        auth_rejection_time: Duration::from_millis(10),
        auth_rejection_time_initial: Some(Duration::from_millis(0)),
        ..Default::default()
    });
    let socket = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = socket.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mut s = TestServer { root: Arc::new(root), ..Default::default() };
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

// ------------------------------------------------------------ test SFTP server

use russh_sftp::protocol::{Attrs, Data, File as SFile, FileAttributes, Handle, Name, OpenFlags, SftpHandle, Status, StatusCode, Version};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};

enum Open {
    Dir(Option<Vec<SFile>>),
    File(std::fs::File),
}

/// Minimal SFTP server over the real filesystem, enough for the client features HubTerm uses.
struct FsSftp {
    root: std::path::PathBuf,
    handles: HashMap<String, Open>,
    next: u64,
}

fn io_status(e: std::io::Error) -> StatusCode {
    match e.kind() {
        std::io::ErrorKind::NotFound => StatusCode::NoSuchFile,
        std::io::ErrorKind::PermissionDenied => StatusCode::PermissionDenied,
        _ => StatusCode::Failure,
    }
}
fn ok(id: u32) -> Status {
    Status { id, status_code: StatusCode::Ok, error_message: "Ok".into(), language_tag: "en".into() }
}

impl FsSftp {
    /// Remote paths look like a real server's ("/logs/app.log") and map into `root`.
    fn real(&self, remote: &str) -> std::path::PathBuf {
        let mut p = self.root.clone();
        for part in remote.split('/').filter(|s| !s.is_empty() && *s != ".") {
            p.push(part);
        }
        p
    }
    fn new_handle(&mut self, h: Open) -> String {
        self.next += 1;
        let key = format!("h{}", self.next);
        self.handles.insert(key.clone(), h);
        key
    }
}

impl russh_sftp::server::Handler for FsSftp {
    type Error = StatusCode;
    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }
    async fn init(&mut self, _v: u32, _e: HashMap<String, String>) -> Result<Version, Self::Error> {
        Ok(Version::new())
    }
    async fn realpath(&mut self, id: u32, path: String) -> Result<Name, Self::Error> {
        let p = if path == "." || path.is_empty() { "/".to_string() } else { path };
        Ok(Name { id, files: vec![SFile::dummy(p)] })
    }
    async fn opendir(&mut self, id: u32, path: String) -> Result<Handle, Self::Error> {
        let mut files = vec![];
        for e in std::fs::read_dir(self.real(&path)).map_err(io_status)? {
            let e = e.map_err(io_status)?;
            let meta = std::fs::symlink_metadata(e.path()).map_err(io_status)?;
            files.push(SFile::new(e.file_name().to_string_lossy().into_owned(), FileAttributes::from(&meta)));
        }
        let key = self.new_handle(Open::Dir(Some(files)));
        Ok(Handle { id, handle: key.into() })
    }
    async fn readdir(&mut self, id: u32, handle: SftpHandle) -> Result<Name, Self::Error> {
        let key = String::from_utf8_lossy(handle.as_bytes()).into_owned();
        match self.handles.get_mut(&key) {
            Some(Open::Dir(files)) => match files.take() {
                Some(files) => Ok(Name { id, files }),
                None => Err(StatusCode::Eof),
            },
            _ => Err(StatusCode::Failure),
        }
    }
    async fn close(&mut self, id: u32, handle: SftpHandle) -> Result<Status, Self::Error> {
        self.handles.remove(&*String::from_utf8_lossy(handle.as_bytes()));
        Ok(ok(id))
    }
    async fn open(&mut self, id: u32, filename: String, flags: OpenFlags, _a: FileAttributes) -> Result<Handle, Self::Error> {
        let f = std::fs::OpenOptions::new()
            .read(flags.contains(OpenFlags::READ))
            .write(flags.contains(OpenFlags::WRITE))
            .create(flags.contains(OpenFlags::CREATE))
            .truncate(flags.contains(OpenFlags::TRUNCATE))
            .open(self.real(&filename))
            .map_err(io_status)?;
        let key = self.new_handle(Open::File(f));
        Ok(Handle { id, handle: key.into() })
    }
    async fn read(&mut self, id: u32, handle: SftpHandle, offset: u64, len: u32) -> Result<Data, Self::Error> {
        let Some(Open::File(f)) = self.handles.get_mut(&*String::from_utf8_lossy(handle.as_bytes())) else { return Err(StatusCode::Failure) };
        f.seek(SeekFrom::Start(offset)).map_err(io_status)?;
        let mut buf = vec![0; len as usize];
        let n = f.read(&mut buf).map_err(io_status)?;
        if n == 0 {
            return Err(StatusCode::Eof);
        }
        buf.truncate(n);
        Ok(Data { id, data: buf })
    }
    async fn write(&mut self, id: u32, handle: SftpHandle, offset: u64, data: Vec<u8>) -> Result<Status, Self::Error> {
        let Some(Open::File(f)) = self.handles.get_mut(&*String::from_utf8_lossy(handle.as_bytes())) else { return Err(StatusCode::Failure) };
        f.seek(SeekFrom::Start(offset)).map_err(io_status)?;
        f.write_all(&data).map_err(io_status)?;
        Ok(ok(id))
    }
    async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        let m = std::fs::metadata(self.real(&path)).map_err(io_status)?;
        Ok(Attrs { id, attrs: FileAttributes::from(&m) })
    }
    async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        let m = std::fs::symlink_metadata(self.real(&path)).map_err(io_status)?;
        Ok(Attrs { id, attrs: FileAttributes::from(&m) })
    }
    async fn fstat(&mut self, id: u32, handle: SftpHandle) -> Result<Attrs, Self::Error> {
        let Some(Open::File(f)) = self.handles.get(&*String::from_utf8_lossy(handle.as_bytes())) else { return Err(StatusCode::Failure) };
        let m = f.metadata().map_err(io_status)?;
        Ok(Attrs { id, attrs: FileAttributes::from(&m) })
    }
    async fn mkdir(&mut self, id: u32, path: String, _a: FileAttributes) -> Result<Status, Self::Error> {
        std::fs::create_dir(self.real(&path)).map_err(io_status)?;
        Ok(ok(id))
    }
    async fn rmdir(&mut self, id: u32, path: String) -> Result<Status, Self::Error> {
        std::fs::remove_dir(self.real(&path)).map_err(io_status)?;
        Ok(ok(id))
    }
    async fn remove(&mut self, id: u32, path: String) -> Result<Status, Self::Error> {
        std::fs::remove_file(self.real(&path)).map_err(io_status)?;
        Ok(ok(id))
    }
    async fn rename(&mut self, id: u32, from: String, to: String) -> Result<Status, Self::Error> {
        std::fs::rename(self.real(&from), self.real(&to)).map_err(io_status)?;
        Ok(ok(id))
    }
}

// --------------------------------------------------------------- SFTP tests

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("hubterm-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[derive(Default)]
struct TransferSink {
    inner: Collect,
    ready: Mutex<Vec<String>>,
    transfers: Mutex<Vec<hubterm_core::TransferEvent>>,
}
impl Sink for TransferSink {
    fn data(&self, id: &str, b: &[u8]) {
        self.inner.data(id, b)
    }
    fn closed(&self, id: &str, r: Option<String>) {
        self.inner.closed(id, r)
    }
    fn ready(&self, id: &str) {
        self.ready.lock().unwrap().push(id.into());
    }
    fn transfer(&self, ev: &hubterm_core::TransferEvent) {
        self.transfers.lock().unwrap().push(ev.clone());
    }
}
impl TransferSink {
    async fn wait_ready(&self, id: &str) {
        for _ in 0..200 {
            if self.ready.lock().unwrap().iter().any(|r| r == id) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("session never became ready");
    }
    async fn wait_finished(&self, n: usize) -> Vec<hubterm_core::TransferEvent> {
        for _ in 0..400 {
            let done: Vec<_> = self.transfers.lock().unwrap().iter().filter(|e| e.finished).cloned().collect();
            if done.len() >= n {
                return done;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("transfers never finished");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sftp_browse_edit_transfer_delete() {
    let remote = tmpdir("remote");
    std::fs::write(remote.join("hello.conf"), b"port=22\n").unwrap();
    std::fs::create_dir(remote.join("logs")).unwrap();
    std::fs::write(remote.join("logs/app.log"), vec![b'x'; 300_000]).unwrap();
    std::fs::write(remote.join("blob.bin"), [0u8, 1, 2, 0, 5]).unwrap();
    let port = start_server_at(remote.clone()).await;

    let sink = Arc::new(TransferSink::default());
    let dir = tmpdir("cfg");
    let m = Manager::new(sink.clone(), Arc::new(KnownHosts::load(dir.join("kh.json"))));
    let lib = Library { folders: vec![], sessions: vec![ssh_cfg(port)] };
    let id = m.open_ssh(lib, "s1", HashMap::from([("s1".into(), "secret".into())]), 80, 24).unwrap();
    sink.wait_ready(&id).await;
    let r = |p: &str| format!("/{p}");

    // browse
    let home = m.sftp_home(&id).await.unwrap();
    assert_eq!(home, "/");
    let entries = m.sftp_list(&id, &home).await.unwrap();
    let names: Vec<_> = entries.iter().map(|e| (e.name.as_str(), e.is_dir)).collect();
    assert_eq!(names, vec![("logs", true), ("blob.bin", false), ("hello.conf", false)], "folders first, then files A–Z");

    // edit
    assert_eq!(m.sftp_read(&id, &r("hello.conf")).await.unwrap(), "port=22\n");
    m.sftp_write(&id, &r("hello.conf"), b"port=2222\n").await.unwrap();
    assert_eq!(std::fs::read(remote.join("hello.conf")).unwrap(), b"port=2222\n");
    let err = m.sftp_read(&id, &r("blob.bin")).await.unwrap_err().to_string();
    assert!(err.contains("binary"), "{err}");

    // mkdir + rename
    m.sftp_mkdir(&id, &r("new")).await.unwrap();
    m.sftp_rename(&id, &r("new"), &r("renamed")).await.unwrap();
    assert!(remote.join("renamed").is_dir());

    // download a folder (recursively) and a file; second download of same name gets " (1)"
    let local = tmpdir("local");
    m.sftp_download(&id, vec![r("logs"), r("hello.conf"), r("hello.conf")], local.clone()).await.unwrap();
    let done = sink.wait_finished(3).await;
    assert!(done.iter().all(|e| e.error.is_none()), "{done:?}");
    assert_eq!(std::fs::read(local.join("logs/app.log")).unwrap().len(), 300_000);
    assert_eq!(done[0].done_bytes, 300_000);
    assert_eq!(done[0].total_bytes, 300_000);
    assert!(local.join("hello.conf").exists() && local.join("hello (1).conf").exists());

    // upload a local folder into the remote "renamed" folder
    let up = tmpdir("up");
    std::fs::create_dir(up.join("site")).unwrap();
    std::fs::write(up.join("site/index.html"), b"<h1>hi</h1>").unwrap();
    m.sftp_upload(&id, vec![up.join("site")], r("renamed")).await.unwrap();
    let done = sink.wait_finished(4).await;
    assert!(done[3].error.is_none(), "{:?}", done[3]);
    assert_eq!(std::fs::read(remote.join("renamed/site/index.html")).unwrap(), b"<h1>hi</h1>");

    // recursive delete
    m.sftp_remove(&id, &r("renamed")).await.unwrap();
    assert!(!remote.join("renamed").exists());
    assert!(m.sftp_remove(&id, "/").await.is_err(), "must refuse to delete /");

    m.close(&id);
}

#[tokio::test(flavor = "multi_thread")]
async fn sftp_cancel_removes_partial_file() {
    let remote = tmpdir("remote-c");
    std::fs::write(remote.join("big.bin"), vec![7u8; 8_000_000]).unwrap();
    let port = start_server_at(remote.clone()).await;
    let sink = Arc::new(TransferSink::default());
    let m = Manager::new(sink.clone(), Arc::new(KnownHosts::load(tmpdir("cfg-c").join("kh.json"))));
    let lib = Library { folders: vec![], sessions: vec![ssh_cfg(port)] };
    let id = m.open_ssh(lib, "s1", HashMap::from([("s1".into(), "secret".into())]), 80, 24).unwrap();
    sink.wait_ready(&id).await;
    let local = tmpdir("local-c");
    let ids = m.sftp_download(&id, vec!["/big.bin".to_string()], local.clone()).await.unwrap();
    m.cancel_transfer(&ids[0]);
    let done = sink.wait_finished(1).await;
    assert_eq!(done[0].error.as_deref(), Some("cancelled"));
    assert!(!local.join("big.bin").exists(), "partial download should be removed");
}
