//! nterm's log files: one per run, next to the config. The last few are kept, since
//! after a crash it's the crashed run's log that says why, and a second window mustn't
//! write over the first one's.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// How many logs to keep, this run's included.
const KEEP: usize = 5;

/// Start this run's log in `dir`, and delete the oldest ones there.
pub fn create(dir: &Path) -> io::Result<File> {
    prune(dir, KEEP - 1, |pid| nterm_sysmon::started(pid).is_some());
    let now = chrono::Local::now().format("%Y%m%d-%H%M%S");
    File::create(dir.join(format!("nterm-{now}-{}.log", std::process::id())))
}

/// What nterm's memory goes to, for the hourly line: its private bytes, each pane's lines
/// of history by columns (`?` while a full-screen program hides the history), and how
/// many of GitHub's answers it keeps and their bytes.
pub fn memory(private: Option<u64>, heap: Option<(u64, u64)>, panes: &[(Option<usize>, usize)], (answers, bytes): (usize, usize)) -> String {
    let private = private.map(|b| format!("{} MB private; ", b >> 20)).unwrap_or_default();
    let heap = heap.map(|(used, all)| format!("{} of {} MB heap in use; ", used >> 20, all >> 20)).unwrap_or_default();
    let panes: Vec<String> = panes.iter().map(|(lines, cols)| format!("{}x{cols}", lines.map_or("?".into(), |n| n.to_string()))).collect();
    format!("{private}{heap}history {}; {answers} GitHub answers kept, {} KB", panes.join(" "), bytes.div_ceil(1024))
}

/// The process a log belongs to, from its name; `Some(None)` for the logs of nterm
/// 0.17 and older, `None` if it isn't a log of ours.
fn log_pid(name: &str) -> Option<Option<u32>> {
    if matches!(name, "nterm.log" | "nterm.prev.log") {
        return Some(None);
    }
    let mut parts = name.strip_prefix("nterm-")?.strip_suffix(".log")?.split('-');
    let (day, time, pid) = (parts.next()?, parts.next()?, parts.next()?);
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    (parts.next().is_none() && digits(day, 8) && digits(time, 6)).then(|| pid.parse().ok()).flatten().map(Some)
}

/// Delete all but the `keep` logs written to last, and those of running windows.
fn prune(dir: &Path, keep: usize, alive: impl Fn(u32) -> bool) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut logs: Vec<(SystemTime, PathBuf, Option<u32>)> = entries
        .flatten()
        .filter_map(|e| {
            let pid = log_pid(e.file_name().to_str()?)?;
            Some((e.metadata().ok()?.modified().ok()?, e.path(), pid))
        })
        .collect();
    logs.sort_by(|a, b| b.cmp(a));
    for (_, path, pid) in logs.into_iter().skip(keep) {
        if !pid.is_some_and(&alive) {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn says_where_the_memory_goes() {
        let panes = [(Some(10_000), 214), (None, 106), (Some(0), 107)];
        assert_eq!(memory(Some(512 << 20), Some((300 << 20, 350 << 20)), &panes, (14, 1_200_000)), "512 MB private; 300 of 350 MB heap in use; history 10000x214 ?x106 0x107; 14 GitHub answers kept, 1172 KB");
        assert_eq!(memory(None, None, &panes[..1], (0, 0)), "history 10000x214; 0 GitHub answers kept, 0 KB");
    }

    #[test]
    fn recognizes_its_own_logs() {
        assert_eq!(log_pid("nterm-20261221-210443-1234.log"), Some(Some(1234)));
        assert_eq!(log_pid("nterm.prev.log"), Some(None));
        for other in ["config.toml", "nterm-notes.log", "nterm-20261221-210443.log", "nterm-20261221-210443-12-3.log", "nterm-20261221-210443-x.log", "other.log"] {
            assert_eq!(log_pid(other), None, "{other}");
        }
    }

    #[test]
    fn keeps_the_last_logs_and_those_of_running_windows() {
        let dir = std::env::temp_dir().join(format!("nterm-logs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Oldest first.
        let names = ["nterm.log", "nterm-20261201-090000-1.log", "nterm-20261202-090000-2.log", "nterm-20261203-090000-3.log", "nterm-20261204-090000-4.log", "nterm-20261205-090000-5.log", "config.toml"];
        for (i, name) in names.iter().enumerate() {
            let file = File::create(dir.join(name)).unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(1000 - i as u64)).unwrap();
        }
        prune(&dir, 2, |pid| pid == 1);
        let mut left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left, ["config.toml", names[1], names[4], names[5]]);

        // Starting a run adds a log of its own and leaves the others' contents alone.
        std::fs::write(dir.join(names[5]), "panic in thread main").unwrap();
        create(&dir).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join(names[5])).unwrap(), "panic in thread main");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 5);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
