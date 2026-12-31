//! Machine readings on Linux: /proc for memory, processors and processes, NVIDIA's management library (part of its
//! driver) for NVIDIA cards, and the kernel's own files for AMD and Intel ones.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::{dl, proc};
use crate::sys::{Gpu, GpuMem, PROC_VRAM, Ram};

const GIB: f64 = (1u64 << 30) as f64;

fn text(p: impl AsRef<Path>) -> Option<String> {
    std::fs::read_to_string(p).ok().map(|s| s.trim().to_string())
}

fn number(p: impl AsRef<Path>) -> Option<f64> {
    text(p)?.parse().ok()
}

/// "Key:   123 kB" of a /proc file, in bytes.
fn kb(file: &str, key: &str) -> Option<f64> {
    let l = file.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))?;
    Some(l.split_ascii_whitespace().next()?.parse::<f64>().ok()? * 1024.0)
}

pub fn ram() -> Ram {
    let m = text("/proc/meminfo").unwrap_or_default();
    match (kb(&m, "MemTotal"), kb(&m, "MemAvailable")) {
        (Some(t), Some(a)) => Ram { used: (t - a) / GIB, total: t / GIB },
        _ => Ram::default(),
    }
}

/// The processors' time since the start, idle and altogether, in 100 ns.
pub fn cpu_times() -> Option<(u64, u64)> {
    let s = text("/proc/stat")?;
    let f: Vec<u64> = s.lines().next()?.strip_prefix("cpu")?.split_ascii_whitespace().filter_map(|x| x.parse().ok()).collect();
    let unit = 10_000_000 / proc::ticks_per_second();
    // (idle and waiting for the disk; guests' time is counted in the user's already)
    Some(((f.get(3)? + f.get(4)?) * unit, f.iter().take(8).sum::<u64>() * unit))
}

/// A process's RAM in use (GiB) and the CPU time it has had (100 ns, all cores).
pub fn proc_work(pid: u32) -> Option<(f64, u64)> {
    let s = proc::stat(pid)?;
    let rss = kb(&text(format!("/proc/{pid}/status"))?, "VmRSS")?;
    Some((rss / GIB, s.worked * (10_000_000 / proc::ticks_per_second())))
}

/// A process's private memory (GiB) and how long it has run (seconds).
pub fn proc_info(pid: u32) -> Option<(f64, f64)> {
    let m = text(format!("/proc/{pid}/status"))?;
    let up: f64 = text("/proc/uptime")?.split(' ').next()?.parse().ok()?;
    let private = kb(&m, "RssAnon")? + kb(&m, "VmSwap").unwrap_or(0.0);
    Some((private / GIB, (up - proc::stat(pid)?.started as f64 / proc::ticks_per_second() as f64).max(0.0)))
}

/// When a process started, to tell it from a later one with the same id. The time counts from the computer's start, so
/// which start that was is part of it.
pub fn started_at(pid: u32) -> Option<u64> {
    static BOOT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let boot = BOOT.get_or_init(|| {
        let id: String = text("/proc/sys/kernel/random/boot_id").unwrap_or_default().chars().filter(char::is_ascii_hexdigit).take(6).collect();
        u64::from_str_radix(&id, 16).unwrap_or(0) | 1
    });
    if !proc::runs(pid) {
        return None;
    }
    Some(boot << 40 | proc::stat(pid)?.started & 0xFF_FFFF_FFFF)
}

pub fn process_name(pid: u32) -> Option<String> {
    // (another user's program doesn't say which file it is, only its name)
    match proc::exe(pid) {
        Some(p) => p.file_name().map(|n| n.to_string_lossy().to_string()),
        None => text(format!("/proc/{pid}/comm")).filter(|n| !n.is_empty()),
    }
}

// ---- connections ------------------------------------------------------------------------------------------------------

