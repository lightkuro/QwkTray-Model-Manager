//! Machine readings that work whether or not Qwen is running, all from Windows itself: VRAM in use (the GPU
//! performance counters Task Manager uses), the card's name and size (its driver's registry entry), system RAM.
//! GPU temperature and load come from Strata while Qwen runs.

#[cfg(windows)]
use windows_sys::Win32::System::Performance::*;
#[cfg(windows)]
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

#[cfg(windows)]
use crate::win::wide;

// Linux' own readings, with the same names
#[cfg(unix)]
pub use crate::linux::{proc::ended, sys::{GpuCounters, gpu_card, peer_process, port_owner, proc_info, process_name, ram, started_at}};
#[cfg(unix)]
use crate::linux::sys::proc_work;
/// (Linux' list has connections of both kinds)
#[cfg(unix)]
pub use crate::linux::sys::peer_process as peer_process6;

#[derive(Clone, Copy, Default, Debug)]
pub struct Gpu {
    pub used: f64,  // GiB
    pub total: f64, // GiB
    pub temp: Option<u32>,
    /// Hottest point on the die, from NVIDIA's driver (GPU hotspot module)
    pub hotspot: Option<u32>,
    pub util: Option<u32>,
}

/// How busy the CPU is, all cores together: Windows counts the time spent idle and working, this compares two looks.
#[derive(Default)]
pub struct CpuLoad {
    idle: u64,
    all: u64,
    pct: Option<f64>,
    /// the models' processes: CPU time at the last look, and their part of the load since
    procs: Vec<(u32, u64)>,
    models_pct: Option<f64>,
}

impl CpuLoad {
    /// The CPU's load (%), and what the processes in `pids` take (None: there are none).
    pub fn read(&mut self, pids: &[u32]) -> (Option<f64>, Option<Models>) {
        let work: Vec<(u32, f64, u64)> = pids.iter().filter_map(|p| proc_work(*p).map(|w| (*p, w.0, w.1))).collect();
        let pct = self.load(work.iter().map(|w| (w.0, w.2)).collect());
        let models = (!work.is_empty()).then(|| Models {
            vram: work.iter().filter_map(|w| vram_of(w.0)).sum(),
            ram: work.iter().map(|w| w.1).sum(),
            cpu: self.models_pct,
        });
        (pct, models)
    }

    fn load(&mut self, procs: Vec<(u32, u64)>) -> Option<f64> {
        #[cfg(unix)]
        return crate::linux::sys::cpu_times().and_then(|(idle, all)| self.take(idle, all, procs));
        #[cfg(windows)]
        self.load_from_windows(procs)
    }

    #[cfg(windows)]
    fn load_from_windows(&mut self, procs: Vec<(u32, u64)>) -> Option<f64> {
        use windows_sys::Win32::Foundation::FILETIME;
        let mut t: [FILETIME; 3] = unsafe { std::mem::zeroed() };
        let [idle, kernel, user] = &mut t;
        if unsafe { windows_sys::Win32::System::Threading::GetSystemTimes(idle, kernel, user) } == 0 {
            return None;
        }
        let [idle, kernel, user] = t.map(|f| (f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64);
        self.take(idle, kernel + user, procs) // the kernel's time includes the idle time
    }

    /// Times in 100 ns, summed over the cores. The first look has nothing to compare with, and two very close
    /// together (under 50 ms of a core's time) say little: the last answer stays.
    fn take(&mut self, idle: u64, all: u64, procs: Vec<(u32, u64)>) -> Option<f64> {
        let (d_idle, d_all) = (idle.saturating_sub(self.idle), all.saturating_sub(self.all));
        if self.all != 0 && d_all < 500_000 * std::thread::available_parallelism().map_or(1, |n| n.get() as u64) {
            return self.pct;
        }
        if self.all != 0 {
            self.pct = Some((1.0 - d_idle as f64 / d_all as f64).clamp(0.0, 1.0) * 100.0);
            // (a process seen for the first time counts from the next look on)
            let worked: u64 = procs.iter().filter_map(|(p, t)| self.procs.iter().find(|o| o.0 == *p).map(|o| t.saturating_sub(o.1))).sum();
            self.models_pct = Some((worked as f64 / d_all as f64).clamp(0.0, 1.0) * 100.0);
        }
        (self.idle, self.all, self.procs) = (idle, all, procs);
        self.pct
    }
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Ram {
    pub used: f64,
    pub total: f64,
}

#[cfg(windows)]
pub fn ram() -> Ram {
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut m) } == 0 {
        return Ram::default();
    }
    let gib = (1u64 << 30) as f64;
    Ram { used: (m.ullTotalPhys - m.ullAvailPhys) as f64 / gib, total: m.ullTotalPhys as f64 / gib }
}

