use serde::Serialize;
use std::path::Path;

#[derive(Serialize, Clone, Debug)]
pub struct ShellInfo {
    pub id: String,
    pub name: String,
    pub program: String,
    pub args: Vec<String>,
}

fn on_path(name: &str) -> Option<String> {
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        // Relative PATH entries (".", "bin") would resolve against HubTerm's current folder —
        // for a portable exe often Downloads, where files from servers land.
        if !dir.is_absolute() {
            continue;
        }
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

fn shell(id: &str, name: &str, program: &str, args: &[&str]) -> ShellInfo {
    ShellInfo {
        id: id.into(),
        name: name.into(),
        program: program.into(),
        args: args.iter().map(|s| s.to_string()).collect(),
    }
}

/// Detects local shells that can be opened in a tab.
pub fn detect() -> Vec<ShellInfo> {
    let mut out = Vec::new();
    if cfg!(windows) {
        if let Some(p) = on_path("pwsh.exe") {
            out.push(shell("pwsh", "PowerShell 7", &p, &[]));
        }
        let sys32 = std::path::PathBuf::from(std::env::var("SystemRoot").ok().filter(|r| Path::new(r).is_absolute()).unwrap_or_else(|| r"C:\Windows".into())).join("System32");
        let ps = sys32.join(r"WindowsPowerShell\v1.0\powershell.exe");
        if ps.exists() {
            out.push(shell("powershell", "Windows PowerShell", &ps.to_string_lossy(), &[]));
        }
        out.push(shell("cmd", "Command Prompt", &sys32.join("cmd.exe").to_string_lossy(), &[]));
        let wsl = sys32.join("wsl.exe");
        if wsl.exists() {
            out.push(shell("wsl", "WSL (default distro)", &wsl.to_string_lossy(), &[]));
        }
        for base in [r"C:\Program Files\Git\bin\bash.exe", r"C:\Program Files (x86)\Git\bin\bash.exe"] {
            if Path::new(base).exists() {
                out.push(shell("gitbash", "Git Bash", base, &["--login", "-i"]));
                break;
            }
        }
    } else {
        if let Ok(sh) = std::env::var("SHELL") {
            if Path::new(&sh).exists() {
                out.push(shell("default", "Default shell", &sh, &["-l"]));
            }
        }
        for (id, path) in [("bash", "/bin/bash"), ("zsh", "/bin/zsh"), ("sh", "/bin/sh")] {
            if Path::new(path).exists() {
                out.push(shell(id, id, path, &[]));
            }
        }
    }
    out
}
