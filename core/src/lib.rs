//! hubterm-core: UI-independent session logic (saved sessions, local PTY shells, SSH).
pub mod autobackup;
pub mod bitwarden;
pub mod grants;
pub mod keys;
pub mod manager;
pub mod mobaxterm;
pub mod rdp;
pub mod sftp;
pub mod shells;
pub mod store;
pub mod tunnels;

pub use manager::{HostKeyPrompt, Manager, Sink, TunnelGuard};
pub use sftp::{RemoteEntry, TransferEvent};
pub use shells::ShellInfo;
pub use tunnels::{TunnelConfig, TunnelKind, TunnelStatus};
pub use store::{KnownHost, AuthMethod, KnownHosts, Library, SessionConfig, SessionKind};