/// The graphics card's name and dedicated memory (GiB), from its display-driver registry entry (no driver
/// library loaded: NVIDIA's NVML would add ~20 MB that can't be released). The card with the most memory wins.
pub fn gpu_info() -> Option<(String, f64)> {
    let (name, gib, _) = gpu_card()?;
    Some((name.replace("NVIDIA GeForce ", "").replace("NVIDIA ", "").replace("AMD Radeon ", "Radeon "), gib))
}

#[cfg(windows)]
/// The same card with its full name, and its driver's version as Windows writes it.
pub fn gpu_card() -> Option<(String, f64, String)> {
    use windows_sys::Win32::System::Registry::*;
    const CLASS: &str = r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}";
    let mut best: Option<(String, f64, String)> = None;
    for i in 0..10 {
        let key = wide(&format!("{CLASS}\\{i:04}"));
        let mut mem: u64 = 0;
        let mut len = 8u32;
        let rc = unsafe {
            RegGetValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), wide("HardwareInformation.qwMemorySize").as_ptr(),
                         RRF_RT_REG_QWORD | RRF_RT_REG_BINARY, std::ptr::null_mut(), &mut mem as *mut u64 as *mut _, &mut len)
        };
        if rc != 0 || mem == 0 {
            continue;
        }
        let text = |what: &str| {
            let mut buf = vec![0u16; 128];
            let mut len = (buf.len() * 2) as u32;
            unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), wide(what).as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr() as *mut _, &mut len) };
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            String::from_utf16_lossy(&buf[..end])
        };
        let gib = mem as f64 / (1u64 << 30) as f64;
        if best.as_ref().map(|b| gib > b.1).unwrap_or(true) {
            best = Some((text("DriverDesc"), gib, text("DriverVersion")));
        }
    }
    best
}

/// GPU memory as Windows counts it (Task Manager's numbers), all GiB.
#[derive(Clone, Copy, Default, Debug)]
pub struct GpuMem {
    /// dedicated VRAM in use on the busiest card, by everything
    pub used: f64,
    /// "shared GPU memory": system RAM the card uses, by everything
    pub shared: f64,
    /// the model's engine alone (Strata's strata.exe, or llama-server.exe), while it runs
    pub qwen_dedicated: Option<f64>,
    pub qwen_shared: Option<f64>,
}

/// Dedicated VRAM per process (pid, GiB) from the last reading: what each loaded model really takes.
pub static PROC_VRAM: std::sync::Mutex<Vec<(u32, f64)>> = std::sync::Mutex::new(Vec::new());

pub fn vram_of(pid: u32) -> Option<f64> {
    PROC_VRAM.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|p| p.0 == pid).map(|p| p.1)
}

/// What the models running on this PC take, for bars that tell them from everything else.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Models {
    pub vram: f64, // GiB
    pub ram: f64,  // GiB, what's really in RAM (a model file read through Windows' cache included)
    /// % of the whole CPU
    pub cpu: Option<f64>,
}

/// The programs of the loaded voice and image models (the text model's engine is known by its name).
pub static SERVICE_PIDS: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

#[cfg(windows)]
/// A process's RAM in use (GiB) and the CPU time it has had (100 ns, all cores).
fn proc_work(pid: u32) -> Option<(f64, u64)> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut pmc: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        let (mut created, mut exited, mut kernel, mut user): (FILETIME, FILETIME, FILETIME, FILETIME) = std::mem::zeroed();
        let ok = GetProcessMemoryInfo(h, &mut pmc, pmc.cb) != 0 && GetProcessTimes(h, &mut created, &mut exited, &mut kernel, &mut user) != 0;
        CloseHandle(h);
        let ticks = |f: FILETIME| ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64;
        ok.then(|| (pmc.WorkingSetSize as f64 / GIB, ticks(kernel) + ticks(user)))
    }
}

