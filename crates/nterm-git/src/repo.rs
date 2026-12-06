//! Reading repository state straight from the `.git` directory.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::config::GitConfig;
use crate::remote::parse_github_url;
use crate::wsl::{host_path, resolve_stored_path};
use crate::{GitHubRepo, Head};

/// How many `ref: ` indirections to follow before giving up.
const MAX_SYMREF_DEPTH: usize = 5;

/// Local state of a repository, read from the filesystem without running git.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalRepo {
    /// Root of the working tree.
    pub root: PathBuf,
    /// The repository's git directory (`.git`, or `.git/worktrees/<name>` for a
    /// linked worktree, or `.git/modules/<name>` for a submodule).
    pub git_dir: PathBuf,
    /// Directory holding refs, `packed-refs` and `config`; differs from
    /// `git_dir` for linked worktrees.
    pub common_dir: PathBuf,
    /// Display name: the working tree's directory name.
    pub name: String,
    /// What `HEAD` points at.
    pub head: Head,
    /// Full commit id of `HEAD`; `None` on a branch without commits.
    pub head_sha: Option<String>,
    /// The `origin` remote, when it is hosted on GitHub.
    pub remote: Option<GitHubRepo>,
    /// The `upstream` remote, when it is hosted on GitHub and differs from
    /// `origin` (the usual layout when `origin` is a fork).
    pub upstream_remote: Option<GitHubRepo>,
    /// Name of the current branch on `origin`: the `branch.<name>.merge` target
    /// when configured, else the local name. `None` when detached.
    pub remote_branch: Option<String>,
    /// Commit id of `refs/remotes/origin/<remote_branch>`, i.e. what was last
    /// pushed or fetched.
    pub remote_sha: Option<String>,
}

/// Where a repository lives on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Location {
    pub root: PathBuf,
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
}

/// Reads the state of the repository containing `cwd`, a pane's working
/// directory as reported by its shell. `distro` names the WSL distro `cwd`
/// belongs to (see [`host_path`]).
///
/// Returns `None` when `cwd` is not inside a git working tree or the
/// repository can't be read. This touches the filesystem only (a few `stat`s
/// and small file reads) and never spawns `git`.
pub fn read_local(cwd: &str, distro: Option<&str>) -> Option<LocalRepo> {
    let start = host_path(cwd, distro);
    let loc = discover(&start, distro)?;
    read_location(loc).ok()
}

/// Walks up from `start` to the nearest directory containing `.git`.
pub(crate) fn discover(start: &Path, distro: Option<&str>) -> Option<Location> {
    for dir in start.ancestors() {
        let dot_git = dir.join(".git");
        let Ok(meta) = fs::metadata(&dot_git) else {
            continue;
        };
        let git_dir = if meta.is_dir() {
            // Not a repository unless it has a HEAD; keep looking further up.
            if !dot_git.join("HEAD").is_file() {
                continue;
            }
            dot_git
        } else if meta.is_file() {
            // A broken `.git` file makes git fail rather than look further up.
            read_gitdir_file(&dot_git, dir, distro).filter(|d| d.join("HEAD").is_file())?
        } else {
            continue;
        };
        let common_dir = match read_trimmed(&git_dir.join("commondir")) {
            Ok(raw) if !raw.is_empty() => normalize(&resolve_stored_path(&git_dir, &raw, distro)),
            _ => git_dir.clone(),
        };
        return Some(Location {
            root: dir.to_path_buf(),
            git_dir,
            common_dir,
        });
    }
    None
}

/// Parses a `.git` file (`gitdir: <path>`), as used by linked worktrees and
/// submodules.
fn read_gitdir_file(dot_git: &Path, dir: &Path, distro: Option<&str>) -> Option<PathBuf> {
    let text = read_trimmed(dot_git).ok()?;
    let raw = text.lines().next()?.strip_prefix("gitdir:")?.trim();
    if raw.is_empty() {
        return None;
    }
    Some(normalize(&resolve_stored_path(dir, raw, distro)))
}

