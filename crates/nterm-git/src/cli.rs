//! Running `git` itself, for the git side panel: inside the pane's WSL distro
//! when it has one, else the host's git. No console window flashes up.

use std::process::Command;

/// Run `git <args>` in `cwd` (a path as the pane's shell sees it); stdout on
/// success, stderr (or the spawn error) otherwise.
pub fn run(cwd: &str, distro: Option<&str>, args: &[&str]) -> Result<String, String> {
    let via_wsl = in_wsl(cwd, distro);
    match exec(cwd, distro, args, via_wsl) {
        // No git for Windows: WSL's git reads Windows paths too (wsl --cd C:\...).
        Err(Spawn::NotFound) if cfg!(windows) && !via_wsl => exec(cwd, None, args, true).map_err(Spawn::message),
        r => r.map_err(Spawn::message),
    }
}

/// The program and arguments that run `git <args>` in `cwd`, for a pane that shows
/// it: no shell sees them, so nothing in them needs quoting.
pub fn command(cwd: &str, distro: Option<&str>, args: &[&str]) -> (String, Vec<String>) {
    let no_git = || !std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("git.exe").is_file()));
    let via_wsl = in_wsl(cwd, distro) || (cfg!(windows) && no_git());
    let (program, args) = argv(cwd, distro, args, via_wsl);
    (program.into(), args)
}

/// A Linux path on Windows can only be WSL's, even without a known distro.
fn in_wsl(cwd: &str, distro: Option<&str>) -> bool {
    cfg!(windows) && (distro.is_some() || cwd.starts_with('/'))
}

fn argv(cwd: &str, distro: Option<&str>, args: &[&str], via_wsl: bool) -> (&'static str, Vec<String>) {
    let mut out = Vec::new();
    let program = if via_wsl {
        if let Some(d) = distro.filter(|d| !d.is_empty()) {
            out.extend(["-d", d]);
        }
        out.extend(["--cd", cwd, "--exec", "git"]);
        "wsl.exe"
    } else {
        out.extend(["-C", cwd]);
        "git"
    };
    out.extend(args);
    (program, out.into_iter().map(str::to_string).collect())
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
    let (program, argv) = argv(cwd, distro, args, via_wsl);
    let mut cmd = Command::new(program);
    cmd.args(argv);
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
    /// From the root of the working tree ([`Snapshot::root`]), a folder with a / at the end.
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
    /// The branch has no commit yet.
    pub unborn: bool,
    /// The root of the working tree as git spells it, read only when something changed.
    pub root: Option<String>,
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
            let unborn = names.strip_prefix("No commits yet on ");
            snap.unborn = unborn.is_some();
            let names = unborn.unwrap_or(names);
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
            // Renames: "R  old -> new" shows the new name. A name with a space in it is
            // in quotes, so an arrow outside them is git's.
            let old = if line[..2].contains(['R', 'C']) { name_len(path) } else { path.len() };
            let path = path[old..].strip_prefix(" -> ").unwrap_or(path);
            snap.changes.push(Change { code: line[..2].to_string(), path: unquote(path) });
        }
    }
}

/// How long the first of two names around a " -> " is.
fn name_len(names: &str) -> usize {
    if !names.starts_with('"') {
        return names.find(" -> ").unwrap_or(names.len());
    }
    let mut escaped = false;
    let end = names.bytes().skip(1).position(|b| {
        let end = b == b'"' && !escaped;
        escaped = b == b'\\' && !escaped;
        end
    });
    end.map_or(names.len(), |i| i + 2)
}

