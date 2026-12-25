//! Background sampling of system and per-pane resource usage.
//!
//! Each pane's shell is the root of a process tree; nterm counts and sums the memory
//! of the whole tree and reports the newest process in it (usually what's running in
//! the foreground). WSL work runs inside the WSL VM rather than under `wsl.exe`,
//! so the VM's memory is reported separately.
//!
//! The system's CPU and memory are two cheap calls, read at every sample. Reading the
//! processes means asking Windows about each of several hundred, a hundred times the
//! cost, so that happens every few seconds and when the panes change.

mod process;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

pub use process::{heap, private_memory, started};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

/// How often to go through the processes.
const WALK_EVERY: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    /// Whole-system CPU use, 0–100.
    pub cpu: f32,
    pub mem_used: u64,
    pub mem_total: u64,
    /// Memory of the WSL 2 VM (`vmmemWSL`/`vmmem`), when it's running.
    pub wsl_vm_mem: Option<u64>,
    /// Keyed by the root pid that was watched.
    pub trees: HashMap<u32, TreeStats>,
}

#[derive(Debug, Clone, Default)]
pub struct TreeStats {
    pub mem: u64,
    pub processes: usize,
    /// Name of the most recently started process in the tree.
    pub foreground: Option<String>,
}

/// The panes to report on.
#[derive(Debug, Clone, Default, PartialEq)]
struct Watched {
    /// Every pane's shell.
    pids: Vec<u32>,
    /// The one whose tree is on screen.
    focused: Option<u32>,
}

pub struct Monitor {
    snapshot: Arc<Mutex<Snapshot>>,
    watched: Arc<Mutex<Watched>>,
    paused: Arc<AtomicBool>,
    wake: Sender<()>,
}

impl Monitor {
    /// Start sampling every `interval`; `on_update` runs on the sampler thread after a
    /// sample that changed something the status bar shows.
    pub fn start(interval: Duration, on_update: impl Fn() + Send + 'static) -> Self {
        let interval = interval.max(Duration::from_millis(250));
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let watched = Arc::new(Mutex::new(Watched::default()));
        let paused = Arc::new(AtomicBool::new(false));
        let (wake, woken) = channel();
        let (snap, watch, pause) = (snapshot.clone(), watched.clone(), paused.clone());

        thread::Builder::new()
            .name("nterm-sysmon".into())
            .spawn(move || {
                let Ok(mut sys) = System::new() else {
                    log::warn!("resource monitor unavailable on this system");
                    return;
                };
                // When the processes were last read, and for which panes.
                let mut walked: Option<(Instant, Vec<u32>)> = None;
                let mut next_sample = Instant::now();
                loop {
                    let now = Instant::now();
                    let wait = if pause.load(Ordering::Relaxed) {
                        Duration::from_millis(250)
                    } else {
                        let Watched { pids, focused } = watch.lock().clone();
                        let mut next = snap.lock().clone();
                        if now >= next_sample {
                            sample_system(&mut sys, &mut next);
                            next_sample = now + interval;
                        }
                        if walk_due(walked.as_ref().map(|(at, _)| now - *at), walked.as_ref().is_none_or(|(_, w)| *w != pids)) {
                            walk_processes(&mut sys, &pids, &mut next);
                            walked = Some((now, pids));
                        }
                        let changed = shown(&snap.lock(), focused) != shown(&next, focused);
                        *snap.lock() = next;
                        if changed {
                            on_update();
                        }
                        next_sample.saturating_duration_since(Instant::now())
                    };
                    // Until the next sample, or sooner if the panes change.
                    if woken.recv_timeout(wait) == Err(RecvTimeoutError::Disconnected) {
                        return;
                    }
                }
            })
            .expect("spawn sysmon thread");

        Self { snapshot, watched, paused, wake }
    }

    /// Stop sampling while nothing shows the figures, e.g. the window is minimized.
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }

    /// Set the shell pids to report on, and which one's figures are on screen.
    pub fn watch(&self, pids: Vec<u32>, focused: Option<u32>) {
        let next = Watched { pids, focused };
        let mut watched = self.watched.lock();
        if *watched != next {
            *watched = next;
            let _ = self.wake.send(());
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        self.snapshot.lock().clone()
    }
}