#[cfg(windows)]
/// Windows' GPU memory counters, per card and per process: cheap to read every few seconds.
pub struct GpuCounters {
    query: PDH_HQUERY,
    used: PDH_HCOUNTER,
    shared: PDH_HCOUNTER,
    proc_used: PDH_HCOUNTER,
    proc_shared: PDH_HCOUNTER,
    names: std::collections::HashMap<u32, bool>,
}

#[cfg(windows)]
unsafe impl Send for GpuCounters {}

#[cfg(windows)]
/// (instance name, value) for every instance of a wildcard counter.
unsafe fn read_array(counter: PDH_HCOUNTER) -> Vec<(String, i64)> {
    unsafe {
        let (mut size, mut count) = (0u32, 0u32);
        PdhGetFormattedCounterArrayW(counter, PDH_FMT_LARGE, &mut size, &mut count, std::ptr::null_mut());
        if size == 0 {
            return vec![];
        }
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        let items = buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
        if PdhGetFormattedCounterArrayW(counter, PDH_FMT_LARGE, &mut size, &mut count, items) != 0 {
            return vec![];
        }
        std::slice::from_raw_parts(items, count as usize)
            .iter()
            .filter(|i| i.FmtValue.CStatus == 0)
            .map(|i| {
                let mut n = 0;
                while *i.szName.add(n) != 0 {
                    n += 1;
                }
                (String::from_utf16_lossy(std::slice::from_raw_parts(i.szName, n)), i.FmtValue.Anonymous.largeValue)
            })
            .collect()
    }
}

#[cfg(windows)]
/// "pid_20844_luid_..." -> 20844
fn pid_of(instance: &str) -> Option<u32> {
    instance.strip_prefix("pid_")?.split('_').next()?.parse().ok()
}

#[cfg(windows)]
fn is_engine(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return false;
        }
        let mut buf = [0u16; 520];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0;
        CloseHandle(h);
        ok && String::from_utf16_lossy(&buf[..len as usize]).to_ascii_lowercase().ends_with(r"\strata.exe") || {
            let p = String::from_utf16_lossy(&buf[..len as usize]).to_ascii_lowercase();
            ok && (p.ends_with(r"\llama-server.exe") || p.ends_with(r"\basalt.exe"))
        }
    }
}

#[cfg(windows)]
const GIB: f64 = (1u64 << 30) as f64;

#[cfg(windows)]
impl GpuCounters {
    /// The text model engines seen in the last reading.
    pub fn engines(&self) -> Vec<u32> {
        self.names.iter().filter(|(_, engine)| **engine).map(|(p, _)| *p).collect()
    }

    pub fn open() -> Option<GpuCounters> {
        unsafe {
            let mut query: PDH_HQUERY = std::ptr::null_mut();
            if PdhOpenQueryW(std::ptr::null(), 0, &mut query) != 0 {
                return None;
            }
            let add = |path: &str| {
                let mut c: PDH_HCOUNTER = std::ptr::null_mut();
                (PdhAddEnglishCounterW(query, wide(path).as_ptr(), 0, &mut c) == 0).then_some(c)
            };
            let (Some(used), Some(shared)) = (add(r"\GPU Adapter Memory(*)\Dedicated Usage"), add(r"\GPU Adapter Memory(*)\Shared Usage")) else {
                PdhCloseQuery(query);
                return None;
            };
            let proc_used = add(r"\GPU Process Memory(*)\Dedicated Usage").unwrap_or(std::ptr::null_mut());
            let proc_shared = add(r"\GPU Process Memory(*)\Shared Usage").unwrap_or(std::ptr::null_mut());
            PdhCollectQueryData(query);
            Some(GpuCounters { query, used, shared, proc_used, proc_shared, names: Default::default() })
        }
    }

