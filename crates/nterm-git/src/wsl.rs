//! Mapping WSL (Linux) paths to paths the host process can open.

use std::path::{Path, PathBuf};

/// Maps a pane's working directory to a path this process can access.
///
/// On Windows, a Linux absolute path from a WSL distro (`/home/me/src/app`
/// with `distro = Some("Ubuntu")`) becomes
/// `\\wsl.localhost\Ubuntu\home\me\src\app`, or `\\wsl$\Ubuntu\...` when
/// `\\wsl.localhost` is unavailable (older Windows builds). Paths under WSL's
/// drive mounts (`/mnt/c/...`) map straight to the drive (`C:\...`), which is
/// much faster than going through the WSL file server.
///
/// Windows paths (`C:\...`, UNC), relative paths, a `None` distro, and every
/// path on non-Windows hosts are returned unchanged.
pub fn host_path(path: &str, distro: Option<&str>) -> PathBuf {
    #[cfg(windows)]
    {
        if let (Some(distro), true) = (distro, path.starts_with('/')) {
            return PathBuf::from(linux_to_windows(path, &unc_root(distro)));
        }
    }
    let _ = distro;
    PathBuf::from(path)
}

/// Resolves a path stored inside a repository (a `gitdir:` line or a
/// `commondir` file) relative to `base`, the directory it was found in.
///
/// Linux absolute paths are mapped into the same WSL distro that `base` lives
/// in (inferred from its `\\wsl.localhost\<distro>` prefix), falling back to
/// `distro`.
pub(crate) fn resolve_stored_path(base: &Path, raw: &str, distro: Option<&str>) -> PathBuf {
    #[cfg(windows)]
    {
        if raw.starts_with('/') {
            return match base.to_str().and_then(wsl_unc_root) {
                Some(root) => PathBuf::from(linux_to_windows(raw, root)),
                None => host_path(raw, distro),
            };
        }
    }
    let _ = distro;
    // `join` replaces `base` when `raw` is absolute.
    base.join(raw)
}

/// The UNC root (`\\wsl.localhost\Ubuntu` or `\\wsl$\Ubuntu`) to reach `distro`.
#[cfg(windows)]
fn unc_root(distro: &str) -> String {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(root) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(distro) {
        return root.clone();
    }
    let candidates = [
        format!(r"\\wsl.localhost\{distro}"),
        format!(r"\\wsl$\{distro}"),
    ];
    match candidates
        .iter()
        .find(|root| Path::new(&format!(r"{root}\")).is_dir())
    {
        Some(root) => {
            cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(distro.to_owned(), root.clone());
            root.clone()
        }
        // Not reachable right now (distro stopped?): don't cache, try again later.
        None => candidates[0].clone(),
    }
}

/// Converts a Linux absolute path to a Windows path: `/mnt/<drive>/...` to
/// `<DRIVE>:\...`, anything else to `<unc_root>\...`.
#[cfg(any(windows, test))]
fn linux_to_windows(path: &str, unc_root: &str) -> String {
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if let ["mnt", drive, rest @ ..] = parts.as_slice()
        && drive.len() == 1
        && drive.as_bytes()[0].is_ascii_alphabetic()
    {
        return format!("{}:\\{}", drive.to_ascii_uppercase(), rest.join("\\"));
    }
    let mut out = unc_root.trim_end_matches('\\').to_owned();
    for part in &parts {
        out.push('\\');
        out.push_str(part);
    }
    if parts.is_empty() {
        out.push('\\');
    }
    out
}

/// Returns the `\\wsl.localhost\<distro>` or `\\wsl$\<distro>` prefix of a
/// Windows path, if it has one.
#[cfg(any(windows, test))]
fn wsl_unc_root(path: &str) -> Option<&str> {
    let rest = path.strip_prefix(r"\\")?;
    let (host, after_host) = rest.split_once('\\')?;
    if !(host.eq_ignore_ascii_case("wsl.localhost") || host == "wsl$") {
        return None;
    }
    let distro_len = after_host.find('\\').unwrap_or(after_host.len());
    if distro_len == 0 {
        return None;
    }
    Some(&path[..2 + host.len() + 1 + distro_len])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_paths_map_to_unc() {
        assert_eq!(
            linux_to_windows("/home/someone/src/app", r"\\wsl.localhost\Ubuntu"),
            r"\\wsl.localhost\Ubuntu\home\someone\src\app"
        );
        assert_eq!(
            linux_to_windows("/home/someone/src/app/", r"\\wsl$\Ubuntu"),
            r"\\wsl$\Ubuntu\home\someone\src\app"
        );
        assert_eq!(linux_to_windows("/", r"\\wsl$\Ubuntu"), r"\\wsl$\Ubuntu\");
    }

    #[test]
    fn drive_mounts_map_to_drives() {
        assert_eq!(
            linux_to_windows("/mnt/c/Users/me/proj", r"\\wsl.localhost\Ubuntu"),
            r"C:\Users\me\proj"
        );
        assert_eq!(linux_to_windows("/mnt/d", r"\\wsl$\Ubuntu"), r"D:\");
        // Not a drive letter: stays inside the distro.
        assert_eq!(
            linux_to_windows("/mnt/wsl/foo", r"\\wsl$\Ubuntu"),
            r"\\wsl$\Ubuntu\mnt\wsl\foo"
        );
    }

    #[test]
    fn detects_wsl_unc_root() {
        assert_eq!(
            wsl_unc_root(r"\\wsl.localhost\Ubuntu\home\me\.git"),
            Some(r"\\wsl.localhost\Ubuntu")
        );
        assert_eq!(
            wsl_unc_root(r"\\WSL.LOCALHOST\Debian"),
            Some(r"\\WSL.LOCALHOST\Debian")
        );
        assert_eq!(
            wsl_unc_root(r"\\wsl$\Ubuntu-22.04\x"),
            Some(r"\\wsl$\Ubuntu-22.04")
        );
        assert_eq!(wsl_unc_root(r"\\server\share\x"), None);
        assert_eq!(wsl_unc_root(r"C:\Users"), None);
        assert_eq!(wsl_unc_root(r"\\wsl$\"), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn host_path_is_identity_off_windows() {
        assert_eq!(
            host_path("/home/me", Some("Ubuntu")),
            PathBuf::from("/home/me")
        );
        assert_eq!(host_path("/home/me", None), PathBuf::from("/home/me"));
    }

    #[test]
    fn stored_paths_resolve_relative_to_base() {
        let base = Path::new("/repo/.git/worktrees/feature");
        assert_eq!(resolve_stored_path(base, "../..", None), base.join("../.."));
        #[cfg(not(windows))]
        assert_eq!(
            resolve_stored_path(base, "/elsewhere/.git", Some("Ubuntu")),
            PathBuf::from("/elsewhere/.git")
        );
    }
}