/// Whether to go through the processes again: a while after the last time (`None`: never
/// yet), or at once for other panes, so a new tab's figures don't take seconds to appear.
fn walk_due(since: Option<Duration>, panes_changed: bool) -> bool {
    panes_changed || since.is_none_or(|t| t >= WALK_EVERY)
}

/// What the status bar prints of a snapshot, rounded as it's printed: when this stays the
/// same there's nothing to redraw.
fn shown(s: &Snapshot, focused: Option<u32>) -> impl PartialEq + use<> {
    let tree = focused.and_then(|pid| s.trees.get(&pid)).map(|t| (t.processes, human_bytes(t.mem), t.foreground.clone()));
    (format!("{:.0}", s.cpu), human_bytes(s.mem_used), human_bytes(s.mem_total), s.wsl_vm_mem.map(human_bytes), tree)
}

/// The whole system's CPU and memory.
fn sample_system(sys: &mut System, out: &mut Snapshot) {
    sys.refresh_cpu_usage();
    sys.refresh_memory();
    out.cpu = sys.global_cpu_usage();
    out.mem_used = sys.used_memory();
    out.mem_total = sys.total_memory();
}

/// Each pane's process tree, and the WSL VM's memory (its process is one of them).
fn walk_processes(sys: &mut System, roots: &[u32], out: &mut Snapshot) {
    // Only memory: the default also reads every process's command line, environment,
    // working directory and user, which costs far more on Windows.
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing().with_memory());
    let procs = sys.processes();

    let mut children: HashMap<Pid, Vec<Pid>> = HashMap::new();
    for (pid, p) in procs {
        if let Some(parent) = p.parent() {
            children.entry(parent).or_default().push(*pid);
        }
    }

    out.trees.clear();
    for &root in roots {
        let mut stats = TreeStats::default();
        let mut newest: Option<(u64, String)> = None;
        let mut stack = vec![Pid::from_u32(root)];
        let mut seen = 0usize;
        while let Some(pid) = stack.pop() {
            // Guard against pid reuse creating cycles.
            seen += 1;
            if seen > 10_000 {
                break;
            }
            let Some(p) = procs.get(&pid) else { continue };
            stats.mem += p.memory();
            stats.processes += 1;
            if pid.as_u32() != root {
                let name = p.name().to_string_lossy().into_owned();
                if is_interesting(&name) && newest.as_ref().is_none_or(|(t, _)| p.start_time() >= *t) {
                    newest = Some((p.start_time(), name));
                }
            }
            if let Some(kids) = children.get(&pid) {
                stack.extend(kids.iter().copied());
            }
        }
        stats.foreground = newest.map(|(_, n)| n.trim_end_matches(".exe").to_string());
        out.trees.insert(root, stats);
    }

    out.wsl_vm_mem = procs
        .values()
        .filter(|p| {
            let n = p.name().to_string_lossy().to_ascii_lowercase();
            n == "vmmemwsl" || n == "vmmem"
        })
        .map(|p| p.memory())
        .max()
        // Windows reports 0 for the VM when it can't read the protected process.
        .filter(|&m| m > 0);
}

/// Helper processes that are never what the user thinks of as "running".
fn is_interesting(name: &str) -> bool {
    !matches!(
        name.to_ascii_lowercase().as_str(),
        "conhost.exe" | "openconsole.exe" | "wslhost.exe" | "wsl.exe" | "wslrelay.exe"
    )
}