/// Rows of /proc/net/tcp or tcp6: own port, the other end's port, state, and the socket's number.
fn sockets(file: &str) -> Vec<(u16, u16, u8, u64)> {
    let port = |a: &str| u16::from_str_radix(a.rsplit(':').next()?, 16).ok();
    text(file)
        .unwrap_or_default()
        .lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_ascii_whitespace().collect();
            Some((port(f.get(1)?)?, port(f.get(2)?)?, u8::from_str_radix(f.get(3)?, 16).ok()?, f.get(9)?.parse().ok()?))
        })
        .collect()
}

/// The process that has a socket open: among this user's own, the others can't be looked into.
fn holder(socket: u64) -> Option<u32> {
    let want = PathBuf::from(format!("socket:[{socket}]"));
    // (the newest first: a server or an app that was just started is found sooner)
    let mut pids = proc::all();
    pids.sort_unstable_by(|a, b| b.cmp(a));
    pids.into_iter().find(|p| {
        std::fs::read_dir(format!("/proc/{p}/fd")).into_iter().flatten().flatten().any(|f| std::fs::read_link(f.path()).is_ok_and(|l| l == want))
    })
}

const LISTEN: u8 = 10;

pub fn port_owner(port: u16) -> Option<u32> {
    let s = sockets("/proc/net/tcp").into_iter().chain(sockets("/proc/net/tcp6")).find(|s| s.0 == port && s.2 == LISTEN)?;
    holder(s.3)
}

pub fn peer_process(theirs: u16, ours: u16) -> Option<u32> {
    // (a program that uses IPv6 sockets for everything is in the other list)
    let s = sockets("/proc/net/tcp").into_iter().chain(sockets("/proc/net/tcp6")).find(|s| (s.0, s.1) == (theirs, ours) && s.3 != 0)?;
    holder(s.3)
}

// ---- the graphics card ------------------------------------------------------------------------------------------------

type Device = *mut c_void;

/// The functions of NVIDIA's management library that are used here.
struct Nvml {
    lib: dl::HMODULE,
    shutdown: unsafe extern "C" fn() -> i32,
    memory: unsafe extern "C" fn(Device, *mut [u64; 3]) -> i32,
    temperature: unsafe extern "C" fn(Device, i32, *mut u32) -> i32,
    load: unsafe extern "C" fn(Device, *mut [u32; 2]) -> i32,
    compute: Option<Processes>,
    graphics: Option<Processes>,
    device: Device,
    name: String,
    driver: String,
    total: f64,
}

type Processes = unsafe extern "C" fn(Device, *mut u32, *mut ProcessInfo) -> i32;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcessInfo {
    pid: u32,
    used: u64,
    instance: u32,
    compute_instance: u32,
}

unsafe impl Send for Nvml {}

/// SAFETY: `F` is the function's real type.
unsafe fn function<F: Copy>(lib: dl::HMODULE, name: &str) -> Option<F> {
    let p = unsafe { dl::GetProcAddress(lib, format!("{name}\0").as_ptr()) }?;
    debug_assert_eq!(std::mem::size_of::<F>(), std::mem::size_of::<*mut c_void>());
    Some(unsafe { std::mem::transmute_copy(&p) })
}

impl Nvml {
    fn open() -> Option<Nvml> {
        unsafe {
            let lib = dl::LoadLibrary("libnvidia-ml.so.1");
            if lib.is_null() {
                return None;
            }
            let n = Self::with(lib);
            if n.is_none() {
                dl::FreeLibrary(lib);
            }
            n
        }
    }

