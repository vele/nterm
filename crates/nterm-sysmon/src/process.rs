//! Single processes: whether one is still running, for deciding if a file it left behind
//! still has an owner, and how much memory our own has.

use sysinfo::{Pid, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System};

/// When the process with this id started (Unix seconds; 0 if the system won't say),
/// or `None` if there is no such process. Ids get reused, so the id alone doesn't
/// tell a process from a later one.
pub fn started(pid: u32) -> Option<u64> {
    let mut sys = System::new().ok()?;
    let pid = Pid::from_u32(pid);
    sys.refresh_processes_specifics(ProcessesToUpdate::Some(&[pid]), true, ProcessRefreshKind::nothing());
    sys.process(pid).filter(|p| !matches!(p.status(), ProcessStatus::Zombie | ProcessStatus::Dead)).map(|p| p.start_time())
}

/// Memory only this process has, in bytes, whether in RAM or not: the private bytes of
/// Windows' tools. `None` where the system doesn't say (macOS).
pub fn private_memory() -> Option<u64> {
    if cfg!(windows) {
        let mut sys = System::new().ok()?;
        let pid = sysinfo::get_current_pid().ok()?;
        sys.refresh_processes_specifics(ProcessesToUpdate::Some(&[pid]), true, ProcessRefreshKind::nothing().with_memory());
        // What sysinfo calls virtual memory is PrivateUsage on Windows, and address space
        // everywhere else.
        sys.process(pid).map(|p| p.virtual_memory()).filter(|&bytes| bytes > 0)
    } else {
        anonymous_memory(&std::fs::read_to_string("/proc/self/status").ok()?)
    }
}

/// How much of the heap is in use, and how much of it Windows has set aside, in bytes:
/// what nterm's own data takes, without the graphics driver's. `None` elsewhere.
pub fn heap() -> Option<(u64, u64)> {
    #[cfg(windows)]
    {
        #[repr(C)]
        #[derive(Default)]
        struct HeapSummaryInfo {
            size: u32,
            allocated: usize,
            committed: usize,
            reserved: usize,
            max_reserve: usize,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetProcessHeap() -> isize;
            fn HeapSummary(heap: isize, flags: u32, summary: *mut HeapSummaryInfo) -> i32;
        }
        let mut s = HeapSummaryInfo { size: std::mem::size_of::<HeapSummaryInfo>() as u32, ..Default::default() };
        // Safety: the process's own heap is always there, and `s` is what the call fills.
        let ok = unsafe { HeapSummary(GetProcessHeap(), 0, &mut s) } != 0;
        ok.then_some((s.allocated as u64, s.committed as u64))
    }
    #[cfg(not(windows))]
    None
}

/// Memory that isn't a file's, in RAM or swapped out, from Linux's `/proc/<pid>/status`.
fn anonymous_memory(status: &str) -> Option<u64> {
    let field = |name: &str| {
        let line = status.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))?;
        line.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()
    };
    Some((field("RssAnon")? + field("VmSwap").unwrap_or(0)) * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn private_memory_is_our_own() {
        let before = private_memory().unwrap();
        // An optimized build would leave out a block that nobody looks at.
        let block = std::hint::black_box(vec![1u8; 200 << 20]);
        let with = private_memory().unwrap();
        // Other tests of this process come and go meanwhile, but not with this much.
        assert!((150 << 20..300 << 20).contains(&(with - before)), "{before}, then {with}");
        assert_eq!(block[block.len() / 2], 1);
    }

    #[cfg(windows)]
    #[test]
    fn the_heap_has_what_we_allocate() {
        let before = heap().unwrap();
        let blocks = std::hint::black_box((0..5000).map(|_| vec![1u8; 4096]).collect::<Vec<_>>());
        let with = heap().unwrap();
        assert!((15 << 20..40 << 20).contains(&(with.0 - before.0)), "{before:?}, then {with:?}");
        assert!(with.1 >= with.0);
        assert_eq!(blocks.len(), 5000);
    }

    #[test]
    fn reads_linux_memory() {
        assert_eq!(anonymous_memory("Name:\tnterm\nVmSize:\t  900000 kB\nRssAnon:\t    1000 kB\nRssFile:\t 70 kB\nVmSwap:\t      24 kB\n"), Some(1024 * 1024));
        assert_eq!(anonymous_memory("Name:\tnterm\n"), None);
    }
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn knows_a_live_process_from_a_dead_one() {
        let me = started(std::process::id()).expect("this process is running");
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        assert!(me > 0 && me <= now + 2, "started {me}, now {now}");
        assert_eq!(started(std::process::id()), Some(me));

        let mut child = std::process::Command::new(if cfg!(windows) { "cmd.exe" } else { "true" }).args(if cfg!(windows) { &["/c", "exit"][..] } else { &[] }).spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        drop(child);
        assert_eq!(started(pid), None);
    }
}
