//! Small Win32 helpers: strings, theme, window styling and placement, clipboard, shell.

use std::path::Path;

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::DataExchange::*;
use windows_sys::Win32::System::LibraryLoader::*;
use windows_sys::Win32::System::Memory::*;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub use std::os::windows::process::CommandExt;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// A game, a film or a presentation fills the screen (what Windows itself goes by to hold back notifications).
pub fn full_screen() -> bool {
    if cfg!(test) {
        return false; // whatever is on the screen meanwhile
    }
    let mut st: QUERY_USER_NOTIFICATION_STATE = 0;
    unsafe { SHQueryUserNotificationState(&mut st) == 0 && matches!(st, QUNS_BUSY | QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE) }
}

pub fn now_filetime() -> u64 {
    let mut ft = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    unsafe { GetSystemTimeAsFileTime(&mut ft) };
    ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64
}

/// The taskbar's theme (Settings › Personalization › Colors › "Windows mode").
pub fn system_dark() -> bool {
    let mut val: u32 = 1;
    let mut len = 4u32;
    let rc = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize").as_ptr(),
                     wide("SystemUsesLightTheme").as_ptr(), RRF_RT_REG_DWORD, std::ptr::null_mut(),
                     &mut val as *mut u32 as *mut _, &mut len)
    };
    rc == ERROR_SUCCESS && val == 0
}

/// Dark or light native menus to match the taskbar (uxtheme's SetPreferredAppMode/FlushMenuThemes, as Explorer uses).
pub fn apply_menu_theme() {
    unsafe {
        let ux = LoadLibraryW(wide("uxtheme.dll").as_ptr());
        if ux.is_null() {
            return;
        }
        if let Some(f) = GetProcAddress(ux, 135 as *const u8) {
            let set_mode: extern "system" fn(i32) -> i32 = std::mem::transmute(f);
            set_mode(if system_dark() { 2 } else { 3 }); // ForceDark / ForceLight
        }
        if let Some(f) = GetProcAddress(ux, 136 as *const u8) {
            let flush: extern "system" fn() = std::mem::transmute(f);
            flush();
        }
    }
}

/// No Alt-Tab entry for the flyout (winit's skip_taskbar already removes the taskbar button).
pub fn style_flyout(hwnd: HWND) {
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, (ex | WS_EX_TOOLWINDOW as isize) & !(WS_EX_APPWINDOW as isize));
    }
}

/// The panel stays on top of other apps, except the full settings window (`under`) while that one is in use.
pub fn stack_panel(panel: HWND, under: Option<HWND>) {
    const KEEP: u32 = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    unsafe {
        match under {
            Some(w) => {
                SetWindowPos(panel, HWND_NOTOPMOST, 0, 0, 0, 0, KEEP);
                SetWindowPos(panel, w, 0, 0, 0, 0, KEEP);
            }
            None => {
                SetWindowPos(panel, HWND_TOPMOST, 0, 0, 0, 0, KEEP);
            }
        }
    }
}

/// The main mouse button is held down right now.
pub fn button_down() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON};
    unsafe {
        let key = if GetSystemMetrics(SM_SWAPBUTTON) != 0 { VK_RBUTTON } else { VK_LBUTTON };
        GetAsyncKeyState(key as i32) < 0
    }
}

/// winit counts a window as being dragged until Windows says that moving it is over. When the button was let go before
/// Windows began, that never comes, and no later drag works. So it's said again once the button is up; when all went
/// well, this changes nothing.
pub fn end_drag_after(hwnd: isize) {
    std::thread::spawn(move || {
        while button_down() {
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
        unsafe { PostMessageW(hwnd as HWND, WM_EXITSIZEMOVE, 0, 0) };
    });
}

pub fn on_top(hwnd: HWND) -> bool {
    unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST != 0 }
}

/// Is the window in front one of ours, other than `panel` (the full settings window, or a file picker it opened)?
pub fn ours_in_front(panel: HWND) -> bool {
    unsafe {
        let w = GetForegroundWindow();
        let mut pid = 0;
        GetWindowThreadProcessId(w, &mut pid);
        !w.is_null() && w != panel && pid == std::process::id()
    }
}