    unsafe fn with(lib: dl::HMODULE) -> Option<Nvml> {
        type Text = unsafe extern "C" fn(*mut u8, u32) -> i32;
        type NameOf = unsafe extern "C" fn(Device, *mut u8, u32) -> i32;
        unsafe {
            let init: unsafe extern "C" fn() -> i32 = function(lib, "nvmlInit_v2")?;
            let shutdown: unsafe extern "C" fn() -> i32 = function(lib, "nvmlShutdown")?;
            let count: unsafe extern "C" fn(*mut u32) -> i32 = function(lib, "nvmlDeviceGetCount_v2")?;
            let handle: unsafe extern "C" fn(u32, *mut Device) -> i32 = function(lib, "nvmlDeviceGetHandleByIndex_v2")?;
            let memory: unsafe extern "C" fn(Device, *mut [u64; 3]) -> i32 = function(lib, "nvmlDeviceGetMemoryInfo")?;
            let (temperature, load) = (function(lib, "nvmlDeviceGetTemperature")?, function(lib, "nvmlDeviceGetUtilizationRates")?);
            let (name_of, version): (NameOf, Text) = (function(lib, "nvmlDeviceGetName")?, function(lib, "nvmlSystemGetDriverVersion")?);
            if init() != 0 {
                return None;
            }
            // the card with the most memory
            let (mut n, mut best) = (0, None::<(f64, Device)>);
            count(&mut n);
            for i in 0..n.min(16) {
                let (mut d, mut m): (Device, _) = (std::ptr::null_mut(), [0u64; 3]);
                if handle(i, &mut d) == 0 && memory(d, &mut m) == 0 && best.is_none_or(|b| m[0] as f64 > b.0) {
                    best = Some((m[0] as f64, d));
                }
            }
            let Some((total, device)) = best else {
                shutdown();
                return None;
            };
            let read = |ask: &dyn Fn(*mut u8, u32) -> i32| {
                let mut b = [0u8; 96];
                if ask(b.as_mut_ptr(), b.len() as u32) != 0 {
                    return String::new();
                }
                String::from_utf8_lossy(&b[..b.iter().position(|c| *c == 0).unwrap_or(b.len())]).into_owned()
            };
            let name = read(&|b, n| name_of(device, b, n));
            Some(Nvml {
                lib, shutdown, memory, temperature, load, device,
                compute: function(lib, "nvmlDeviceGetComputeRunningProcesses_v3"),
                graphics: function(lib, "nvmlDeviceGetGraphicsRunningProcesses_v3"),
                name: if name.to_ascii_uppercase().contains("NVIDIA") { name } else { format!("NVIDIA {name}") },
                driver: read(&|b, n| version(b, n)),
                total: total / GIB,
            })
        }
    }

    fn read(&self) -> Option<Now> {
        let mut m = [0u64; 3];
        if unsafe { (self.memory)(self.device, &mut m) } != 0 {
            return None;
        }
        let (mut t, mut l) = (0u32, [0u32; 2]);
        let temp = (unsafe { (self.temperature)(self.device, 0, &mut t) } == 0).then_some(t);
        let util = (unsafe { (self.load)(self.device, &mut l) } == 0).then_some(l[0]);
        // a program that computes and draws is in both lists, with the same number
        let mut per: Vec<(u32, f64)> = vec![];
        for ask in [self.compute, self.graphics].into_iter().flatten() {
            let mut list = [ProcessInfo::default(); 128];
            let mut n = list.len() as u32;
            if unsafe { ask(self.device, &mut n, list.as_mut_ptr()) } != 0 {
                continue;
            }
            for p in &list[..(n as usize).min(list.len())] {
                // (all ones: the driver doesn't say)
                if p.used != u64::MAX && !per.iter().any(|x| x.0 == p.pid) {
                    per.push((p.pid, p.used as f64 / GIB));
                }
            }
        }
        Some(Now { used: m[2] as f64 / GIB, shared: 0.0, temp, util, per })
    }
}

impl Drop for Nvml {
    fn drop(&mut self) {
        unsafe {
            (self.shutdown)();
            dl::FreeLibrary(self.lib);
        }
    }
}

/// One look at a card.
struct Now {
    used: f64,
    shared: f64,
    temp: Option<u32>,
    util: Option<u32>,
    per: Vec<(u32, f64)>,
}

/// A card the kernel's own driver tells about: /sys/class/drm/card*/device.
struct Kernel {
    dir: PathBuf,
    /// amdgpu's temperature files are here
    sensors: Option<PathBuf>,
    name: String,
    driver: String,
    total: f64,
}

fn cards() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir("/sys/class/drm")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_str().and_then(|n| n.strip_prefix("card")).is_some_and(|n| n.bytes().all(|c| c.is_ascii_digit())))
        .map(|e| e.path().join("device"))
        .collect();
    v.sort();
    v
}