fn read_location(loc: Location) -> io::Result<LocalRepo> {
    let (head, head_sha) = read_head(&loc)?;
    let config = fs::read_to_string(loc.common_dir.join("config"))
        .map(|text| GitConfig::parse(&text))
        .unwrap_or_default();

    let github_remote = |name: &str| {
        config
            .get("remote", Some(name), "url")
            .and_then(parse_github_url)
    };
    let remote = github_remote("origin");
    let upstream_remote = github_remote("upstream").filter(|up| Some(up) != remote.as_ref());

    let remote_branch = match &head {
        Head::Branch(branch) => Some(
            config
                .get("branch", Some(branch), "merge")
                .map(|merge| merge.strip_prefix("refs/heads/").unwrap_or(merge))
                .filter(|merge| !merge.is_empty())
                .unwrap_or(branch)
                .to_owned(),
        ),
        Head::Detached(_) => None,
    };
    let remote_sha = remote_branch
        .as_ref()
        .and_then(|b| resolve_ref(&loc, &format!("refs/remotes/origin/{b}")));

    let name = loc
        .root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| loc.root.display().to_string());

    Ok(LocalRepo {
        root: loc.root,
        git_dir: loc.git_dir,
        common_dir: loc.common_dir,
        name,
        head,
        head_sha,
        remote,
        upstream_remote,
        remote_branch,
        remote_sha,
    })
}

/// Reads `HEAD`: the branch it points at (resolved to a commit when the branch
/// has one) or the detached commit.
pub(crate) fn read_head(loc: &Location) -> io::Result<(Head, Option<String>)> {
    let content = read_trimmed(&loc.git_dir.join("HEAD"))?;
    if let Some(target) = content.strip_prefix("ref:") {
        let target = target.trim();
        let sha = resolve_ref(loc, target);
        let branch = target.strip_prefix("refs/heads/").unwrap_or(target);
        return Ok((Head::Branch(branch.to_owned()), sha));
    }
    if is_object_id(&content) {
        return Ok((Head::Detached(short_sha(&content)), Some(content)));
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "unrecognised HEAD",
    ))
}

/// Resolves a ref name (e.g. `refs/heads/main`) to a commit id via loose refs
/// and `packed-refs`, following symbolic refs.
pub(crate) fn resolve_ref(loc: &Location, name: &str) -> Option<String> {
    let mut name = name.to_owned();
    for _ in 0..MAX_SYMREF_DEPTH {
        if !is_safe_ref_name(&name) {
            return None;
        }
        let Some(content) = read_loose_ref(loc, &name) else {
            return find_packed_ref(&loc.common_dir, &name);
        };
        match content.strip_prefix("ref:") {
            Some(target) => name = target.trim().to_owned(),
            None => return is_object_id(&content).then_some(content),
        }
    }
    None
}

/// Reads a loose ref, looking in the worktree's own git dir first (for
/// per-worktree refs) and then in the common dir.
fn read_loose_ref(loc: &Location, name: &str) -> Option<String> {
    let mut dirs = vec![&loc.git_dir];
    if loc.common_dir != loc.git_dir {
        dirs.push(&loc.common_dir);
    }
    dirs.into_iter().find_map(|dir| {
        let path = dir.join(name);
        // A directory with the ref's name (e.g. `refs/heads/feature/` when
        // asking for `refs/heads/feature`) is not a ref.
        path.is_file().then(|| read_trimmed(&path).ok()).flatten()
    })
}

/// Looks `name` up in `packed-refs`.
fn find_packed_ref(common_dir: &Path, name: &str) -> Option<String> {
    let text = fs::read_to_string(common_dir.join("packed-refs")).ok()?;
    text.lines()
        // Skip the `# pack-refs with: ...` header and `^<sha>` peeled lines.
        .filter(|line| !line.starts_with(['#', '^']))
        .filter_map(|line| line.split_once(' '))
        .find(|(_, refname)| refname.trim_end() == name)
        .map(|(sha, _)| sha.to_owned())
        .filter(|sha| is_object_id(sha))
}