pub struct Taskbar {
    pub edge: u32, // ABE_LEFT 0, ABE_TOP 1, ABE_RIGHT 2, ABE_BOTTOM 3
    pub rect: RECT,
}

pub fn taskbar() -> Taskbar {
    let mut abd: APPBARDATA = unsafe { std::mem::zeroed() };
    abd.cbSize = std::mem::size_of::<APPBARDATA>() as u32;
    let ok = unsafe { SHAppBarMessage(ABM_GETTASKBARPOS, &mut abd) };
    if ok == 0 {
        abd.uEdge = ABE_BOTTOM;
    }
    Taskbar { edge: abd.uEdge, rect: abd.rc }
}

pub fn work_area_at(x: i32, y: i32) -> RECT {
    unsafe {
        let mon = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        GetMonitorInfoW(mon, &mut mi);
        mi.rcWork
    }
}

/// Where a w×h flyout goes for a tray icon at (ax, ay): beside the taskbar, on whichever edge it is.
pub fn flyout_position(ax: i32, ay: i32, w: i32, h: i32, scale: f32) -> (i32, i32) {
    let tb = taskbar();
    let wa = work_area_at(ax, ay);
    let m = (12.0 * scale).round() as i32;
    let reach = (24.0 * scale).round() as i32;
    let (x, y) = match tb.edge {
        ABE_LEFT => (wa.left + m, ay + reach - h),
        ABE_RIGHT => (wa.right - w - m, ay + reach - h),
        ABE_TOP => (ax + reach - w, wa.top + m),
        _ => (ax + reach - w, wa.bottom - h - m),
    };
    (x.clamp(wa.left + m, (wa.right - w - m).max(wa.left + m)), y.clamp(wa.top + m, (wa.bottom - h - m).max(wa.top + m)))
}

/// The tray end of the taskbar, for opening the panel without a click (e.g. from a shortcut).
pub fn tray_corner() -> (i32, i32) {
    let tb = taskbar();
    match tb.edge {
        ABE_LEFT | ABE_RIGHT => ((tb.rect.left + tb.rect.right) / 2, tb.rect.bottom),
        _ => (tb.rect.right, (tb.rect.top + tb.rect.bottom) / 2),
    }
}

pub fn copy_text(owner: HWND, text: &str) {
    let w = wide(text);
    unsafe {
        if OpenClipboard(owner) == 0 {
            return;
        }
        EmptyClipboard();
        let mem = GlobalAlloc(GMEM_MOVEABLE, w.len() * 2);
        if !mem.is_null() {
            let p = GlobalLock(mem) as *mut u16;
            std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
            GlobalUnlock(mem);
            SetClipboardData(13 /* CF_UNICODETEXT */, mem as HANDLE);
        }
        CloseClipboard();
    }
}

pub fn shell_open(target: &str) {
    unsafe {
        ShellExecuteW(std::ptr::null_mut(), wide("open").as_ptr(), wide(target).as_ptr(), std::ptr::null(),
                      std::ptr::null(), SW_SHOWNORMAL);
    }
}

/// Start a program with arguments (as its own process, not a child of the tray's console).
pub fn shell_run(p: &Path, args: &str) {
    unsafe {
        ShellExecuteW(std::ptr::null_mut(), wide("open").as_ptr(), wide(&p.display().to_string()).as_ptr(), wide(args).as_ptr(),
                      std::ptr::null(), SW_SHOWNORMAL);
    }
}

pub fn shell_open_path(p: &Path) {
    shell_open(&p.display().to_string());
}

/// Show a file in Explorer, selected in its folder.
pub fn show_file(p: &Path) {
    shell_run(Path::new("explorer.exe"), &format!("/select,\"{}\"", p.display()));
}