    pub fn read(&mut self) -> Option<GpuMem> {
        unsafe {
            if PdhCollectQueryData(self.query) != 0 {
                return None;
            }
            let used = read_array(self.used).iter().map(|x| x.1).max()? as f64 / GIB;
            let shared = read_array(self.shared).iter().map(|x| x.1).max().unwrap_or(0) as f64 / GIB;
            let mut m = GpuMem { used, shared, qwen_dedicated: None, qwen_shared: None };
            if !self.proc_used.is_null() {
                let ded = read_array(self.proc_used);
                let sh = read_array(self.proc_shared);
                let mut seen = vec![];
                let mut per: Vec<(u32, f64)> = vec![];
                for (name, v) in &ded {
                    let Some(pid) = pid_of(name) else { continue };
                    seen.push(pid);
                    match per.iter_mut().find(|p| p.0 == pid) {
                        Some(p) => p.1 += *v as f64 / GIB,
                        None => per.push((pid, *v as f64 / GIB)),
                    }
                    let engine = *self.names.entry(pid).or_insert_with(|| is_engine(pid));
                    if engine {
                        *m.qwen_dedicated.get_or_insert(0.0) += *v as f64 / GIB;
                        let s: i64 = sh.iter().filter(|(n, _)| n == name).map(|x| x.1).sum();
                        *m.qwen_shared.get_or_insert(0.0) += s as f64 / GIB;
                    }
                }
                self.names.retain(|p, _| seen.contains(p));
                *PROC_VRAM.lock().unwrap_or_else(|e| e.into_inner()) = per;
            }
            Some(m)
        }
    }
}

#[cfg(windows)]
impl Drop for GpuCounters {
    fn drop(&mut self) {
        unsafe { PdhCloseQuery(self.query) };
    }
}

#[cfg(windows)]
/// The process listening on a local TCP port (IPv4), from Windows' connection table: no request to the server.
pub fn port_owner(port: u16) -> Option<u32> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER};
    use windows_sys::Win32::Networking::WinSock::AF_INET;
    let mut size: u32 = 0;
    unsafe { GetExtendedTcpTable(std::ptr::null_mut(), &mut size, 0, AF_INET as u32, TCP_TABLE_OWNER_PID_LISTENER, 0) };
    if size == 0 {
        return None;
    }
    // u32 words keep the table aligned; a little extra in case it grew between the two calls
    let mut buf = vec![0u32; size as usize / 4 + 64];
    let mut size = (buf.len() * 4) as u32;
    if unsafe { GetExtendedTcpTable(buf.as_mut_ptr().cast(), &mut size, 0, AF_INET as u32, TCP_TABLE_OWNER_PID_LISTENER, 0) } != 0 {
        return None;
    }
    let table = buf.as_ptr() as *const MIB_TCPTABLE_OWNER_PID;
    let n = unsafe { (*table).dwNumEntries } as usize;
    let rows: &[MIB_TCPROW_OWNER_PID] = unsafe { std::slice::from_raw_parts((*table).table.as_ptr(), n) };
    rows.iter().find(|r| u16::from_be((r.dwLocalPort & 0xffff) as u16) == port).map(|r| r.dwOwningPid)
}

#[cfg(windows)]
/// The process at the other end of a connection on this PC: the one whose own port is `theirs`, connected to `ours`.
pub fn peer_process(theirs: u16, ours: u16) -> Option<u32> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_CONNECTIONS};
    use windows_sys::Win32::Networking::WinSock::AF_INET;
    let mut size: u32 = 0;
    unsafe { GetExtendedTcpTable(std::ptr::null_mut(), &mut size, 0, AF_INET as u32, TCP_TABLE_OWNER_PID_CONNECTIONS, 0) };
    if size == 0 {
        return None;
    }
    let mut buf = vec![0u32; size as usize / 4 + 256];
    let mut size = (buf.len() * 4) as u32;
    if unsafe { GetExtendedTcpTable(buf.as_mut_ptr().cast(), &mut size, 0, AF_INET as u32, TCP_TABLE_OWNER_PID_CONNECTIONS, 0) } != 0 {
        return None;
    }
    let table = buf.as_ptr() as *const MIB_TCPTABLE_OWNER_PID;
    let n = unsafe { (*table).dwNumEntries } as usize;
    let rows: &[MIB_TCPROW_OWNER_PID] = unsafe { std::slice::from_raw_parts((*table).table.as_ptr(), n) };
    let port = |p: u32| u16::from_be((p & 0xffff) as u16);
    rows.iter().find(|r| port(r.dwLocalPort) == theirs && port(r.dwRemotePort) == ours).map(|r| r.dwOwningPid).filter(|p| *p != 0)
}

