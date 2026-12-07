//! Running `git` itself, for the git side panel: inside the pane's WSL distro
//! when it has one, else the host's git. No console window flashes up.

use std::process::Command;

/// Run `git <args>` in `cwd` (a path as the pane's shell sees it); stdout on
/// success, stderr (or the spawn error) otherwise.
pub fn run(cwd: &str, distro: Option<&str>, args: &[&str]) -> Result<String, String> {
    // A Linux path on Windows can only be WSL's, even without a known distro.
    let via_wsl = cfg!(windows) && (distro.is_some() || cwd.starts_with('/'));
    match exec(cwd, distro, args, via_wsl) {
        // No git for Windows: WSL's git reads Windows paths too (wsl --cd C:\...).
        Err(Spawn::NotFound) if cfg!(windows) && !via_wsl => exec(cwd, None, args, true).map_err(Spawn::message),
        r => r.map_err(Spawn::message),
    }
}

enum Spawn {
    NotFound,
    Failed(String),
}

impl Spawn {
    fn message(self) -> String {
        match self {
            Spawn::NotFound => "git isn't installed".into(),
            Spawn::Failed(m) => m,
        }
    }
}

fn exec(cwd: &str, distro: Option<&str>, args: &[&str], via_wsl: bool) -> Result<String, Spawn> {
    let mut cmd = if via_wsl {
        let mut c = Command::new("wsl.exe");
        if let Some(d) = distro.filter(|d| !d.is_empty()) {
            c.args(["-d", d]);
        }
        c.args(["--cd", cwd, "--exec", "git"]).args(args);
        c
    } else {
        let mut c = Command::new("git");
        c.arg("-C").arg(cwd).args(args);
        c
    };
    cmd.env("GIT_TERMINAL_PROMPT", "0").env("GIT_OPTIONAL_LOCKS", "0");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { Spawn::NotFound } else { Spawn::Failed(format!("running git: {e}")) })?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        log::info!("git {} in {cwd} ({}): {err}", args.first().unwrap_or(&""), distro.unwrap_or(if via_wsl { "default WSL" } else { "host" }));
        Err(Spawn::Failed(if err.is_empty() { format!("git exited with {}", out.status) } else { err }))
    }
}

/// One changed file from `git status --porcelain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// Two-letter status, e.g. " M", "A ", "??".
    pub code: String,
    pub path: String,
}

/// What the git panel shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// `## main...origin/main [ahead 1]` parsed: branch, upstream, ahead, behind.
    pub branch: String,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub changes: Vec<Change>,
    /// (short sha, subject, relative date)
    pub commits: Vec<(String, String, String)>,
    /// Local branches, most recently committed first.
    pub branches: Vec<String>,
    pub stashes: usize,
}

/// Parse `git status --porcelain=v1 -b`.
pub fn parse_status(text: &str, snap: &mut Snapshot) {
    for line in text.lines() {
        if let Some(head) = line.strip_prefix("## ") {
            let (names, counts) = match head.find(" [") {
                Some(i) => (&head[..i], &head[i + 2..head.len().saturating_sub(1)]),
                None => (head, ""),
            };
            let names = names.strip_prefix("No commits yet on ").unwrap_or(names);
            match names.split_once("...") {
                Some((b, u)) => {
                    snap.branch = b.to_string();
                    snap.upstream = Some(u.to_string());
                }
                None => snap.branch = names.to_string(),
            }
            for part in counts.split(", ") {
                if let Some(n) = part.strip_prefix("ahead ") {
                    snap.ahead = n.parse().unwrap_or(0);
                } else if let Some(n) = part.strip_prefix("behind ") {
                    snap.behind = n.parse().unwrap_or(0);
                }
            }
        } else if line.len() > 3 {
            let path = &line[3..];
            // Renames: "R  old -> new" shows the new name.
            let path = path.rsplit(" -> ").next().unwrap_or(path).trim_matches('"');
            snap.changes.push(Change { code: line[..2].to_string(), path: path.to_string() });
        }
    }
}

/// Read everything the panel shows (four quick git calls).
pub fn snapshot(cwd: &str, distro: Option<&str>) -> Result<Snapshot, String> {
    let mut snap = Snapshot::default();
    parse_status(&run(cwd, distro, &["status", "--porcelain=v1", "-b", "--untracked-files=normal"])?, &mut snap);
    if let Ok(log) = run(cwd, distro, &["log", "-n", "12", "--format=%h%x09%s%x09%cr"]) {
        snap.commits = log
            .lines()
            .filter_map(|l| {
                let mut it = l.splitn(3, '\t');
                Some((it.next()?.to_string(), it.next()?.to_string(), it.next().unwrap_or("").to_string()))
            })
            .collect();
    }
    if let Ok(b) = run(cwd, distro, &["for-each-ref", "--sort=-committerdate", "--count=10", "--format=%(refname:short)", "refs/heads"]) {
        snap.branches = b.lines().map(str::to_string).collect();
    }
    if let Ok(s) = run(cwd, distro, &["stash", "list"]) {
        snap.stashes = s.lines().count();
    }
    Ok(snap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_status() {
        let mut s = Snapshot::default();
        parse_status("## main...origin/main [ahead 2, behind 1]\n M src/app.rs\nR  a.rs -> b.rs\n?? new file.txt\n", &mut s);
        assert_eq!((s.branch.as_str(), s.upstream.as_deref(), s.ahead, s.behind), ("main", Some("origin/main"), 2, 1));
        assert_eq!(s.changes.len(), 3);
        assert_eq!(s.changes[1].path, "b.rs");
        assert_eq!(s.changes[2], Change { code: "??".into(), path: "new file.txt".into() });
        let mut s = Snapshot::default();
        parse_status("## No commits yet on dev\n", &mut s);
        assert_eq!((s.branch.as_str(), s.upstream), ("dev", None));
    }
}
