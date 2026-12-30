//! Settings › Extensions › CPU temperature: gets PawnIO and has the helper (src/bin/qwktemp.rs) set up, after a click
//! and Windows' own question for administrator approval. The tray itself never runs as administrator.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::Services::*;
use windows_sys::Win32::System::Threading::*;

use crate::net;
use crate::temp_link::*;
use crate::win::wide;

/// The extension is on: the poll thread keeps the helper running (`keep`).
pub static ON: AtomicBool = AtomicBool::new(false);

#[derive(Default)]
struct State {
    /// asks "Get it?"
    ask: bool,
    /// what it's doing now
    busy: Option<String>,
    error: String,
}

static STATE: Mutex<State> = Mutex::new(State { ask: false, busy: None, error: String::new() });

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

fn installed_exe() -> PathBuf {
    PathBuf::from(std::env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into())).join(FOLDER).join(HELPER)
}

pub fn here() -> bool {
    installed_exe().is_file()
}

/// Is PawnIO running already, from another program? Only administrators may open it, so "access denied" means yes.
fn driver_here() -> bool {
    use windows_sys::Win32::Storage::FileSystem::*;
    unsafe {
        let h = CreateFileW(wide(r"\\?\GLOBALROOT\Device\PawnIO").as_ptr(), GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null(),
                            OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, std::ptr::null_mut());
        if h != INVALID_HANDLE_VALUE {
            CloseHandle(h);
            return true;
        }
        GetLastError() == ERROR_ACCESS_DENIED
    }
}

fn question(driver: bool) -> String {
    let mb = |b: u64| format!("{:.1} MB", b as f64 / 1e6);
    let what = if driver {
        format!("Downloads PawnIO's modules ({}) from GitHub; the driver is already on this PC.", mb(MODULES.size))
    } else {
        format!("Downloads PawnIO 2.2.0 ({}) and its modules ({}) from GitHub. The driver then starts with Windows, until you uninstall PawnIO.", mb(DRIVER.size), mb(MODULES.size))
    };
    format!("{what}\nWindows asks for administrator approval once, for QwkTray's helper that reads the temperature. It runs only while QwkTray does.")
}

/// What the row shows: its line, and its state (ask | busy | here | none).
pub fn view() -> (String, &'static str) {
    let s = state();
    if let Some(b) = &s.busy {
        return (b.clone(), "busy");
    }
    if s.ask {
        return (question(driver_here()), "ask");
    }
    let here = here();
    let line = if !s.error.is_empty() {
        s.error.clone()
    } else if here {
        "Read through PawnIO. Add CPU temp to the panel in Panel.".into()
    } else {
        "Read the processor's temperature with no other program open. Needs PawnIO, a small signed driver.".into()
    };
    (line, if here { "here" } else { "none" })
}

/// `view`'s line only says what it is: nothing to answer, wait for or put right.
pub fn plain() -> bool {
    let s = state();
    !s.ask && s.busy.is_none() && s.error.is_empty()
}

pub fn ask(on: bool) {
    let mut s = state();
    s.ask = on && s.busy.is_none();
    s.error.clear();
}

/// Get it, or take it off (`get` false). Works on a thread of its own; `done` gets whether that went well.
pub fn go(get: bool, window: isize, redraw: impl Fn() + Send + 'static, done: impl FnOnce(bool) + Send + 'static) {
    {
        let mut s = state();
        if s.busy.is_some() {
            return;
        }
        *s = State { busy: Some(if get { "Downloading…" } else { "Waiting for administrator approval…" }.into()), ..Default::default() };
    }
    std::thread::spawn(move || {
        let r = if get { fetch_and_install(window, &redraw) } else { helper("--remove", window) };
        crate::log(&match &r {
            Ok(()) => format!("CPU temperature helper: {}", if get { "installed" } else { "removed" }),
            Err(e) => format!("CPU temperature helper: {e}"),
        });
        let ok = r.is_ok();
        *state() = State { error: r.err().unwrap_or_default(), ..Default::default() };
        done(ok);
    });
}

fn fetch_and_install(window: isize, redraw: &impl Fn()) -> Result<(), String> {
    let dir = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join(r"QwkTray\cpu-temperature");
    // (the helper checks the files again: they're in a folder any program of the user's can write to)
    let _ = std::fs::remove_dir_all(&dir);
    let ctl = net::Ctl::default();
    let mut r = Ok(());
    for f in [&MODULES, &DRIVER].iter().take(if driver_here() { 1 } else { 2 }) {
        let file = net::Remote { url: f.url.into(), name: f.name.into(), size: f.size, sha256: f.sha256.into() };
        r = net::fetch(&file, &dir.join(f.name), 0, &ctl).map_err(|e| format!("Couldn't download {}: {e}.", f.name));
        if r.is_err() {
            break;
        }
    }
    let r = r.and_then(|_| {
        state().busy = Some("Waiting for administrator approval, then setting it up…".into());
        redraw();
        helper(&format!("--install \"{}\"", dir.display()), window)
    });
    let _ = std::fs::remove_dir_all(&dir);
    r
}

