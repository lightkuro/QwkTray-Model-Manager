//! QwkTemp.exe: reads the processor's temperature for QwkTray, and nothing else.
//!
//! Windows keeps the sensor from normal programs. PawnIO, a signed driver, reads it for administrators and Windows'
//! services only, so this runs as a service of its own instead of QwkTray having those rights. It takes no orders
//! from other programs: once a second it writes one number where everyone can read it (temp_link.rs), and it ends when
//! no QwkTray wants it. PawnIO's modules can change some processor settings too; this only ever calls their reads.
//!
//! --install <folder>   (as administrator) sets it up from the downloaded files in <folder>
//! --remove             (as administrator) takes it off again. PawnIO stays: other programs may use it.
//! --service            what Windows starts
#![windows_subsystem = "windows"]

#[path = "../temp_link.rs"]
mod temp_link;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use temp_link::*;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
use windows_sys::Win32::Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash};
use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Memory::*;
use windows_sys::Win32::System::Services::*;
use windows_sys::Win32::System::SystemInformation::{GetSystemDirectoryW, GetTickCount64};
use windows_sys::Win32::System::Threading::*;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let end = match args.first().map(String::as_str) {
        Some("--install") => args.get(1).map_or(Err(10), |d| install(Path::new(d))),
        Some("--remove") => remove(),
        Some("--service") => serve(),
        _ => Ok(()), // started by hand: nothing to do
    };
    std::process::exit(end.err().unwrap_or(0));
}

// ---- the sensor --------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
enum Cpu {
    Amd,
    Intel,
}

impl Cpu {
    /// PawnIO's module for it (AMD's covers every Ryzen, Threadripper and Epyc).
    fn module(self) -> &'static str {
        match self {
            Cpu::Amd => "AMDFamily17.bin",
            Cpu::Intel => "IntelMSR.bin",
        }
    }
}

/// The processor's maker and family, and its name, from the processor itself.
fn cpu() -> Option<(Cpu, String)> {
    use std::arch::x86_64::__cpuid;
    let v = __cpuid(0);
    let maker: Vec<u8> = [v.ebx, v.edx, v.ecx].iter().flat_map(|r| r.to_le_bytes()).collect();
    let eax = __cpuid(1).eax;
    let family = (eax >> 8 & 0xF) + (eax >> 20 & 0xFF);
    let name: Vec<u8> = (0x8000_0002..=0x8000_0004u32)
        .flat_map(|i| {
            let r = __cpuid(i);
            [r.eax, r.ebx, r.ecx, r.edx]
        })
        .flat_map(u32::to_le_bytes)
        .take_while(|b| *b != 0)
        .collect();
    let kind = match maker.as_slice() {
        b"AuthenticAMD" if (0x17..=0x1A).contains(&family) => Cpu::Amd,
        b"GenuineIntel" => Cpu::Intel,
        _ => return None,
    };
    Some((kind, String::from_utf8_lossy(&name).into_owned()))
}

/// °C from a Ryzen's temperature register. Bits 21 up are eighths of a degree; two other fields say it's 49 too high;
/// a few early models add an offset of their own (Linux' k10temp has the same list).
fn ryzen(reg: u32, name: &str) -> f64 {
    let shifted = reg & 0x8_0000 != 0 || reg & 0x3_0000 == 0x3_0000;
    let extra = match name {
        n if ["1600X", "1700X", "1800X"].iter().any(|m| n.contains(m)) => 20.0,
        n if n.contains("2700X") => 10.0,
        n if n.contains("Threadripper 19") || n.contains("Threadripper 29") => 27.0,
        _ => 0.0,
    };
    (reg >> 21) as f64 * 0.125 - if shifted { 49.0 } else { 0.0 } - extra
}

/// °C from Intel's: how far the whole chip is below its limit, and that limit.
fn intel(status: u64, target: u64) -> Option<f64> {
    let limit = (target >> 16 & 0xFF) as f64;
    (status >> 31 & 1 == 1 && limit > 50.0).then(|| limit - (status >> 16 & 0x7F) as f64)
}

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

/// PawnIO with the module for this processor loaded.
struct Sensor {
    device: Handle,
    cpu: Cpu,
    name: String,
    /// monitoring programs take turns with this one, by custom: reading a Ryzen takes two steps
    turn: Option<Handle>,
}

