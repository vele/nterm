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

/// Wraps whatever prompt PowerShell ends up with (the user's profile, oh-my-posh…)
/// so it also reports the current directory to nterm (OSC 9;9, which drives the
/// git status) and marks each prompt and the last command's exit code (OSC 133),
/// handing `$?` on to the wrapped prompt. Runs after the profile, via -NoExit.
pub const POWERSHELL_PROMPT_HOOK: &str = r#"if (-not $global:__nterm) { $global:__nterm = $function:prompt; $global:__nterm_h = $null; function global:prompt { $ok = $?; $code = $global:LASTEXITCODE; $e = [char]27; $b = [char]7; $h = (Get-History -Count 1).Id; $d = ''; if ($null -ne $global:__nterm_h -and $h -ne $global:__nterm_h) { $d = if ($ok) { ';0' } elseif ($code -and $code -ne $global:__nterm_c) { ";$code" } else { ';1' } }; $global:__nterm_c = $code; $global:__nterm_h = if ($null -eq $h) { 0 } else { $h }; $p = $executionContext.SessionState.Path.CurrentLocation; $cwd = if ($p.Provider.Name -eq 'FileSystem') { "$e]9;9;`"$($p.ProviderPath)`"$e\" } else { '' }; if (-not $ok) { Write-Error '' -ErrorAction Ignore }; $o = & $global:__nterm; "$e]133;D$d$b$e]133;A$b$cwd$o$e]133;B$b" } }"#;

/// A PowerShell profile with the prompt hook, passed as -EncodedCommand (base64
/// of UTF-16LE) so no quoting can break it.
#[cfg_attr(not(windows), allow(dead_code))]
fn powershell(name: &str, exe: String) -> Profile {
    let utf16: Vec<u8> = POWERSHELL_PROMPT_HOOK.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let encoded = base64(&utf16);
    profile(name, exe, &["-NoLogo", "-NoExit", "-EncodedCommand", &encoded], ProfileKind::PowerShell)
}

fn base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, &b)| n | (b as u32) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= chunk.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

pub(crate) fn fallback_profile() -> Profile {
    if cfg!(windows) {
        profile("cmd", "cmd.exe", &[], ProfileKind::Cmd)
    } else {
        // Apps started from the macOS Finder may have no $SHELL.
        let default = if cfg!(target_os = "macos") { "/bin/zsh" } else { "/bin/sh" };
        let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| default.into());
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
        out.push(powershell("PowerShell", pwsh));
    }
    out.push(powershell("Windows PowerShell", "powershell.exe".into()));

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
    fn base64_matches_the_standard() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        let p = powershell("PowerShell", "pwsh.exe".into());
        assert_eq!(p.args[..3], ["-NoLogo", "-NoExit", "-EncodedCommand"]);
    }

    #[test]
    fn parses_utf16_wsl_list() {
        let text = "Ubuntu-24.04\r\ndocker-desktop\r\nDebian\r\n";
        let raw: Vec<u8> = text.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        assert_eq!(parse_wsl_list(&raw), vec!["Ubuntu-24.04", "Debian"]);
    }
}
