//! Background sampling of system and per-pane resource usage.
//!
//! Each pane's shell is the root of a process tree; nterm sums CPU and memory over
//! the whole tree and reports the newest process in it (usually what's running in
//! the foreground). WSL work runs inside the WSL VM rather than under `wsl.exe`,
//! so the VM's memory is reported separately.

use std::collections::HashMap;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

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
    /// CPU use of the whole tree as a share of the machine, 0–100.
    pub cpu: f32,
    pub mem: u64,
    pub processes: usize,
    /// Name of the most recently started process in the tree.
    pub foreground: Option<String>,
}

pub struct Monitor {
    snapshot: Arc<Mutex<Snapshot>>,
    watched: Arc<Mutex<Vec<u32>>>,
    paused: Arc<AtomicBool>,
}

impl Monitor {
    /// Start sampling every `interval`; `on_update` runs on the sampler thread after each sample.
    pub fn start(interval: Duration, on_update: impl Fn() + Send + 'static) -> Self {
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let watched = Arc::new(Mutex::new(Vec::new()));
        let paused = Arc::new(AtomicBool::new(false));
        let (snap, watch, pause) = (snapshot.clone(), watched.clone(), paused.clone());

        thread::Builder::new()
            .name("nterm-sysmon".into())
            .spawn(move || {
                let Ok(mut sys) = System::new() else {
                    log::warn!("resource monitor unavailable on this system");
                    return;
                };
                loop {
                    if pause.load(Ordering::Relaxed) {
                        thread::sleep(Duration::from_millis(250));
                        continue;
                    }
                    let roots = watch.lock().clone();
                    let next = sample(&mut sys, &roots);
                    *snap.lock() = next;
                    on_update();
                    thread::sleep(interval.max(Duration::from_millis(250)));
                }
            })
            .expect("spawn sysmon thread");

        Self { snapshot, watched, paused }
    }

    /// Stop sampling while nothing shows the figures, e.g. the window is minimized.
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }

    /// Set the shell pids to report on.
    pub fn watch(&self, pids: Vec<u32>) {
        *self.watched.lock() = pids;
    }

    pub fn snapshot(&self) -> Snapshot {
        self.snapshot.lock().clone()
    }
}

fn sample(sys: &mut System, roots: &[u32]) -> Snapshot {
    sys.refresh_cpu_usage();
    sys.refresh_memory();
    // Only CPU and memory: the default also reads every process's command line,
    // environment, working directory and user, which costs far more on Windows.
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing().with_cpu().with_memory());

    let ncpu = sys.cpus().len().max(1) as f32;
    let procs = sys.processes();

    let mut children: HashMap<Pid, Vec<Pid>> = HashMap::new();
    for (pid, p) in procs {
        if let Some(parent) = p.parent() {
            children.entry(parent).or_default().push(*pid);
        }
    }

    let mut trees = HashMap::new();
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
            stats.cpu += p.cpu_usage() / ncpu;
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
        trees.insert(root, stats);
    }

    let wsl_vm_mem = procs
        .values()
        .filter(|p| {
            let n = p.name().to_string_lossy().to_ascii_lowercase();
            n == "vmmemwsl" || n == "vmmem"
        })
        .map(|p| p.memory())
        .max()
        // Windows reports 0 for the VM when it can't read the protected process.
        .filter(|&m| m > 0);

    Snapshot {
        cpu: sys.global_cpu_usage(),
        mem_used: sys.used_memory(),
        mem_total: sys.total_memory(),
        wsl_vm_mem,
        trees,
    }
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
        let snap = sample(&mut sys, &[me]);
        assert!(snap.mem_total > 0);
        assert!(snap.trees[&me].mem > 0);
    }

    /// Times a full process refresh against the CPU-and-memory one.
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
        let (full, n) = time(ProcessRefreshKind::everything().without_tasks());
        let (light, _) = time(ProcessRefreshKind::nothing().with_cpu().with_memory());
        println!("{n} processes: full {full:?}, cpu+memory {light:?}");
    }

    /// The lighter process refresh still reads children's names and parents,
    /// which the process trees are built from.
    #[cfg(unix)]
    #[test]
    fn sees_child_processes() {
        let mut child = std::process::Command::new("sleep").arg("5").spawn().unwrap();
        let mut sys = System::new().unwrap();
        let me = std::process::id();
        let snap = sample(&mut sys, &[me]);
        let p = sys.process(Pid::from_u32(child.id())).map(|p| (p.name().to_string_lossy().into_owned(), p.parent()));
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(p, Some(("sleep".to_string(), Some(Pid::from_u32(me)))));
        assert!(snap.trees[&me].processes >= 2);
    }
}