fn open_device() -> Option<Handle> {
    let h = unsafe {
        CreateFileW(wide(r"\\?\GLOBALROOT\Device\PawnIO").as_ptr(), GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE,
                    null(), OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, null_mut())
    };
    (h != INVALID_HANDLE_VALUE).then_some(Handle(h))
}

const LOAD: u32 = 41394 << 16 | 0x821 << 2;
const CALL: u32 = 41394 << 16 | 0x841 << 2;

impl Sensor {
    fn open(dir: &Path) -> Result<Self, i32> {
        let (cpu, name) = cpu().ok_or(14)?;
        let device = open_device().ok_or(13)?;
        let module = std::fs::read(dir.join(cpu.module())).map_err(|_| 16)?;
        let mut n = 0;
        let ok = unsafe { DeviceIoControl(device.0, LOAD, module.as_ptr().cast(), module.len() as u32, null_mut(), 0, &mut n, null_mut()) };
        if ok == 0 {
            return Err(14);
        }
        let turn = (cpu == Cpu::Amd).then(|| {
            let sd = Security::new("D:(A;;GA;;;WD)");
            Handle(unsafe { CreateMutexW(&sd.attributes(), 0, wide(r"Global\Access_PCI").as_ptr()) })
        });
        Ok(Sensor { device, cpu, name, turn: turn.filter(|t| !t.0.is_null()) })
    }

    /// Call one of the module's reads: a name of 32 bytes, then what to read. One number comes back.
    fn call(&self, what: &str, at: u64) -> Option<u64> {
        let mut ask = [0u8; 40];
        ask[..what.len()].copy_from_slice(what.as_bytes());
        ask[32..].copy_from_slice(&at.to_le_bytes());
        let (mut out, mut n) = (0u64, 0u32);
        let ok = unsafe { DeviceIoControl(self.device.0, CALL, ask.as_ptr().cast(), 40, (&raw mut out).cast(), 8, &mut n, null_mut()) };
        (ok != 0 && n == 8).then_some(out)
    }

    fn read(&self) -> Option<f64> {
        let t = match self.cpu {
            Cpu::Intel => intel(self.call("ioctl_read_msr", 0x1B1)?, self.call("ioctl_read_msr", 0x1A2)?)?,
            Cpu::Amd => {
                let mine = self.turn.as_ref().map(|t| unsafe { WaitForSingleObject(t.0, 200) });
                if !matches!(mine, None | Some(WAIT_OBJECT_0 | WAIT_ABANDONED)) {
                    return None; // another program holds it: next time
                }
                let reg = self.call("ioctl_read_smn", 0x5_9800);
                if let Some(t) = &self.turn {
                    unsafe { ReleaseMutex(t.0) };
                }
                ryzen(reg? as u32, &self.name)
            }
        };
        (t > 0.0 && t < 130.0).then_some(t)
    }
}

// ---- where the reading goes ----------------------------------------------------------------------------------

/// Access rules in Windows' text form.
struct Security(PSECURITY_DESCRIPTOR);

impl Security {
    fn new(rules: &str) -> Self {
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        let ok = unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(wide(rules).as_ptr(), SDDL_REVISION_1, &mut sd, null_mut()) };
        assert!(ok != 0, "bad access rules");
        Security(sd)
    }

    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: self.0, bInheritHandle: 0 }
    }
}

impl Drop for Security {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0) };
    }
}

/// The memory other programs read the temperature from.
struct Board {
    map: Handle,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
}

impl Board {
    fn new(name: &str) -> Option<Self> {
        // Windows' services write; everyone signed in reads
        let sd = Security::new("D:P(A;;GA;;;SY)(A;;GA;;;OW)(A;;GR;;;AU)");
        unsafe {
            let map = CreateFileMappingW(INVALID_HANDLE_VALUE, &sd.attributes(), PAGE_READWRITE, 0, MAP_SIZE as u32, wide(name).as_ptr());
            if map.is_null() || GetLastError() == ERROR_ALREADY_EXISTS {
                if !map.is_null() {
                    CloseHandle(map); // someone else's
                }
                return None;
            }
            let map = Handle(map);
            let view = MapViewOfFile(map.0, FILE_MAP_WRITE, 0, 0, 0);
            (!view.Value.is_null()).then_some(Board { map, view })
        }
    }

    fn put(&self, t: Option<f64>) {
        let [magic, v] = t.map_or([0, 0], |t| pack(t, unsafe { GetTickCount64() }));
        let at = self.view.Value as *const AtomicU64;
        unsafe {
            (*at.add(1)).store(v, Ordering::Release);
            (*at).store(magic, Ordering::Release);
        }
    }
}