#[cfg(windows)]
/// The same for a connection to this PC's IPv6 address, ::1.
pub fn peer_process6(theirs: u16, ours: u16) -> Option<u32> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{GetExtendedTcpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCP6TABLE_OWNER_PID, TCP_TABLE_OWNER_PID_CONNECTIONS};
    use windows_sys::Win32::Networking::WinSock::AF_INET6;
    let mut size: u32 = 0;
    unsafe { GetExtendedTcpTable(std::ptr::null_mut(), &mut size, 0, AF_INET6 as u32, TCP_TABLE_OWNER_PID_CONNECTIONS, 0) };
    if size == 0 {
        return None;
    }
    let mut buf = vec![0u32; size as usize / 4 + 256];
    let mut size = (buf.len() * 4) as u32;
    if unsafe { GetExtendedTcpTable(buf.as_mut_ptr().cast(), &mut size, 0, AF_INET6 as u32, TCP_TABLE_OWNER_PID_CONNECTIONS, 0) } != 0 {
        return None;
    }
    let table = buf.as_ptr() as *const MIB_TCP6TABLE_OWNER_PID;
    let n = unsafe { (*table).dwNumEntries } as usize;
    let rows: &[MIB_TCP6ROW_OWNER_PID] = unsafe { std::slice::from_raw_parts((*table).table.as_ptr(), n) };
    let port = |p: u32| u16::from_be((p & 0xffff) as u16);
    rows.iter().find(|r| port(r.dwLocalPort) == theirs && port(r.dwRemotePort) == ours).map(|r| r.dwOwningPid).filter(|p| *p != 0)
}

#[cfg(windows)]
/// A process's program name, without ".exe".
pub fn process_name(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut n = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut n) != 0;
        CloseHandle(h);
        let path = ok.then(|| String::from_utf16_lossy(&buf[..n as usize]))?;
        std::path::Path::new(&path).file_stem().map(|s| s.to_string_lossy().to_string())
    }
}

/// Rust opens every socket so that programs started later don't get it (close-on-exec): nothing to do on Linux.
#[cfg(unix)]
pub fn keep_private<S>(_s: &S) {}

#[cfg(unix)]
pub fn clone_private(s: &std::net::TcpStream) -> std::io::Result<std::net::TcpStream> {
    s.try_clone()
}

#[cfg(windows)]
/// Keep a socket out of the programs this one starts. Windows gives a new program a copy of every inheritable handle,
/// accepted connections included: the app at the other end then never sees its connection close.
pub fn keep_private(s: &impl std::os::windows::io::AsRawSocket) {
    use windows_sys::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation};
    unsafe { SetHandleInformation(s.as_raw_socket() as usize as HANDLE, HANDLE_FLAG_INHERIT, 0) };
}

#[cfg(windows)]
/// A second handle to a connection, kept private too: Windows makes copies inheritable even when the original isn't.
pub fn clone_private(s: &std::net::TcpStream) -> std::io::Result<std::net::TcpStream> {
    let c = s.try_clone()?;
    keep_private(&c);
    Ok(c)
}

#[cfg(windows)]
/// A process's private memory (GiB) and how long it has run (seconds).
pub fn proc_info(pid: u32) -> Option<(f64, f64)> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
    use windows_sys::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
    use windows_sys::Win32::System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut pmc: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        let mem_ok = GetProcessMemoryInfo(h, &mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX as *mut PROCESS_MEMORY_COUNTERS, pmc.cb) != 0;
        let (mut created, mut exited, mut kernel, mut user): (FILETIME, FILETIME, FILETIME, FILETIME) = std::mem::zeroed();
        let time_ok = GetProcessTimes(h, &mut created, &mut exited, &mut kernel, &mut user) != 0;
        CloseHandle(h);
        if !mem_ok || !time_ok {
            return None;
        }
        let mut now: FILETIME = std::mem::zeroed();
        GetSystemTimeAsFileTime(&mut now);
        let ticks = |f: FILETIME| ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64;
        let up = ticks(now).saturating_sub(ticks(created)) as f64 / 1e7;
        Some((pmc.PrivateUsage as f64 / (1u64 << 30) as f64, up))
    }
}

