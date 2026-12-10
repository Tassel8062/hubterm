//! The menu you get when right-clicking HubTerm on the taskbar (a Windows "jump list"):
//! recently used sessions plus a few quick tasks. Each entry starts HubTerm with an argument;
//! a running HubTerm receives it instead (single instance) and acts on it.

use serde::Serialize;
use std::path::{Path, PathBuf};

/// What a jump-list click (or a command-line argument) asks HubTerm to do.
#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum LaunchAction {
    Session { id: String },
    LocalShell,
    NewSession,
    QuickConnect,
    Settings,
}

const SESSION_ARG: &str = "--hubterm-session=";

/// Reads the first HubTerm action from command-line arguments (unknown ones are ignored).
pub fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Option<LaunchAction> {
    for a in args {
        let a = a.trim();
        if let Some(id) = a.strip_prefix(SESSION_ARG) {
            if valid_id(id) {
                return Some(LaunchAction::Session { id: id.to_string() });
            }
            continue;
        }
        match a {
            "--hubterm-local" => return Some(LaunchAction::LocalShell),
            "--hubterm-new-session" => return Some(LaunchAction::NewSession),
            "--hubterm-quick-connect" => return Some(LaunchAction::QuickConnect),
            "--hubterm-settings" => return Some(LaunchAction::Settings),
            _ => {}
        }
    }
    None
}

/// Session ids are UUIDs; anything else never goes on (or comes in from) a command line.
fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub struct Entry {
    pub title: String,
    pub description: String,
    pub args: String,
    /// Icon file and index; None = HubTerm's own icon.
    pub icon: Option<(PathBuf, i32)>,
}

pub struct RecentSession {
    pub id: String,
    pub name: String,
    pub detail: String,
    pub rdp: bool,
}

fn system32(file: &str) -> PathBuf {
    let root = std::env::var("SystemRoot").ok().filter(|r| Path::new(r).is_absolute()).unwrap_or_else(|| r"C:\Windows".into());
    PathBuf::from(root).join("System32").join(file)
}

pub fn entries(recent: &[RecentSession]) -> (Vec<Entry>, Vec<Entry>) {
    let tasks = vec![
        Entry { title: "New local shell".into(), description: "Open your default shell in a new tab".into(), args: "--hubterm-local".into(), icon: Some((system32("cmd.exe"), 0)) },
        Entry { title: "New session…".into(), description: "Add a saved SSH or Remote Desktop session".into(), args: "--hubterm-new-session".into(), icon: None },
        Entry { title: "Quick connect…".into(), description: "Connect to user@host".into(), args: "--hubterm-quick-connect".into(), icon: None },
        Entry { title: "Settings".into(), description: "HubTerm settings".into(), args: "--hubterm-settings".into(), icon: None },
    ];
    let recent = recent
        .iter()
        .filter(|r| valid_id(&r.id))
        .map(|r| {
            let clean_title: String = r.name.chars().filter(|c| !c.is_control()).take(80).collect();
            let clean_detail: String = r.detail.chars().filter(|c| !c.is_control()).take(120).collect();
            let title = if clean_title.trim().is_empty() {
                if clean_detail.trim().is_empty() { "Session".into() } else { clean_detail.clone() }
            } else {
                clean_title
            };
            Entry {
                title,
                description: clean_detail,
                args: format!("{SESSION_ARG}{}", r.id),
                icon: r.rdp.then(|| (system32("mstsc.exe"), 0)),
            }
        })
        .collect();
    (tasks, recent)
}

static JUMPLIST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Rebuilds the taskbar menu on a background thread (COM calls can take a moment).
pub fn update(recent: Vec<RecentSession>) {
    std::thread::spawn(move || {
        let _guard = JUMPLIST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(exe) = std::env::current_exe() else { return };
        let (tasks, recent) = entries(&recent);
        imp::apply(&exe, &tasks, &recent);
    });
}

#[cfg(windows)]
mod imp {
    use super::Entry;
    use std::path::Path;
    use windows::core::{Interface, HSTRING};
    use windows::Win32::Storage::EnhancedStorage::PKEY_Title;
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::Common::{IObjectArray, IObjectCollection};
    use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
    use windows::Win32::UI::Shell::{DestinationList, EnumerableObjectCollection, ICustomDestinationList, IShellLinkW, ShellLink};