impl Drop for Board {
    fn drop(&mut self) {
        self.put(None);
        unsafe { UnmapViewOfFile(self.view) };
        let _ = &self.map;
    }
}

// ---- the service ---------------------------------------------------------------------------------------------

static STATUS: AtomicIsize = AtomicIsize::new(0);
static STOP: AtomicIsize = AtomicIsize::new(0);

fn say(state: u32) {
    let s = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING { SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN } else { 0 },
        dwWin32ExitCode: 0,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: 3000,
    };
    unsafe { SetServiceStatus(STATUS.load(Ordering::SeqCst) as _, &s) };
}

unsafe extern "system" fn control(what: u32, _: u32, _: *mut core::ffi::c_void, _: *mut core::ffi::c_void) -> u32 {
    if matches!(what, SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN) {
        unsafe { SetEvent(STOP.load(Ordering::SeqCst) as HANDLE) };
    }
    0
}

unsafe extern "system" fn service_main(_: u32, _: *mut *mut u16) {
    unsafe {
        STOP.store(CreateEventW(null(), 1, 0, null()) as isize, Ordering::SeqCst);
        STATUS.store(RegisterServiceCtrlHandlerExW(wide(SERVICE).as_ptr(), Some(control), null()) as isize, Ordering::SeqCst);
    }
    say(SERVICE_RUNNING);
    let stop = STOP.load(Ordering::SeqCst) as HANDLE;
    if let (Some(dir), Some(board)) = (own_dir(), Board::new(MAP)) {
        watch(&board, || Sensor::open(&dir).ok(), wanted, |t| unsafe { WaitForSingleObject(stop, t.as_millis() as u32) } != WAIT_TIMEOUT);
    }
    say(SERVICE_STOPPED);
}

/// Is a QwkTray running that wants the temperature?
fn wanted() -> bool {
    let h = unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, 0, wide(WANTED).as_ptr()) };
    let there = !h.is_null();
    if there {
        unsafe { CloseHandle(h) };
    }
    there
}

/// Once a second, until it's told to stop (`wait` says so) or nobody has wanted it for 15 seconds. A sensor that
/// stops answering, as after sleep, is opened again.
fn watch(board: &Board, open: impl Fn() -> Option<Sensor>, wanted: impl Fn() -> bool, wait: impl Fn(Duration) -> bool) {
    let (mut alone, mut missed) = (0, 0);
    let mut sensor = open();
    while alone < 15 {
        let t = sensor.as_ref().and_then(Sensor::read);
        missed = if t.is_some() { 0 } else { missed + 1 };
        if t.is_some() || missed >= 3 {
            board.put(t);
        }
        if missed > 0 && missed % 10 == 0 {
            sensor = None; // (closed before it's opened again)
            sensor = sensor.or_else(&open);
        }
        if wait(Duration::from_secs(1)) {
            return;
        }
        alone = if wanted() { 0 } else { alone + 1 };
    }
}

fn serve() -> Result<(), i32> {
    let mut name = wide(SERVICE);
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: name.as_mut_ptr(), lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW { lpServiceName: null_mut(), lpServiceProc: None },
    ];
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 { Err(17) } else { Ok(()) }
}

// ---- setting it up and taking it off -------------------------------------------------------------------------

fn own_dir() -> Option<PathBuf> {
    Some(std::env::current_exe().ok()?.parent()?.to_path_buf())
}

/// Asked of Windows, not of the environment: that one belongs to the user, and this runs as administrator.
fn program_files() -> Option<PathBuf> {
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath};
    let mut p: *mut u16 = null_mut();
    unsafe {
        let ok = SHGetKnownFolderPath(&FOLDERID_ProgramFiles, 0, null_mut(), &mut p) == 0;
        let len = if ok { (0..).take_while(|i| *p.add(*i) != 0).count() } else { 0 };
        let out = ok.then(|| PathBuf::from(String::from_utf16_lossy(std::slice::from_raw_parts(p, len))));
        CoTaskMemFree(p.cast());
        out
    }
}

fn sha256(data: &[u8]) -> String {
    let mut out = [0u8; 32];
    let rc = unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, null(), 0, data.as_ptr(), data.len() as u32, out.as_mut_ptr(), 32) };
    if rc != 0 { String::new() } else { out.iter().map(|b| format!("{b:02x}")).collect() }
}

