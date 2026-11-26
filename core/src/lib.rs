//! hubterm-core: UI-independent session logic (saved sessions, local PTY shells, SSH).
pub mod manager;
pub mod shells;
pub mod store;

pub use manager::{Manager, Sink};
pub use shells::ShellInfo;
pub use store::{AuthMethod, KnownHosts, Library, SessionConfig, SessionKind};
