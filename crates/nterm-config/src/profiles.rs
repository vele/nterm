//! Find the shells installed on this machine.

use crate::{Profile, ProfileKind};

fn profile(name: &str, command: impl Into<String>, args: &[&str], kind: ProfileKind) -> Profile {
    Profile {
        name: name.into(),
        command: command.into(),
        args: args.iter().map(|s| s.to_string()).collect(),
        kind,
        ..Default::default()
    }
}

pub(crate) fn fallback_profile() -> Profile {
    if cfg!(windows) {
        profile("cmd", "cmd.exe", &[], ProfileKind::Cmd)
    } else {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
        profile("shell", shell, &["-l"], ProfileKind::Unix)
    }
}

#[cfg(windows)]
pub fn detect_profiles() -> Vec<Profile> {
    use std::path::Path;

    let mut out = Vec::new();

    if let Some(pwsh) = find_in_path("pwsh.exe")
        .or_else(|| existing(r"C:\Program Files\PowerShell\7\pwsh.exe"))
    {
        out.push(profile("PowerShell", pwsh, &["-NoLogo"], ProfileKind::PowerShell));
    }
    out.push(profile("Windows PowerShell", "powershell.exe", &["-NoLogo"], ProfileKind::PowerShell));

    // WSL distros come right after PowerShell: they're the main reason to use nterm.
    out.extend(wsl_distros().into_iter().map(|d| {
        profile(&d, "wsl.exe", &["-d", &d, "--cd", "~"], ProfileKind::Wsl)
    }));

    let git_bash = [r"C:\Program Files\Git\bin\bash.exe", r"C:\Program Files (x86)\Git\bin\bash.exe"]
        .into_iter()
        .find(|p| Path::new(p).exists());
    if let Some(bash) = git_bash {
        out.push(profile("Git Bash", bash, &["--login", "-i"], ProfileKind::GitBash));
    }

    out.push(profile("cmd", "cmd.exe", &[], ProfileKind::Cmd));
    out
}

#[cfg(windows)]
fn existing(p: &str) -> Option<String> {
    std::path::Path::new(p).exists().then(|| p.to_string())
}

#[cfg(windows)]
fn find_in_path(exe: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(exe))
        .find(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
}

/// Installed WSL distros, minus the internal ones container runtimes create.
#[cfg(windows)]
pub fn wsl_distros() -> Vec<String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let Ok(output) = std::process::Command::new("wsl.exe")
        .args(["--list", "--quiet"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    else {
        return Vec::new();
    };
    parse_wsl_list(&output.stdout)
}

/// `wsl.exe --list` prints UTF-16LE.
#[cfg_attr(not(windows), allow(dead_code))]
fn parse_wsl_list(raw: &[u8]) -> Vec<String> {
    let utf16: Vec<u16> = raw.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    String::from_utf16_lossy(&utf16)
        .lines()
        .map(|l| l.trim().trim_matches('\0').to_string())
        .filter(|l| !l.is_empty())
        .filter(|l| !l.starts_with("docker-desktop") && !l.starts_with("kiri") && !l.starts_with("rancher-desktop"))
        .collect()
}

#[cfg(not(windows))]
pub fn detect_profiles() -> Vec<Profile> {
    vec![fallback_profile()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_utf16_wsl_list() {
        let text = "Ubuntu-24.04\r\ndocker-desktop\r\nDebian\r\n";
        let raw: Vec<u8> = text.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        assert_eq!(parse_wsl_list(&raw), vec!["Ubuntu-24.04", "Debian"]);
    }
}