/// A PCI device's name, from the list most systems have ("Navi 32 [Radeon RX 7700 XT / 7800 XT]": what's in the brackets).
fn pci_name(ids: &str, vendor: &str, device: &str) -> Option<String> {
    let (v, d) = (vendor.trim_start_matches("0x").to_ascii_lowercase(), device.trim_start_matches("0x").to_ascii_lowercase());
    let line = ids
        .lines()
        .skip_while(|l| !l.starts_with(&v))
        .skip(1)
        .take_while(|l| l.starts_with(['\t', '#']) || l.is_empty())
        .find_map(|l| l.strip_prefix('\t')?.strip_prefix(&d)?.strip_prefix("  "))?;
    Some(line.rsplit_once('[').and_then(|(_, n)| n.strip_suffix(']')).unwrap_or(line).to_string())
}

/// A temperature of a card by its label (amdgpu: edge, junction, mem).
fn sensor(d: &Path, label: &str) -> Option<u32> {
    let i = (1..=4).find(|i| text(d.join(format!("temp{i}_label"))).as_deref() == Some(label))?;
    number(d.join(format!("temp{i}_input"))).map(|t| (t / 1000.0).round() as u32)
}

impl Kernel {
    fn open() -> Option<Kernel> {
        let mut best: Option<Kernel> = None;
        for dir in cards() {
            // amdgpu says how much there is; Intel's drivers only do for cards with memory of their own (xe, i915 newer)
            let total = number(dir.join("mem_info_vram_total")).or_else(|| number(dir.join("tile0/physical_vram_size_bytes"))).unwrap_or(0.0) / GIB;
            if total < 0.1 || best.as_ref().is_some_and(|b| b.total >= total) {
                continue;
            }
            let (vendor, device) = (text(dir.join("vendor")).unwrap_or_default(), text(dir.join("device")).unwrap_or_default());
            let ids = ["/usr/share/hwdata/pci.ids", "/usr/share/misc/pci.ids"].iter().find_map(|p| std::fs::read(p).ok());
            let model = text(dir.join("product_name"))
                .filter(|n| !n.is_empty())
                .or_else(|| pci_name(&String::from_utf8_lossy(&ids?), &vendor, &device))
                .unwrap_or_else(|| "graphics card".into());
            let maker = match vendor.as_str() {
                "0x1002" => "AMD",
                "0x8086" => "Intel",
                "0x10de" => "NVIDIA",
                _ => "",
            };
            best = Some(Kernel {
                sensors: std::fs::read_dir(dir.join("hwmon")).ok().and_then(|mut d| Some(d.next()?.ok()?.path())),
                name: if model.contains(maker) { model } else { format!("{maker} {model}") },
                driver: text(dir.join("driver/module/version")).unwrap_or_default(),
                total,
                dir,
            });
        }
        best
    }

    fn read(&self) -> Option<Now> {
        // where it is on the PCI bus, as the processes' files name it
        let bus = std::fs::canonicalize(&self.dir).ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))?;
        let per: Vec<(u32, f64)> = proc::all().into_iter().filter_map(|p| Some((p, client_memory(p, &bus)?))).collect();
        let used = number(self.dir.join("mem_info_vram_used")).map(|b| b / GIB).unwrap_or_else(|| per.iter().map(|p| p.1).sum());
        Some(Now {
            used,
            shared: number(self.dir.join("mem_info_gtt_used")).unwrap_or(0.0) / GIB,
            temp: self.sensors.as_ref().and_then(|d| sensor(d, "edge")),
            util: number(self.dir.join("gpu_busy_percent")).map(|u| u as u32),
            per,
        })
    }
}

/// What a process has in the card's own memory (GiB), from what the kernel says of each time it opened the card.
fn client_memory(pid: u32, bus: &str) -> Option<f64> {
    let fds = std::fs::read_dir(format!("/proc/{pid}/fd")).ok()?;
    let mut clients: Vec<(String, f64)> = vec![];
    for f in fds.flatten() {
        if !std::fs::read_link(f.path()).is_ok_and(|l| l.starts_with("/dev/dri")) {
            continue;
        }
        let Some(info) = text(format!("/proc/{pid}/fdinfo/{}", f.file_name().to_string_lossy())) else { continue };
        if let Some((id, bytes)) = client(&info, bus) {
            if !clients.iter().any(|c| c.0 == id) {
                clients.push((id, bytes));
            }
        }
    }
    (!clients.is_empty()).then(|| clients.iter().map(|c| c.1).sum::<f64>() / GIB)
}