/// `1536 MiB` -> `"1.5G"`, for compact status text.
pub fn human_bytes(bytes: u64) -> String {
    const K: f64 = 1024.0;
    let b = bytes as f64;
    if b >= K * K * K {
        format!("{:.1}G", b / (K * K * K))
    } else if b >= K * K {
        format!("{:.0}M", b / (K * K))
    } else {
        format!("{:.0}K", b / K)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_bytes() {
        assert_eq!(human_bytes(1536 * 1024 * 1024), "1.5G");
        assert_eq!(human_bytes(200 * 1024 * 1024), "200M");
    }

    #[test]
    fn samples_own_process() {
        let mut sys = System::new().unwrap();
        let me = std::process::id();
        let mut snap = Snapshot::default();
        sample_system(&mut sys, &mut snap);
        walk_processes(&mut sys, &[me], &mut snap);
        assert!(snap.mem_total > 0);
        assert!(snap.trees[&me].mem > 0);
    }

    #[test]
    fn processes_are_walked_now_and_then() {
        assert!(walk_due(None, false), "the first time");
        assert!(!walk_due(Some(Duration::from_secs(1)), false));
        assert!(!walk_due(Some(WALK_EVERY - Duration::from_millis(1)), false));
        assert!(walk_due(Some(WALK_EVERY), false));
        assert!(walk_due(Some(Duration::ZERO), true), "a new tab doesn't wait");
    }

    #[test]
    fn only_visible_changes_count() {
        const G: u64 = 1024 * 1024 * 1024;
        let tree = |mem| TreeStats { mem, processes: 3, foreground: Some("cargo".into()) };
        let base = Snapshot { cpu: 12.2, mem_used: 13 * G, mem_total: 32 * G, wsl_vm_mem: Some(3 * G), trees: [(1, tree(G)), (2, tree(G))].into() };
        let differs = |change: &dyn Fn(&mut Snapshot)| {
            let mut s = base.clone();
            change(&mut s);
            shown(&s, Some(1)) != shown(&base, Some(1))
        };
        // Too small to print, or another pane's.
        assert!(!differs(&|s| s.cpu = 12.4));
        assert!(!differs(&|s| s.mem_used += 1024 * 1024));
        assert!(!differs(&|s| s.trees.get_mut(&2).unwrap().processes = 9));
        // Every figure on screen counts.
        assert!(differs(&|s| s.cpu = 13.0));
        assert!(differs(&|s| s.mem_used += G));
        assert!(differs(&|s| s.wsl_vm_mem = Some(4 * G)));
        assert!(differs(&|s| s.wsl_vm_mem = None));
        assert!(differs(&|s| s.trees.get_mut(&1).unwrap().processes = 4));
        assert!(differs(&|s| s.trees.get_mut(&1).unwrap().mem = 2 * G));
        assert!(differs(&|s| s.trees.get_mut(&1).unwrap().foreground = None));
        assert!(differs(&|s| s.trees.clear()));
    }

    /// Watching other panes reads the processes then, not at the next sample.
    #[test]
    fn a_new_pane_is_sampled_at_once() {
        let (tx, rx) = channel();
        let monitor = Monitor::start(Duration::from_secs(600), move || {
            let _ = tx.send(());
        });
        rx.recv_timeout(Duration::from_secs(30)).expect("the first sample");
        let me = std::process::id();
        monitor.watch(vec![me], Some(me));
        rx.recv_timeout(Duration::from_secs(30)).expect("a sample for the new pane");
        assert!(monitor.snapshot().trees[&me].mem > 0);
        assert!(monitor.snapshot().mem_total > 0, "the system's figures stay");
    }

    /// Times a full process refresh against the lighter ones, and the system's figures.
    /// `cargo test -p nterm-sysmon -- --ignored --nocapture refresh_cost`
    #[test]
    #[ignore]
    fn refresh_cost() {
        let time = |kind: ProcessRefreshKind| {
            let mut sys = System::new().unwrap();
            sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
            let start = std::time::Instant::now();
            for _ in 0..10 {
                sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
            }
            (start.elapsed() / 10, sys.processes().len())
        };
        let mut sys = System::new().unwrap();
        let start = Instant::now();
        for _ in 0..10 {
            sample_system(&mut sys, &mut Snapshot::default());
        }
        let system = start.elapsed() / 10;
        let (full, n) = time(ProcessRefreshKind::everything().without_tasks());
        let (light, _) = time(ProcessRefreshKind::nothing().with_cpu().with_memory());
        let (memory, _) = time(ProcessRefreshKind::nothing().with_memory());
        println!("{n} processes: full {full:?}, cpu+memory {light:?}, memory {memory:?}; system {system:?}");
    }

    /// The lighter process refresh still reads children's names and parents,
    /// which the process trees are built from.
    #[cfg(unix)]
    #[test]
    fn sees_child_processes() {
        let mut child = std::process::Command::new("sleep").arg("5").spawn().unwrap();
        let mut sys = System::new().unwrap();
        let me = std::process::id();
        let mut snap = Snapshot::default();
        walk_processes(&mut sys, &[me], &mut snap);
        let p = sys.process(Pid::from_u32(child.id())).map(|p| (p.name().to_string_lossy().into_owned(), p.parent()));
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(p, Some(("sleep".to_string(), Some(Pid::from_u32(me)))));
        assert!(snap.trees[&me].processes >= 2);
    }
}