/// 2026-12-22
pub fn today() -> String {
    let t = unsafe {
        let mut st = std::mem::zeroed();
        windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut st);
        st
    };
    format!("{:04}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay)
}

/// The local date and time, as numbers: year, month, day, hour, minute, second.
pub fn now_parts() -> [i32; 6] {
    let t = unsafe {
        let mut st = std::mem::zeroed();
        windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut st);
        st
    };
    [t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond].map(i32::from)
}

pub fn home() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var_os("USERPROFILE").unwrap_or_default())
}

/// Where programs keep this user's data.
pub fn local_data() -> Option<std::path::PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from)
}

/// Strata's folder there, with its launch settings in `launch`.
pub fn strata_data() -> Option<std::path::PathBuf> {
    Some(local_data()?.join("Strata"))
}

/// One of our own programs.
pub fn program(p: &Path) -> std::process::Command {
    std::process::Command::new(p)
}

/// How a script (.cmd) or a program is run.
pub fn script(p: &Path) -> std::process::Command {
    let mut c = std::process::Command::new("cmd.exe");
    c.args(["/d", "/c"]).arg(p);
    c
}

/// Everywhere the panel's windows are handled, as Linux does those things in its own way.
pub fn before_show(_hwnd: isize) {}

pub fn to_front(hwnd: isize) {
    if hwnd != 0 {
        unsafe { SetForegroundWindow(hwnd as _) };
    }
}

pub fn front() -> isize {
    unsafe { GetForegroundWindow() as isize }
}

pub fn show_quietly(hwnd: isize) {
    unsafe { ShowWindow(hwnd as _, SW_SHOWNOACTIVATE) };
}

pub fn hide(hwnd: isize) {
    unsafe { ShowWindow(hwnd as _, SW_HIDE) };
}

/// Only one tray at a time. Returns false if another copy already holds the mutex.
pub fn single_instance() -> bool {
    unsafe {
        let held = windows_sys::Win32::System::Threading::CreateMutexW(std::ptr::null(), 0, wide("Local\\QwkTray").as_ptr());
        let first = GetLastError() != ERROR_ALREADY_EXISTS;
        INSTANCE.store(held as usize, std::sync::atomic::Ordering::Relaxed);
        first
    }
}

static INSTANCE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Let go of the one-at-a-time lock, for the installer that is about to replace this program.
pub fn release_instance() {
    let held = INSTANCE.swap(0, std::sync::atomic::Ordering::Relaxed);
    if held != 0 {
        unsafe { CloseHandle(held as HANDLE) };
    }
}

/// "14:32" for a unix time, in this computer's time zone.
pub fn local_clock(unix: f64) -> String {
    use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    let t = ((unix + 11_644_473_600.0) * 10_000_000.0) as u64;
    let ft = FILETIME { dwLowDateTime: t as u32, dwHighDateTime: (t >> 32) as u32 };
    unsafe {
        let mut utc: SYSTEMTIME = std::mem::zeroed();
        let mut local: SYSTEMTIME = std::mem::zeroed();
        if FileTimeToSystemTime(&ft, &mut utc) == 0 || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) == 0 {
            return String::new();
        }
        format!("{:02}:{:02}", local.wHour, local.wMinute)
    }
}

/// The first of `dirs` that exists, or the user's own folder. Without one, Windows opens the folder the tray was started
/// in, which is often System32.
pub fn first_dir(dirs: &[&Path]) -> std::path::PathBuf {
    let home = || std::env::var_os("USERPROFILE").map(std::path::PathBuf::from).unwrap_or_default();
    dirs.iter().find(|d| d.is_absolute() && d.is_dir()).map(|d| d.to_path_buf()).unwrap_or_else(home)
}

pub const GGUF_FILES: (&str, &str) = ("Add a llama.cpp model", "GGUF models (*.gguf)\0*.gguf\0All files\0*.*\0\0");
pub const BASALT_FILES: (&str, &str) = ("Add a Basalt model", "Basalt models (*.basalt)\0*.basalt\0\0");
pub const START_FILES: (&str, &str) = ("The file you start the app with", "Start files (*.bat, *.cmd, *.exe)\0*.bat;*.cmd;*.exe\0\0");