    pub fn apply(exe: &Path, tasks: &[Entry], recent: &[Entry]) {
        unsafe {
            let inited = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
            let _ = build(exe, tasks, recent);
            if inited {
                CoUninitialize();
            }
        }
    }

    unsafe fn build(exe: &Path, tasks: &[Entry], recent: &[Entry]) -> windows::core::Result<()> {
        let list: ICustomDestinationList = CoCreateInstance(&DestinationList, None, CLSCTX_INPROC_SERVER)?;
        let mut slots = 0u32;
        let removed: IObjectArray = list.BeginList(&mut slots)?;
        // Entries the person removed from the menu must not be put back (Windows refuses the list).
        let removed_args = args_of(&removed);
        let room = (slots as usize).saturating_sub(tasks.len()).max(1);
        let keep: Vec<&Entry> = recent.iter().filter(|e| !removed_args.contains(&e.args)).take(room).collect();
        if !keep.is_empty() {
            let col: IObjectCollection = CoCreateInstance(&EnumerableObjectCollection, None, CLSCTX_INPROC_SERVER)?;
            for e in keep {
                col.AddObject(&link(exe, e)?)?;
            }
            list.AppendCategory(&HSTRING::from("Recent sessions"), &col.cast::<IObjectArray>()?)?;
        }
        let col: IObjectCollection = CoCreateInstance(&EnumerableObjectCollection, None, CLSCTX_INPROC_SERVER)?;
        for e in tasks {
            col.AddObject(&link(exe, e)?)?;
        }
        list.AddUserTasks(&col.cast::<IObjectArray>()?)?;
        list.CommitList()
    }

    unsafe fn link(exe: &Path, e: &Entry) -> windows::core::Result<IShellLinkW> {
        let l: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        let exe_s = exe.to_string_lossy().to_string();
        l.SetPath(&HSTRING::from(exe_s.as_str()))?;
        l.SetArguments(&HSTRING::from(e.args.as_str()))?;
        l.SetDescription(&HSTRING::from(e.description.as_str()))?;
        match &e.icon {
            Some((file, idx)) if file.exists() => l.SetIconLocation(&HSTRING::from(file.to_string_lossy().as_ref()), *idx)?,
            _ => l.SetIconLocation(&HSTRING::from(exe_s.as_str()), 0)?,
        }
        let store: IPropertyStore = l.cast()?;
        let title = PROPVARIANT::from(e.title.as_str());
        store.SetValue(&PKEY_Title, &title)?;
        store.Commit()?;
        Ok(l)
    }

    unsafe fn args_of(arr: &IObjectArray) -> Vec<String> {
        let mut out = vec![];
        for i in 0..arr.GetCount().unwrap_or(0) {
            if let Ok(l) = arr.GetAt::<IShellLinkW>(i) {
                let mut buf = [0u16; 1024];
                if l.GetArguments(&mut buf).is_ok() {
                    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                    out.push(String::from_utf16_lossy(&buf[..n]));
                }
            }
        }
        out
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn apply(_exe: &std::path::Path, _tasks: &[super::Entry], _recent: &[super::Entry]) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_arguments() {
        let a = |v: &[&str]| parse_args(v.iter().map(|s| s.to_string()));
        assert_eq!(a(&["hubterm.exe", "--hubterm-session=3f2a-11"]), Some(LaunchAction::Session { id: "3f2a-11".into() }));
        assert_eq!(a(&["hubterm.exe", "--hubterm-local"]), Some(LaunchAction::LocalShell));
        assert_eq!(a(&["hubterm.exe", "--hubterm-session=a\" --evil"]), None);
        assert_eq!(a(&["hubterm.exe"]), None);
        let (_, recent) = entries(&[RecentSession { id: "x\"y".into(), name: "bad".into(), detail: "".into(), rdp: false }, RecentSession { id: "ok-1".into(), name: "QNAP\nNAS".into(), detail: "xswan@nas".into(), rdp: true }]);
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].title, "QNAPNAS");
        assert_eq!(recent[0].args, "--hubterm-session=ok-1");
    }
}