/// A path as git prints it: in quotes and escaped like a C string if it has spaces,
/// quotes, control characters or anything beyond ASCII.
fn unquote(path: &str) -> String {
    let Some(inner) = path.strip_prefix('"').and_then(|p| p.strip_suffix('"')) else { return path.to_string() };
    let mut out: Vec<u8> = Vec::new();
    let mut bytes = inner.bytes().peekable();
    while let Some(b) = bytes.next() {
        if b != b'\\' {
            out.push(b);
            continue;
        }
        match bytes.next() {
            Some(d @ b'0'..=b'7') => {
                let mut n = u32::from(d - b'0');
                for _ in 0..2 {
                    if let Some(d) = bytes.next_if(|d| (b'0'..=b'7').contains(d)) {
                        n = n * 8 + u32::from(d - b'0');
                    }
                }
                out.push(n as u8);
            }
            Some(b'n') => out.push(b'\n'),
            Some(b't') => out.push(b'\t'),
            Some(b'r') => out.push(b'\r'),
            Some(b'a') => out.push(7),
            Some(b'b') => out.push(8),
            Some(b'v') => out.push(11),
            Some(b'f') => out.push(12),
            Some(c) => out.push(c),
            None => {}
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Read everything the panel shows (a few quick git calls).
pub fn snapshot(cwd: &str, distro: Option<&str>) -> Result<Snapshot, String> {
    let mut snap = Snapshot::default();
    parse_status(&run(cwd, distro, &["status", "--porcelain=v1", "-b", "--untracked-files=normal"])?, &mut snap);
    if !snap.changes.is_empty() {
        snap.root = run(cwd, distro, &["rev-parse", "--show-toplevel"]).ok().map(|r| r.trim_end_matches(['\r', '\n']).to_string()).filter(|r| !r.is_empty());
    }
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
        assert_eq!((s.branch.as_str(), s.upstream, s.unborn), ("dev", None, true));
    }

    #[test]
    fn parses_quoted_paths() {
        let mut s = Snapshot::default();
        let text = [
            r#"?? "my file.txt""#,
            r#" M "say \"hi\" \\ a\tb""#,
            r#" M "\320\226.txt""#,
            r#"R  "old name" -> new"#,
            r#"R  old -> "new -> name""#,
            r#"R  "a \" -> b" -> "c \" -> d""#,
            r#" M "a -> b""#,
        ];
        parse_status(&text.join("\n"), &mut s);
        let paths: Vec<&str> = s.changes.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(paths, ["my file.txt", "say \"hi\" \\ a\tb", "Ж.txt", "new", "new -> name", "c \" -> d", "a -> b"]);
    }

    #[test]
    fn commands_for_a_pane() {
        let args = ["diff", "HEAD", "--", "it's \"a\" $file"];
        let (program, inside) = argv("/src/my repo", Some("Ubuntu"), &args, true);
        assert_eq!((program, inside.join("|")), ("wsl.exe", r#"-d|Ubuntu|--cd|/src/my repo|--exec|git|diff|HEAD|--|it's "a" $file"#.into()));
        let (program, host) = argv(r"C:\src", None, &args, false);
        assert_eq!((program, host.join("|")), ("git", r#"-C|C:\src|diff|HEAD|--|it's "a" $file"#.into()));
    }

    /// What git itself says about awkward names reaches the diff as it is.
    #[test]
    fn reads_and_diffs_awkward_names() {
        let dir = crate::repo::tests::TempDir::new();
        let root = dir.path().join("a repo");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let cwd = root.to_str().unwrap();
        let git = |args: &[&str]| run(cwd, None, args).unwrap();
        git(&["init", "-q"]);
        let names: &[&str] = if cfg!(windows) { &["it's $HOME.txt", "Ж [a].txt"] } else { &["it's $HOME.txt", "Ж [a].txt", "say \"hi\" -> *.txt", ":(top)x"] };
        for n in names {
            std::fs::write(root.join(n), "one\n").unwrap();
        }
        git(&["add", "-A"]);
        git(&["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "commit", "-qm", "x"]);
        for n in names {
            std::fs::write(root.join(n), "two\n").unwrap();
        }
        // From a folder of it, where the paths still count from the root.
        let snap = snapshot(root.join("sub").to_str().unwrap(), None).unwrap();
        let mut paths: Vec<&str> = snap.changes.iter().map(|c| c.path.as_str()).collect();
        paths.sort();
        let mut want = names.to_vec();
        want.sort();
        assert_eq!(paths, want);
        for n in names {
            let (program, args) = command(snap.root.as_deref().unwrap(), None, &["--literal-pathspecs", "diff", "HEAD", "--", n]);
            let out = std::process::Command::new(program).args(args).output().unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            assert_eq!((out.status.success(), text.matches("\n+two").count()), (true, 1), "{n}: {text}");
        }
    }
}
