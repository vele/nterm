//! Whether one process is still running, for deciding if a file it left behind
//! still has an owner.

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

#[cfg(test)]
mod tests {
    use super::*;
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