/// Copy a downloaded file into `dir`, if it's exactly the published one. It's read once and written from memory: the
/// folder it comes from is the user's, so it could change between a check and a copy.
fn take(f: &File, from: &Path, dir: &Path) -> Result<PathBuf, i32> {
    let data = std::fs::read(from.join(f.name)).map_err(|_| 10)?;
    if sha256(&data) != f.sha256 {
        return Err(10);
    }
    let to = dir.join(f.name);
    std::fs::write(&to, data).map_err(|_| 16)?;
    Ok(to)
}

fn wait_for<T>(secs: u64, f: impl Fn() -> Option<T>) -> Option<T> {
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(x) = f() {
            return Some(x);
        }
        if Instant::now() > end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

fn install(from: &Path) -> Result<(), i32> {
    cpu().ok_or(14)?;
    let scm = Scm::open()?; // only an administrator can
    let dir = program_files().ok_or(16)?.join(FOLDER);
    scm.remove();
    let r = put_in(&dir, from, &scm);
    if r.is_err() {
        scm.remove();
        clear(&dir);
    }
    r
}

fn put_in(dir: &Path, from: &Path, scm: &Scm) -> Result<(), i32> {
    std::fs::create_dir_all(dir).map_err(|_| 16)?;
    let zip = take(&MODULES, from, dir)?;
    unpack_modules(&zip, dir)?;
    // PawnIO itself, unless another program brought it
    if open_device().is_none() {
        let setup = take(&DRIVER, from, dir)?;
        let end = Command::new(&setup).args(["-install", "-silent"]).current_dir(dir).spawn().ok().and_then(|c| {
            let c = std::cell::RefCell::new(c);
            wait_for(120, || c.borrow_mut().try_wait().ok().flatten())
        });
        let _ = std::fs::remove_file(&setup);
        if !matches!(end.and_then(|s| s.code()), Some(0 | 3010)) {
            return Err(12);
        }
        wait_for(15, open_device).ok_or(13)?;
    }
    // it has to work before anything stays
    let sensor = Sensor::open(dir)?;
    wait_for(5, || sensor.read()).ok_or(15)?;
    drop(sensor);
    let exe = dir.join(HELPER);
    let me = std::env::current_exe().map_err(|_| 16)?;
    wait_for(5, || std::fs::copy(&me, &exe).ok()).ok_or(16)?;
    scm.add(&exe)
}

/// The two modules out of the zip, with Windows' own tar.
fn unpack_modules(zip: &Path, dir: &Path) -> Result<(), i32> {
    use std::os::windows::process::CommandExt;
    let mut sys = [0u16; 260];
    let n = unsafe { GetSystemDirectoryW(sys.as_mut_ptr(), 260) } as usize;
    let tar = PathBuf::from(String::from_utf16_lossy(&sys[..n])).join("tar.exe");
    let all = dir.join("unpacked");
    let _ = std::fs::remove_dir_all(&all);
    std::fs::create_dir_all(&all).map_err(|_| 16)?;
    let ok = Command::new(tar).args(["-xf", &format!("..\\{}", MODULES.name)]).current_dir(&all).creation_flags(CREATE_NO_WINDOW).status().is_ok_and(|s| s.success());
    let found = |name: &str| find(&all, name, 3);
    let r = [Cpu::Amd, Cpu::Intel].iter().try_for_each(|c| {
        let from = found(c.module()).filter(|_| ok).ok_or(10)?;
        std::fs::copy(from, dir.join(c.module())).map(|_| ()).map_err(|_| 16)
    });
    if let Some(l) = found("COPYING") {
        let _ = std::fs::copy(l, dir.join("PawnIO modules license.txt"));
    }
    let _ = std::fs::remove_dir_all(&all);
    let _ = std::fs::remove_file(zip);
    r
}

fn find(dir: &Path, name: &str, deep: u32) -> Option<PathBuf> {
    let all: Vec<PathBuf> = std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).collect();
    let here = all.iter().find(|p| p.is_file() && p.file_name().is_some_and(|n| n.eq_ignore_ascii_case(name))).cloned();
    here.or_else(|| all.iter().filter(|p| deep > 0 && p.is_dir()).find_map(|d| find(d, name, deep - 1)))
}