/// (which opening of the card this is, bytes in its memory)
fn client(info: &str, bus: &str) -> Option<(String, f64)> {
    let get = |k: &str| info.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix(':')).map(str::trim);
    if get("drm-pdev") != Some(bus) {
        return None;
    }
    let mut v = ["drm-memory-vram", "drm-resident-vram0", "drm-total-local0"].iter().find_map(|k| get(k))?.split(' ');
    let n: f64 = v.next()?.parse().ok()?;
    let unit = match v.next() {
        Some("KiB") => 1024.0,
        Some("MiB") => 1024.0 * 1024.0,
        _ => 1.0,
    };
    Some((get("drm-client-id")?.to_string(), n * unit))
}

enum Card {
    Nvidia(Nvml),
    Other(Kernel),
}

impl Card {
    fn open() -> Option<Card> {
        let (n, k) = (Nvml::open(), Kernel::open());
        match (n, k) {
            (Some(n), Some(k)) if k.total > n.total => Some(Card::Other(k)),
            (Some(n), _) => Some(Card::Nvidia(n)),
            (None, k) => k.map(Card::Other),
        }
    }
}

/// The card with the most memory: its full name, memory (GiB) and its driver's version.
pub fn gpu_card() -> Option<(String, f64, String)> {
    Some(match Card::open()? {
        Card::Nvidia(n) => (n.name.clone(), n.total, n.driver.clone()),
        Card::Other(k) => (k.name, k.total, k.driver),
    })
}

/// The hottest point on an AMD card's chip (NVIDIA's comes from hotspot.rs).
pub fn amd_hotspot() -> Option<u32> {
    cards().iter().filter_map(|c| Some(std::fs::read_dir(c.join("hwmon")).ok()?.next()?.ok()?.path())).find_map(|d| sensor(&d, "junction"))
}

/// The card's temperature and load at the last reading.
static LAST: Mutex<(Option<u32>, Option<u32>)> = Mutex::new((None, None));

/// What the memory reading doesn't have: the temperature and load, unless the model's server gave them.
pub fn complete(g: &mut Gpu) {
    let (temp, util) = *LAST.lock().unwrap_or_else(|e| e.into_inner());
    (g.temp, g.util) = (g.temp.or(temp), g.util.or(util));
}

fn is_engine(pid: u32) -> bool {
    process_name(pid).is_some_and(|n| ["strata", "llama-server", "basalt"].contains(&n.as_str()))
}

/// The card's memory, for everything and for each process.
pub struct GpuCounters {
    card: Card,
    names: std::collections::HashMap<u32, bool>,
}

impl GpuCounters {
    /// The text model engines seen in the last reading.
    pub fn engines(&self) -> Vec<u32> {
        self.names.iter().filter(|(_, engine)| **engine).map(|(p, _)| *p).collect()
    }

    pub fn open() -> Option<GpuCounters> {
        Some(GpuCounters { card: Card::open()?, names: Default::default() })
    }

    pub fn read(&mut self) -> Option<GpuMem> {
        let now = match &self.card {
            Card::Nvidia(n) => n.read(),
            Card::Other(k) => k.read(),
        }?;
        *LAST.lock().unwrap_or_else(|e| e.into_inner()) = (now.temp, now.util);
        let mut m = GpuMem { used: now.used, shared: now.shared, qwen_dedicated: None, qwen_shared: None };
        for (pid, gib) in &now.per {
            if *self.names.entry(*pid).or_insert_with(|| is_engine(*pid)) {
                *m.qwen_dedicated.get_or_insert(0.0) += gib;
            }
        }
        self.names.retain(|p, _| now.per.iter().any(|x| x.0 == *p));
        *PROC_VRAM.lock().unwrap_or_else(|e| e.into_inner()) = now.per;
        Some(m)
    }
}