#[cfg(windows)]
/// When a process started (Windows' own clock), to tell it from a later one with the same id.
pub fn started_at(pid: u32) -> Option<u64> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let (mut created, mut exited, mut kernel, mut user): (FILETIME, FILETIME, FILETIME, FILETIME) = std::mem::zeroed();
        let ok = GetProcessTimes(h, &mut created, &mut exited, &mut kernel, &mut user) != 0;
        CloseHandle(h);
        ok.then_some(((created.dwHighDateTime as u64) << 32) | created.dwLowDateTime as u64)
    }
}

#[cfg(windows)]
/// Wait until a process has ended, at most this long. False: it's still there.
pub fn ended(pid: u32, within: std::time::Duration) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
    unsafe {
        let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if h.is_null() {
            return true;
        }
        let r = WaitForSingleObject(h, within.as_millis() as u32) != WAIT_TIMEOUT;
        CloseHandle(h);
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_until_a_process_has_ended() {
        let mut p = std::process::Command::new(if cfg!(windows) { "ping" } else { "sleep" }).args(if cfg!(windows) { &["-n", "30", "127.0.0.1"][..] } else { &["30"] }).stdout(std::process::Stdio::null()).spawn().unwrap();
        let ms = std::time::Duration::from_millis;
        assert!(!ended(p.id(), ms(100)), "still running");
        p.kill().unwrap();
        assert!(ended(p.id(), ms(5000)));
    }

    #[test]
    fn finds_who_listens_on_a_port_and_reads_it() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        assert_eq!(port_owner(port), Some(std::process::id()));
        let (ram, up) = proc_info(std::process::id()).unwrap();
        assert!(ram > 0.0 && ram < 64.0, "{ram}");
        assert!((0.0..3600.0).contains(&up), "{up}");
        drop(l);
        assert_eq!(port_owner(port), None);
    }

    /// A program started while a request is open doesn't get its connection.
    #[cfg(unix)]
    #[test]
    fn copies_of_connections_stay_private() {
        use std::os::fd::AsRawFd;
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let _c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (a, _) = l.accept().unwrap();
        let copy = clone_private(&a).unwrap();
        for s in [&a, &copy] {
            assert_ne!(unsafe { libc::fcntl(s.as_raw_fd(), libc::F_GETFD) } & libc::FD_CLOEXEC, 0);
        }
    }

    /// A program started while a request is open doesn't get its connection.
    #[cfg(windows)]
    #[test]
    fn copies_of_connections_stay_private() {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Foundation::{GetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let _c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (a, _) = l.accept().unwrap();
        let copy = clone_private(&a).unwrap();
        for s in [&a, &copy] {
            let mut f = 0;
            assert!(unsafe { GetHandleInformation(s.as_raw_socket() as usize as HANDLE, &mut f) } != 0);
            assert_eq!(f & HANDLE_FLAG_INHERIT, 0);
        }
    }
}

#[cfg(test)]
mod cpu_tests {
    use super::*;

    #[test]
    fn cpu_load_is_the_share_of_time_not_idle() {
        let mut c = CpuLoad::default();
        assert_eq!(c.take(1_000, 2_000, vec![(7, 500)]), None, "nothing to compare with yet");
        let s = 10_000_000 * 1000; // plenty of time for any number of cores
        assert_eq!(c.take(1_000 + s / 4 * 3, 2_000 + s, vec![(7, 500 + s / 10), (8, s)]), Some(25.0));
        assert_eq!(c.models_pct, Some(10.0), "process 8 is new: nothing to compare yet");
        assert_eq!(c.take(1_000 + s / 4 * 3, 2_001 + s, vec![]), Some(25.0), "too soon to say");
        // and the real thing
        let mut c = CpuLoad::default();
        let me = [std::process::id()];
        c.read(&me);
        std::thread::sleep(std::time::Duration::from_millis(200));
        let (pct, models) = c.read(&me);
        assert!((0.0..=100.0).contains(&pct.unwrap()));
        let m = models.unwrap();
        assert!(m.ram > 0.001 && m.ram < 8.0 && m.cpu.unwrap() <= 100.0, "{m:?}");
        assert_eq!(c.read(&[]).1, None);
    }
}
