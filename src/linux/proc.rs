//! Processes, from /proc.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The parts of /proc/<pid>/stat that are used here.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stat {
    pub state: char,
    pub parent: u32,
    pub group: u32,
    /// CPU time, in clock ticks
    pub worked: u64,
    /// when it started, in clock ticks since the computer did
    pub started: u64,
}

fn parse(text: &str) -> Option<Stat> {
    // the name is in brackets and can have anything in it, brackets included
    let mut f = text[text.rfind(')')? + 1..].split_ascii_whitespace();
    let state = f.next()?.chars().next()?;
    let (parent, group) = (f.next()?.parse().ok()?, f.next()?.parse().ok()?);
    let rest: Vec<u64> = f.map(|x| x.parse().unwrap_or(0)).collect(); // from field 6 on
    Some(Stat { state, parent, group, worked: rest.get(8)? + rest.get(9)?, started: *rest.get(16)? })
}

pub fn stat(pid: u32) -> Option<Stat> {
    parse(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// It runs (one that has ended, and that nobody has asked about yet, doesn't).
pub fn runs(pid: u32) -> bool {
    stat(pid).is_some_and(|s| !matches!(s.state, 'Z' | 'X'))
}

pub fn ticks_per_second() -> u64 {
    (unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).max(1) as u64
}

/// The program it runs.
pub fn exe(pid: u32) -> Option<PathBuf> {
    let p = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    // (its file was replaced meanwhile, by an update for one)
    match p.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(s) => Some(s.into()),
        None => Some(p),
    }
}

fn command_line(pid: u32) -> Vec<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let b = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    b.split(|c| *c == 0).take(3).map(|a| std::ffi::OsStr::from_bytes(a).into()).collect()
}

/// It runs `program`: as itself, through a link to it (a Python environment's), or as a script (its interpreter runs then).
pub fn is(pid: u32, program: &Path) -> bool {
    if !runs(pid) {
        return false;
    }
    let real = std::fs::canonicalize(program).unwrap_or_else(|_| program.to_path_buf());
    exe(pid).is_some_and(|e| e == real) || command_line(pid).iter().any(|a| a == program)
}

pub fn all() -> Vec<u32> {
    std::fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect()
}

/// `pid`, what it started, and what that started, as well as the rest of its process group.
pub fn tree(pid: u32) -> Vec<u32> {
    let all: Vec<(u32, Stat)> = all().into_iter().filter_map(|p| Some((p, stat(p)?))).collect();
    let mut found = vec![pid];
    let mut i = 0;
    while i < found.len() {
        let of = found[i];
        for (p, s) in &all {
            if (s.parent == of || (i == 0 && s.group == pid)) && !found.contains(p) {
                found.push(*p);
            }
        }
        i += 1;
    }
    found.retain(|p| all.iter().any(|(q, s)| q == p && !matches!(s.state, 'Z' | 'X')) && *p > 1 && *p != std::process::id());
    found
}

fn signal(pid: u32, what: i32) {
    if pid > 1 && pid <= i32::MAX as u32 {
        unsafe { libc::kill(pid as i32, what) };
    }
}

/// One of ours that has ended stays listed until it's asked about.
fn collect(pid: u32) {
    unsafe { libc::waitpid(pid as i32, std::ptr::null_mut(), libc::WNOHANG) };
}