// ---- the processor's temperature ----------------------------------------------------------------------------------------

/// The whole processor's temperature among the kernel's sensors, and the name of its driver.
pub fn cpu_temperature() -> Option<(f64, &'static str)> {
    cpu_temperature_in(Path::new("/sys/class/hwmon"))
}

fn cpu_temperature_in(root: &Path) -> Option<(f64, &'static str)> {
    // driver, and the label of the sensor that stands for all of it ("": the first one)
    const KNOWN: [(&str, &[&str]); 6] =
        [("k10temp", &["Tctl", "Tdie", ""]), ("zenpower", &["Tctl", "Tdie", ""]), ("coretemp", &["Package id 0", ""]), ("cpu_thermal", &[""]), ("soc_thermal", &[""]), ("acpitz", &[""])];
    let there: Vec<(String, PathBuf)> = std::fs::read_dir(root).ok()?.flatten().filter_map(|e| Some((text(e.path().join("name"))?, e.path()))).collect();
    KNOWN.iter().find_map(|(name, labels)| {
        let d = &there.iter().find(|t| t.0 == *name)?.1;
        labels.iter().find_map(|l| {
            let i = (1..=16).find(|i| if l.is_empty() { d.join(format!("temp{i}_input")).is_file() } else { text(d.join(format!("temp{i}_label"))).as_deref() == Some(l) })?;
            Some((number(d.join(format!("temp{i}_input")))? / 1000.0, *name))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_a_card_from_the_pci_list() {
        let ids = "# x\n1002  Advanced Micro Devices, Inc. [AMD/ATI]\n\t747e  Navi 32 [Radeon RX 7700 XT / 7800 XT]\n\t\t1002 0b36  Sub\n\t9999  Plain name\n10de  NVIDIA Corporation\n\t747e  Not this\n";
        assert_eq!(pci_name(ids, "0x1002", "0x747e").as_deref(), Some("Radeon RX 7700 XT / 7800 XT"));
        assert_eq!(pci_name(ids, "0x1002", "0x9999").as_deref(), Some("Plain name"));
        assert_eq!(pci_name(ids, "0x1002", "0x1234"), None);
    }

    #[test]
    fn reads_what_a_process_has_on_the_card() {
        let info = "pos:\t0\ndrm-driver:\tamdgpu\ndrm-client-id:\t57\ndrm-pdev:\t0000:03:00.0\ndrm-memory-vram:\t2048 KiB\n";
        assert_eq!(client(info, "0000:03:00.0"), Some(("57".into(), 2_097_152.0)));
        assert_eq!(client(info, "0000:04:00.0"), None);
        assert_eq!(client("pos:\t0\n", "0000:03:00.0"), None);
    }

    #[test]
    fn picks_the_sensor_of_the_whole_processor() {
        let root = std::env::temp_dir().join(format!("qt-hwmon-{}", std::process::id()));
        let put = |d: &str, files: &[(&str, &str)]| {
            std::fs::create_dir_all(root.join(d)).unwrap();
            files.iter().for_each(|(f, t)| std::fs::write(root.join(d).join(f), format!("{t}\n")).unwrap());
        };
        assert_eq!(cpu_temperature_in(&root), None);
        put("hwmon0", &[("name", "nvme"), ("temp1_input", "31000")]);
        put("hwmon1", &[("name", "acpitz"), ("temp1_input", "27800")]);
        assert_eq!(cpu_temperature_in(&root), Some((27.8, "acpitz")));
        put("hwmon2", &[("name", "coretemp"), ("temp1_label", "Core 0"), ("temp1_input", "50000"), ("temp2_label", "Package id 0"), ("temp2_input", "56000")]);
        assert_eq!(cpu_temperature_in(&root), Some((56.0, "coretemp")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn finds_a_connections_other_end() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        assert_eq!(peer_process(c.local_addr().unwrap().port(), l.local_addr().unwrap().port()), Some(std::process::id()));
        assert!(process_name(std::process::id()).is_some());
    }
}