/// Run the helper beside the tray as administrator, and wait for how it ended.
fn helper(args: &str, window: isize) -> Result<(), String> {
    let exe = std::env::current_exe().ok().and_then(|e| Some(e.parent()?.join(HELPER))).filter(|e| e.is_file());
    let exe = exe.ok_or(format!("{HELPER} is missing from QwkTray's folder. Install QwkTray again."))?;
    match run_as_admin(&exe, args, window)? {
        0 => Ok(()),
        code => Err(end_text(code).to_string()),
    }
}

fn run_as_admin(exe: &Path, args: &str, window: isize) -> Result<i32, String> {
    use windows_sys::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
    crate::win::dialog_thread();
    let (verb, file, args) = (wide("runas"), wide(&exe.display().to_string()), wide(args));
    unsafe {
        let mut i: SHELLEXECUTEINFOW = std::mem::zeroed();
        i.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        i.fMask = SEE_MASK_NOCLOSEPROCESS;
        i.hwnd = window as _; // so Windows' question comes to the front
        i.lpVerb = verb.as_ptr();
        i.lpFile = file.as_ptr();
        i.lpParameters = args.as_ptr();
        if ShellExecuteExW(&mut i) == 0 || i.hProcess.is_null() {
            return Err(match GetLastError() {
                ERROR_CANCELLED => "Not set up: it needs administrator approval.".into(),
                e => format!("Windows couldn't start {HELPER} (error {e})."),
            });
        }
        WaitForSingleObject(i.hProcess, INFINITE);
        let mut code = 0u32;
        let ok = GetExitCodeProcess(i.hProcess, &mut code) != 0;
        CloseHandle(i.hProcess);
        Ok(if ok { code as i32 } else { -1 })
    }
}

/// Called by the poll thread each round. While the extension is on, an event tells the helper it's wanted, and its
/// service is started when it isn't giving readings. When it's off or the tray ends, the event goes, and so does it.
pub struct Keeper {
    event: HANDLE,
    tried: Option<Instant>,
}

impl Keeper {
    pub fn new() -> Self {
        Keeper { event: std::ptr::null_mut(), tried: None }
    }

    pub fn keep(&mut self, reading: bool) {
        let on = ON.load(Ordering::Relaxed) && here();
        if on && self.event.is_null() {
            self.event = unsafe { CreateEventW(std::ptr::null(), 1, 0, wide(WANTED).as_ptr()) };
        } else if !on && !self.event.is_null() {
            unsafe { CloseHandle(self.event) };
            (self.event, self.tried) = (std::ptr::null_mut(), None);
        }
        if on && !reading && self.tried.is_none_or(|t| t.elapsed() > Duration::from_secs(20)) {
            let first = self.tried.is_none();
            self.tried = Some(Instant::now());
            if let Err(e) = start().map_err(|e| e.to_string()) {
                if first {
                    crate::log(&format!("CPU temperature helper didn't start (error {e})"));
                }
            }
        }
    }
}

fn start() -> Result<(), u32> {
    unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return Err(GetLastError());
        }
        let s = OpenServiceW(scm, wide(SERVICE).as_ptr(), SERVICE_START);
        let ok = !s.is_null() && StartServiceW(s, 0, std::ptr::null()) != 0;
        let e = GetLastError();
        if !s.is_null() {
            CloseServiceHandle(s);
        }
        CloseServiceHandle(scm);
        if ok || e == ERROR_SERVICE_ALREADY_RUNNING { Ok(()) } else { Err(e) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_says_what_it_will_download() {
        let q = question(false);
        assert!(q.contains("PawnIO 2.2.0 (3.4 MB)") && q.contains("(0.1 MB)") && q.contains("administrator"), "{q}");
        assert!(!question(true).contains("3.4 MB"));
    }

    #[test]
    fn asking_and_taking_it_back() {
        ask(true);
        assert_eq!(view().1, "ask");
        ask(false);
        assert_ne!(view().1, "ask");
    }

    /// The published files are still where they were, with the same size and checksum (nothing is run).
    /// `cargo test --bin QwkTray the_files_are_still_there -- --ignored`
    #[test]
    #[ignore]
    fn the_files_are_still_there() {
        let dir = std::env::temp_dir().join(format!("qwk-temp-files-{}", std::process::id()));
        for f in [&MODULES, &DRIVER] {
            let file = net::Remote { url: f.url.into(), name: f.name.into(), size: f.size, sha256: f.sha256.into() };
            net::fetch(&file, &dir.join(f.name), 0, &net::Ctl::default()).unwrap();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