/// Rejects names that could escape the git directory.
fn is_safe_ref_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('/')
        && !name.contains('\\')
        && !name.contains(':')
        && name
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// A full SHA-1 (40) or SHA-256 (64) object id in hex.
fn is_object_id(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Abbreviates a commit id to 7 characters.
pub(crate) fn short_sha(sha: &str) -> String {
    sha.chars().take(7).collect()
}

fn read_trimmed(path: &Path) -> io::Result<String> {
    Ok(fs::read_to_string(path)?.trim().to_owned())
}

/// Lexically removes `.` and `..` components, so paths read from `gitdir:` and
/// `commondir` compare and display sensibly.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component);
                }
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const SHA_MAIN: &str = "1111111111111111111111111111111111111111";
    const SHA_FEATURE: &str = "2222222222222222222222222222222222222222";
    const SHA_PACKED: &str = "3333333333333333333333333333333333333333";
    const SHA_REMOTE: &str = "4444444444444444444444444444444444444444";
    const SHA_TAG_PEELED: &str = "5555555555555555555555555555555555555555";

    /// A directory under the system temp dir, removed on drop.
    pub(crate) struct TempDir(PathBuf);

    impl TempDir {
        pub(crate) fn new() -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "nterm-git-test-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        pub(crate) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) fn write(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    /// Builds `<root>/.git` with a few branches, packed refs and an origin.
    pub(crate) fn make_repo(root: &Path, head: &str) -> PathBuf {
        let git = root.join(".git");
        write(&git.join("HEAD"), head);
        write(&git.join("refs/heads/main"), &format!("{SHA_MAIN}\n"));
        write(&git.join("refs/heads/feature/x"), SHA_FEATURE);
        write(
            &git.join("refs/remotes/origin/HEAD"),
            "ref: refs/remotes/origin/main\n",
        );
        write(
            &git.join("packed-refs"),
            &format!(
                "# pack-refs with: peeled fully-peeled sorted\n\
                 {SHA_PACKED} refs/heads/packed\n\
                 {SHA_REMOTE} refs/remotes/origin/main\n\
                 {SHA_PACKED} refs/tags/v1\n\
                 ^{SHA_TAG_PEELED}\n"
            ),
        );
        write(
            &git.join("config"),
            "[core]\n\tbare = false\n\
             [remote \"origin\"]\n\turl = git@github.com:vele/nterm.git\n\
             [remote \"upstream\"]\n\turl = https://github.com/upstream-org/nterm\n\
             [branch \"feature/x\"]\n\tremote = origin\n\tmerge = refs/heads/feature/x-remote\n",
        );
        git
    }

    #[test]
    fn reads_branch_from_subdirectory() {
        let tmp = TempDir::new();
        make_repo(tmp.path(), "ref: refs/heads/main\n");
        let sub = tmp.path().join("src/deep");
        fs::create_dir_all(&sub).unwrap();

        let repo = read_local(sub.to_str().unwrap(), None).unwrap();
        assert_eq!(repo.root, tmp.path());
        assert_eq!(repo.name, tmp.path().file_name().unwrap().to_str().unwrap());
        assert_eq!(repo.head, Head::Branch("main".into()));
        assert_eq!(repo.head_sha.as_deref(), Some(SHA_MAIN));
        assert_eq!(
            repo.remote,
            Some(GitHubRepo {
                owner: "vele".into(),
                repo: "nterm".into()
            })
        );
        assert_eq!(
            repo.upstream_remote,
            Some(GitHubRepo {
                owner: "upstream-org".into(),
                repo: "nterm".into()
            })
        );
        assert_eq!(repo.remote_branch.as_deref(), Some("main"));
        assert_eq!(
            repo.remote_sha.as_deref(),
            Some(SHA_REMOTE),
            "from packed-refs"
        );
    }

    #[test]
    fn reads_nested_branch_and_merge_target() {
        let tmp = TempDir::new();
        make_repo(tmp.path(), "ref: refs/heads/feature/x");
        let repo = read_local(tmp.path().to_str().unwrap(), None).unwrap();
        assert_eq!(repo.head, Head::Branch("feature/x".into()));
        assert_eq!(repo.head_sha.as_deref(), Some(SHA_FEATURE));
        assert_eq!(repo.remote_branch.as_deref(), Some("feature/x-remote"));
        assert_eq!(repo.remote_sha, None);
    }

    #[test]
    fn resolves_packed_and_symbolic_refs() {
        let tmp = TempDir::new();
        make_repo(tmp.path(), "ref: refs/heads/packed");
        let loc = discover(tmp.path(), None).unwrap();
        assert_eq!(read_head(&loc).unwrap().1.as_deref(), Some(SHA_PACKED));
        assert_eq!(
            resolve_ref(&loc, "refs/remotes/origin/HEAD").as_deref(),
            Some(SHA_REMOTE)
        );
        assert_eq!(
            resolve_ref(&loc, "refs/tags/v1").as_deref(),
            Some(SHA_PACKED)
        );
        assert_eq!(
            resolve_ref(&loc, "refs/heads/feature"),
            None,
            "directory, not a ref"
        );
        assert_eq!(resolve_ref(&loc, "refs/heads/../../config"), None);
    }

    #[test]
    fn loose_ref_overrides_packed() {
        let tmp = TempDir::new();
        let git = make_repo(tmp.path(), "ref: refs/heads/packed");
        write(&git.join("refs/heads/packed"), SHA_MAIN);
        let loc = discover(tmp.path(), None).unwrap();
        assert_eq!(read_head(&loc).unwrap().1.as_deref(), Some(SHA_MAIN));
    }

    #[test]
    fn symref_loop_terminates() {
        let tmp = TempDir::new();
        let git = make_repo(tmp.path(), "ref: refs/heads/a");
        write(&git.join("refs/heads/a"), "ref: refs/heads/b");
        write(&git.join("refs/heads/b"), "ref: refs/heads/a");
        let repo = read_local(tmp.path().to_str().unwrap(), None).unwrap();
        assert_eq!(repo.head, Head::Branch("a".into()));
        assert_eq!(repo.head_sha, None);
    }

    #[test]
    fn reads_detached_head() {
        let tmp = TempDir::new();
        make_repo(tmp.path(), &format!("{SHA_FEATURE}\n"));
        let repo = read_local(tmp.path().to_str().unwrap(), None).unwrap();
        assert_eq!(repo.head, Head::Detached("2222222".into()));
        assert_eq!(repo.head_sha.as_deref(), Some(SHA_FEATURE));
        assert_eq!(repo.remote_branch, None);
    }

    #[test]
    fn unborn_branch() {
        let tmp = TempDir::new();
        let git = tmp.path().join(".git");
        write(&git.join("HEAD"), "ref: refs/heads/trunk\n");
        fs::create_dir_all(git.join("refs/heads")).unwrap();
        let repo = read_local(tmp.path().to_str().unwrap(), None).unwrap();
        assert_eq!(repo.head, Head::Branch("trunk".into()));
        assert_eq!(repo.head_sha, None);
        assert_eq!(repo.remote, None);
    }

    #[test]
    fn linked_worktree_via_gitdir_file() {
        let tmp = TempDir::new();
        let main = tmp.path().join("main");
        let git = make_repo(&main, "ref: refs/heads/main");
        let wt_git = git.join("worktrees/wt");
        write(&wt_git.join("HEAD"), "ref: refs/heads/feature/x\n");
        write(&wt_git.join("commondir"), "../..\n");
        let wt = tmp.path().join("wt");
        // Relative gitdir, as written by `git worktree add --relative-paths`.
        write(&wt.join(".git"), "gitdir: ../main/.git/worktrees/wt\n");

        let repo = read_local(wt.join("sub").to_str().unwrap(), None).unwrap();
        assert_eq!(repo.root, wt);
        assert_eq!(repo.git_dir, wt_git);
        assert_eq!(repo.common_dir, git);
        assert_eq!(repo.head, Head::Branch("feature/x".into()));
        assert_eq!(
            repo.head_sha.as_deref(),
            Some(SHA_FEATURE),
            "refs come from the common dir"
        );
        assert_eq!(
            repo.remote.unwrap().owner,
            "vele",
            "config comes from the common dir"
        );
    }

    #[test]
    fn submodule_with_absolute_gitdir() {
        let tmp = TempDir::new();
        let modules = tmp.path().join("super/.git/modules/lib");
        write(&modules.join("HEAD"), &format!("{SHA_MAIN}\n"));
        let sub = tmp.path().join("super/lib");
        write(
            &sub.join(".git"),
            &format!("gitdir: {}\n", modules.display()),
        );
        let repo = read_local(sub.to_str().unwrap(), None).unwrap();
        assert_eq!(repo.root, sub);
        assert_eq!(repo.git_dir, modules);
        assert_eq!(repo.head, Head::Detached("1111111".into()));
    }

    #[test]
    fn broken_gitdir_file_is_not_a_repo() {
        let tmp = TempDir::new();
        make_repo(tmp.path(), "ref: refs/heads/main");
        let inner = tmp.path().join("inner");
        write(&inner.join(".git"), "gitdir: /does/not/exist\n");
        assert_eq!(read_local(inner.to_str().unwrap(), None), None);
    }

    #[test]
    fn outside_any_repo() {
        let tmp = TempDir::new();
        assert!(discover(tmp.path(), None).is_none_or(|loc| !loc.root.starts_with(tmp.path())));
    }
}