/// Delete its folder, and QwkTray's above it if that leaves it empty.
fn clear(dir: &Path) {
    let _ = wait_for(5, || (!dir.exists() || std::fs::remove_dir_all(dir).is_ok()).then_some(()));
    if let Some(up) = dir.parent() {
        let _ = std::fs::remove_dir(up);
    }
}

fn remove() -> Result<(), i32> {
    Scm::open()?.remove();
    let dir = program_files().ok_or(16)?.join(FOLDER);
    clear(&dir);
    if dir.exists() { Err(16) } else { Ok(()) }
}

/// Windows' list of services.
struct Scm(SC_HANDLE);
struct Service(SC_HANDLE);

impl Drop for Scm {
    fn drop(&mut self) {
        unsafe { CloseServiceHandle(self.0) };
    }
}
impl Drop for Service {
    fn drop(&mut self) {
        unsafe { CloseServiceHandle(self.0) };
    }
}

impl Scm {
    fn open() -> Result<Self, i32> {
        let h = unsafe { OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE) };
        if h.is_null() { Err(11) } else { Ok(Scm(h)) }
    }

    fn add(&self, exe: &Path) -> Result<(), i32> {
        let line = format!("\"{}\" --service", exe.display());
        let h = unsafe {
            CreateServiceW(self.0, wide(SERVICE).as_ptr(), wide("QwkTray CPU temperature").as_ptr(), SERVICE_ALL_ACCESS, SERVICE_WIN32_OWN_PROCESS,
                           SERVICE_DEMAND_START, SERVICE_ERROR_NORMAL, wide(&line).as_ptr(), null(), null_mut(), null(), null(), null())
        };
        if h.is_null() {
            return Err(17);
        }
        let s = Service(h);
        let mut about = wide("Reads the processor's temperature for QwkTray, through PawnIO. Runs only while QwkTray wants it.");
        let about = SERVICE_DESCRIPTIONW { lpDescription: about.as_mut_ptr() };
        // of all a service may do, it keeps one right: sharing memory with programs of the signed-in user
        let mut rights = wide("SeCreateGlobalPrivilege\0");
        let rights = SERVICE_REQUIRED_PRIVILEGES_INFOW { pmszRequiredPrivileges: rights.as_mut_ptr() };
        // Windows and administrators: everything. Whoever is signed in here: look, and start it
        let rules = Security::new("D:(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)(A;;CCLCRPLORC;;;IU)");
        let ok = unsafe {
            ChangeServiceConfig2W(s.0, SERVICE_CONFIG_DESCRIPTION, (&raw const about).cast()) != 0
                && ChangeServiceConfig2W(s.0, SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO, (&raw const rights).cast()) != 0
                && SetServiceObjectSecurity(s.0, DACL_SECURITY_INFORMATION, rules.0) != 0
        };
        if ok { Ok(()) } else { Err(17) }
    }

    /// Stop it and take it off the list, if it's there.
    fn remove(&self) {
        let h = unsafe { OpenServiceW(self.0, wide(SERVICE).as_ptr(), SERVICE_STOP | SERVICE_QUERY_STATUS | 0x1_0000 /* DELETE */) };
        if h.is_null() {
            return;
        }
        let s = Service(h);
        unsafe {
            let mut st: SERVICE_STATUS = std::mem::zeroed();
            ControlService(s.0, SERVICE_CONTROL_STOP, &mut st);
            wait_for(10, || {
                let mut st: SERVICE_STATUS = std::mem::zeroed();
                (QueryServiceStatus(s.0, &mut st) == 0 || st.dwCurrentState == SERVICE_STOPPED).then_some(())
            });
            DeleteService(s.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ryzens_register() {
        // 61.5 °C, plain; then the same with either sign that it's 49 too high
        let reg = |t: f64| ((t / 0.125) as u32) << 21;
        assert_eq!(ryzen(reg(61.5), "AMD Ryzen 7 5800X 8-Core Processor"), 61.5);
        assert_eq!(ryzen(reg(110.5) | 0x8_0000, "AMD Ryzen 7 5800X 8-Core Processor"), 61.5);
        assert_eq!(ryzen(reg(110.5) | 0x3_0000, "AMD Ryzen 9 9950X"), 61.5);
        assert_eq!(ryzen(reg(110.5) | 0x1_0000, "AMD Ryzen 9 9950X"), 110.5, "one of the two bits isn't that sign");
        assert_eq!(ryzen(reg(81.5), "AMD Ryzen 7 1800X Eight-Core Processor"), 61.5);
        assert_eq!(ryzen(reg(71.5), "AMD Ryzen 7 2700X Eight-Core Processor"), 61.5);
    }

    #[test]
    fn intels_registers() {
        assert_eq!(intel(1 << 31 | 42 << 16, 100 << 16), Some(58.0));
        assert_eq!(intel(42 << 16, 100 << 16), None, "not valid right now");
        assert_eq!(intel(1 << 31 | 42 << 16, 0), None, "no limit to count from");
    }

    #[test]
    fn this_pcs_processor_is_known() {
        let (kind, name) = cpu().expect("an AMD or Intel processor");
        assert_eq!(kind == Cpu::Amd, name.contains("AMD"), "{name}");
    }

    #[test]
    fn a_reading_goes_round_and_gets_old() {
        let bytes = |v: [u64; 2]| v.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>();
        let m = bytes(pack(61.625, 5_000_000));
        assert_eq!(unpack(&m, 5_000_900), Some(61.625));
        assert_eq!(unpack(&m, 5_010_001), None, "the helper stopped");
        assert_eq!(unpack(&bytes([0, 0]), 1000), None);
        assert_eq!(unpack(&m[..12], 5_000_900), None);
        assert_eq!(unpack(&bytes([1, pack(61.0, 5)[1]]), 6), None, "another version's");
    }

    #[test]
    fn only_the_published_files_are_taken() {
        let root = std::env::temp_dir().join(format!("qwktemp-{}", std::process::id()));
        let (from, to) = (root.join("from"), root.join("to"));
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        let f = File { url: "", name: "a.bin", size: 3, sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad" };
        assert_eq!(take(&f, &from, &to), Err(10), "not there");
        std::fs::write(from.join("a.bin"), "abd").unwrap();
        assert_eq!(take(&f, &from, &to), Err(10));
        assert!(!to.join("a.bin").exists());
        std::fs::write(from.join("a.bin"), "abc").unwrap();
        assert_eq!(std::fs::read(take(&f, &from, &to).unwrap()).unwrap(), b"abc");
        // found in a folder of the zip too, and the folder goes when it's removed
        std::fs::create_dir_all(to.join("x").join("y")).unwrap();
        std::fs::write(to.join("x").join("y").join("amdfamily17.BIN"), "m").unwrap();
        assert!(find(&to, "AMDFamily17.bin", 3).is_some() && find(&to, "IntelMSR.bin", 3).is_none());
        clear(&to);
        assert!(!to.exists() && from.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_second_helper_leaves_the_firsts_board_alone() {
        let name = format!(r"Local\QwkTempTest{}", std::process::id());
        let b = Board::new(&name).unwrap();
        b.put(Some(55.5));
        assert!(Board::new(&name).is_none());
        let v = unsafe { std::slice::from_raw_parts(b.view.Value as *const u8, MAP_SIZE) };
        assert_eq!(unpack(v, unsafe { GetTickCount64() }), Some(55.5));
        b.put(None);
        assert_eq!(unpack(v, unsafe { GetTickCount64() }), None);
    }

    #[test]
    fn it_ends_when_nobody_wants_it() {
        use std::cell::Cell;
        let b = Board::new(&format!(r"Local\QwkTempTestEnd{}", std::process::id())).unwrap();
        let (rounds, opened) = (Cell::new(0), Cell::new(0));
        let open = || { opened.set(opened.get() + 1); None };
        watch(&b, open, || rounds.get() < 40, |_| { rounds.set(rounds.get() + 1); false });
        assert_eq!(rounds.get(), 54, "15 rounds after the last one it was wanted in");
        assert_eq!(opened.get(), 6, "tried again every 10 rounds without a reading");
        // told to stop: at once
        rounds.set(0);
        watch(&b, open, || true, |_| { rounds.set(rounds.get() + 1); true });
        assert_eq!(rounds.get(), 1);
    }

    #[test]
    fn without_administrator_rights_nothing_is_touched() {
        if open_device().is_none() && Scm::open().is_err() {
            assert_eq!(install(Path::new(r"C:\nowhere")), Err(11));
            assert_eq!(remove(), Err(11));
        }
    }

    #[test]
    fn every_end_has_words() {
        for code in 10..=17 {
            assert!(ENDS.iter().any(|e| e.0 == code && !e.1.is_empty()));
        }
        assert_eq!(end_text(99), "It stopped unexpectedly.");
    }
}