/// The Open dialog for one file (modal to `owner`), opened in `dir`. None when cancelled.
/// It returns once the dialog is closed, so never call this or `pick_folder` on the window's own thread.
pub fn pick_file(owner: isize, (title, filter): (&str, &str), dir: &Path) -> Option<std::path::PathBuf> {
    use windows_sys::Win32::UI::Controls::Dialogs::{GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW};
    let mut buf = vec![0u16; 1024];
    let filter: Vec<u16> = filter.encode_utf16().collect();
    let dir = wide(&dir.display().to_string());
    let title = wide(title);
    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.hwndOwner = owner as _;
    ofn.lpstrFilter = filter.as_ptr();
    ofn.lpstrFile = buf.as_mut_ptr();
    ofn.nMaxFile = buf.len() as u32;
    ofn.lpstrInitialDir = dir.as_ptr();
    ofn.lpstrTitle = title.as_ptr();
    ofn.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;
    if unsafe { GetOpenFileNameW(&mut ofn) } == 0 {
        return None;
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(std::path::PathBuf::from(String::from_utf16_lossy(&buf[..n])))
}

/// For the self-test: our open dialog with this title, what its address bar says, and closing it.
#[cfg(feature = "self-test")]
pub fn dialog(title: &str) -> Option<isize> {
    let h = unsafe { FindWindowW(wide("#32770").as_ptr(), wide(title).as_ptr()) };
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(h, &mut pid) };
    (!h.is_null() && pid == std::process::id()).then_some(h as isize)
}

#[cfg(feature = "self-test")]
pub fn texts_in(dialog: isize) -> String {
    unsafe extern "system" fn each(h: HWND, out: LPARAM) -> i32 {
        let mut b = [0u16; 300];
        let n = unsafe { GetWindowTextW(h, b.as_mut_ptr(), b.len() as i32) }.max(0) as usize;
        let t = String::from_utf16_lossy(&b[..n]);
        if t.starts_with("Address: ") {
            unsafe { *(out as *mut String) = t };
        }
        1
    }
    let mut out = String::new();
    unsafe { EnumChildWindows(dialog as _, Some(each), &mut out as *mut String as LPARAM) };
    out
}

#[cfg(feature = "self-test")]
pub fn close(dialog: isize) {
    unsafe { PostMessageW(dialog as _, WM_CLOSE, 0, 0) };
}

/// Windows' dialogs need this on the thread that opens them.
pub fn dialog_thread() {
    use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
    unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
}

/// The folder browser (modal to `owner`). None when cancelled.
pub fn pick_folder(owner: isize, title: &str) -> Option<std::path::PathBuf> {
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{SHBrowseForFolderW, SHGetPathFromIDListW, BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, BROWSEINFOW};
    let title = wide(title);
    let mut bi: BROWSEINFOW = unsafe { std::mem::zeroed() };
    bi.hwndOwner = owner as _;
    bi.lpszTitle = title.as_ptr();
    bi.ulFlags = BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE;
    let list = unsafe { SHBrowseForFolderW(&bi) };
    if list.is_null() {
        return None;
    }
    let mut buf = vec![0u16; 1024];
    let ok = unsafe { SHGetPathFromIDListW(list, buf.as_mut_ptr()) } != 0;
    unsafe { CoTaskMemFree(list as _) };
    if !ok {
        return None;
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(std::path::PathBuf::from(String::from_utf16_lossy(&buf[..n])))
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_file_dialog_never_opens_in_system32() {
        let (t, gone) = (std::env::temp_dir(), std::path::Path::new(r"C:\no such folder\at all"));
        assert_eq!(super::first_dir(&[gone, &t]), t);
        // nothing known yet: the user's own folder
        assert_eq!(super::first_dir(&["".as_ref(), gone]), std::path::PathBuf::from(std::env::var_os("USERPROFILE").unwrap()));
    }
}