/// Wait until it has ended, at most this long. False: it's still there.
pub fn ended(pid: u32, within: Duration) -> bool {
    let until = Instant::now() + within;
    while runs(pid) {
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

/// End these: asked first, then by force.
fn end(pids: &[u32], patience: Duration) {
    pids.iter().for_each(|p| signal(*p, libc::SIGTERM));
    let until = Instant::now() + patience;
    let left: Vec<u32> = pids.iter().copied().filter(|p| !ended(*p, until.saturating_duration_since(Instant::now()))).collect();
    left.iter().for_each(|p| signal(*p, libc::SIGKILL));
    for p in pids {
        ended(*p, Duration::from_secs(10));
        collect(*p);
    }
}

/// End one process. False: it's still there.
pub fn kill(pid: u32) -> bool {
    end(&[pid], Duration::from_secs(5));
    !runs(pid)
}

/// End a process and everything it started.
pub fn end_tree(pid: u32) {
    end(&tree(pid), Duration::from_secs(3));
    // (what was started meanwhile)
    let late = tree(pid);
    if !late.is_empty() {
        end(&late, Duration::ZERO);
    }
    collect(pid);
}

/// `child` ends when the thread that starts it does, and so when the tray does, however it ends.
pub fn dies_with_us(c: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    let us = std::process::id();
    // SAFETY: only calls that are allowed between fork and exec
    unsafe {
        c.pre_exec(move || {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            // (we could have ended just before)
            if libc::getppid() as u32 != us { Err(std::io::Error::from_raw_os_error(libc::ESRCH)) } else { Ok(()) }
        });
    }
}

/// What a program started, to stop together and to count what it writes.
pub struct Group {
    pid: u32,
    /// bytes written, for each process seen so far
    wrote: std::sync::Mutex<std::collections::HashMap<u32, u64>>,
}

impl Group {
    /// (always there: Windows' may not be)
    pub fn of(child: &std::process::Child) -> Option<Group> {
        Some(Group { pid: child.id(), wrote: Default::default() })
    }

    pub fn end(&self) {
        end_tree(self.pid);
    }

    pub fn written(&self) -> u64 {
        let mut w = self.wrote.lock().unwrap_or_else(|e| e.into_inner());
        for p in tree(self.pid) {
            let io = std::fs::read_to_string(format!("/proc/{p}/io")).unwrap_or_default();
            if let Some(n) = io.lines().find_map(|l| l.strip_prefix("wchar: ")?.trim().parse().ok()) {
                w.insert(p, n);
            }
        }
        w.values().sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn reads_a_stat_line_with_an_odd_name() {
        let s = parse("42 (a) b (c) S 7 42 42 0 -1 4194304 1 0 0 0 11 5 0 0 20 0 1 0 987654 1 2 3").unwrap();
        assert_eq!(s, Stat { state: 'S', parent: 7, group: 42, worked: 16, started: 987654 });
        assert!(stat(std::process::id()).unwrap().started > 0);
    }

    #[test]
    fn a_program_and_all_it_started_end_together() {
        use crate::linux::CommandExt;
        // the shell starts two more, one of which outlives its own parent
        let mut c = Command::new("sh").args(["-c", "(sleep 41 &) ; sleep 42 & wait"]).creation_flags(0).spawn().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let t = tree(c.id());
        assert_eq!(t.len(), 3, "{t:?}");
        end_tree(c.id());
        assert!(t.iter().all(|p| !runs(*p)));
        let _ = c.wait();
    }

    #[test]
    fn a_script_and_a_link_count_as_their_program() {
        let dir = std::env::temp_dir().join(format!("qt-proc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (script, link) = (dir.join("start it.sh"), dir.join("python"));
        std::fs::write(&script, "#!/bin/sh\nsleep 30\ntrue\n").unwrap();
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_file(&link);
        // (sed waits for its input. Ubuntu's newer sleep only runs under its own name)
        std::os::unix::fs::symlink("/bin/sed", &link).unwrap();
        let start = |c: &mut Command| {
            // (another test's fork can hold the script open for writing for a moment)
            (0..50).find_map(|_| c.spawn().map_err(|_| std::thread::sleep(Duration::from_millis(20))).ok()).unwrap()
        };
        let mut a = start(&mut Command::new(&script));
        let mut b = start(Command::new(&link).arg("p").stdin(std::process::Stdio::piped()));
        std::thread::sleep(Duration::from_millis(200));
        assert!(is(a.id(), &script) && is(b.id(), &link));
        assert!(!is(a.id(), &link) && !is(b.id(), &script));
        end_tree(a.id());
        assert!(kill(b.id()) && !is(b.id(), &link));
        let _ = (a.wait(), b.wait());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
