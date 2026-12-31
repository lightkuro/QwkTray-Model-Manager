//! The notification-area icon, its right-click menu, balloons, and the hidden window that receives
//! tray clicks, Explorer restarts, theme changes and commands from a second copy (`QwkTray.exe --stop`).

use std::cell::RefCell;

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{GetDpiForSystem, GetSystemMetricsForDpi};
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::win::{self, wide};

pub const CLASS: &str = "QwkTray.Message";
const WM_TRAY: u32 = WM_APP + 1;
const NIN_KEYSELECT_: u32 = WM_USER + 1;
pub const WM_IPC: u32 = WM_APP + 2;

pub enum Event {
    Click(i32, i32),
    Ipc(usize),
    ThemeChanged,
    Refresh,
}

type Handler = Box<dyn Fn(Event)>;

/// What the right-click menu shows; kept current by the app so the menu never has to wait on it.
#[derive(Clone, Default)]
pub struct MenuState {
    pub label: String,
    pub down: bool,
    pub ready: bool,
    pub unloaded: bool,
    pub busy: bool,
    pub autostart: bool,
    pub opencode: bool,
    pub chat: bool,
    /// multi-device sharing lends this PC's card: whether that's paused
    pub sharing: Option<bool>,
}

thread_local! {
    static HANDLER: RefCell<Option<std::rc::Rc<Handler>>> = const { RefCell::new(None) };
    static MENU: RefCell<MenuState> = RefCell::new(MenuState::default());
    static MENU_PICK: RefCell<Option<Box<dyn Fn(&'static str)>>> = const { RefCell::new(None) };
    static ICON_DATA: RefCell<Option<NOTIFYICONDATAW>> = const { RefCell::new(None) };
}

static mut TASKBAR_CREATED: u32 = 0;

macro_rules! sizes {
    ($s:literal) => {
        [
            (16, include_bytes!(concat!("../assets/tray-", $s, "-16.png")).as_slice()),
            (20, include_bytes!(concat!("../assets/tray-", $s, "-20.png")).as_slice()),
            (24, include_bytes!(concat!("../assets/tray-", $s, "-24.png")).as_slice()),
            (28, include_bytes!(concat!("../assets/tray-", $s, "-28.png")).as_slice()),
            (32, include_bytes!(concat!("../assets/tray-", $s, "-32.png")).as_slice()),
            (40, include_bytes!(concat!("../assets/tray-", $s, "-40.png")).as_slice()),
            (48, include_bytes!(concat!("../assets/tray-", $s, "-48.png")).as_slice()),
            (64, include_bytes!(concat!("../assets/tray-", $s, "-64.png")).as_slice()),
        ]
    };
}

static READY: [(i32, &[u8]); 8] = sizes!("ready");
static IDLE: [(i32, &[u8]); 8] = sizes!("idle");
static BUSY: [(i32, &[u8]); 8] = sizes!("busy");
static DOWN: [(i32, &[u8]); 8] = sizes!("down");
static ERROR: [(i32, &[u8]); 8] = sizes!("error");

/// A pixel-exact icon for `state` (ready | idle | busy | down | error) from the embedded PNGs.
pub fn icon(state: &str, size: i32) -> HICON {
    let set = match state {
        "ready" => &READY,
        "idle" => &IDLE,
        "busy" => &BUSY,
        "error" => &ERROR,
        _ => &DOWN,
    };
    let (_, png) = set.iter().find(|(s, _)| *s >= size).unwrap_or(&set[set.len() - 1]);
    unsafe { CreateIconFromResourceEx(png.as_ptr(), png.len() as u32, 1, 0x0003_0000, size, size, LR_DEFAULTCOLOR) }
}

pub fn small_icon_size() -> i32 {
    unsafe { GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForSystem()) }
}

pub struct Tray {
    pub hwnd: HWND,
    state: RefCell<(String, String)>,
}

impl Tray {
    pub fn create(handler: impl Fn(Event) + 'static, pick: impl Fn(&'static str) + 'static) -> Tray {
        HANDLER.with(|h| *h.borrow_mut() = Some(std::rc::Rc::new(Box::new(handler))));
        MENU_PICK.with(|p| *p.borrow_mut() = Some(Box::new(pick)));
        unsafe {
            TASKBAR_CREATED = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
            let hinst = GetModuleHandleW(std::ptr::null());
            let class = wide(CLASS);
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: hinst,
                lpszClassName: class.as_ptr(),
                ..std::mem::zeroed()
            };
            RegisterClassW(&wc);
            // A hidden top-level window (not message-only) so it also gets TaskbarCreated and WM_SETTINGCHANGE broadcasts.
            let hwnd = CreateWindowExW(WS_EX_TOOLWINDOW, class.as_ptr(), wide("QwkTray").as_ptr(), WS_POPUP,
                                       0, 0, 0, 0, std::ptr::null_mut(), std::ptr::null_mut(), hinst, std::ptr::null());
            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd;
            nid.uID = 1;
            nid.uCallbackMessage = WM_TRAY;
            ICON_DATA.with(|d| *d.borrow_mut() = Some(nid));
            Tray { hwnd, state: RefCell::new((String::new(), String::new())) }
        }
    }

    /// Show or update the icon. `key` names what the icon shows; `make` draws it only when the key changed.
    pub fn set(&self, state: &str, make: impl FnOnce(i32) -> HICON, tip: &str) {
        let mut cur = self.state.borrow_mut();
        let first = cur.0.is_empty();
        if cur.0 == state && cur.1 == tip {
            return;
        }
        let icon_changed = cur.0 != state;
        *cur = (state.to_string(), tip.to_string());
        drop(cur);
        ICON_DATA.with(|d| {
            let mut d = d.borrow_mut();
            let nid = d.as_mut().unwrap();
            nid.uFlags = NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
            if icon_changed {
                let old = nid.hIcon;
                nid.hIcon = make(small_icon_size());
                nid.uFlags |= NIF_ICON;
                if !old.is_null() {
                    unsafe { DestroyIcon(old) };
                }
            }
            copy_into(&mut nid.szTip, tip);
            unsafe {
                if first {
                    nid.uFlags |= NIF_ICON;
                    Shell_NotifyIconW(NIM_ADD, nid);
                    nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                    Shell_NotifyIconW(NIM_SETVERSION, nid);
                } else {
                    Shell_NotifyIconW(NIM_MODIFY, nid);
                }
            }
        });
    }

    /// Re-add after Explorer restarts, and pick up a new DPI: forget the icon so the next refresh adds it again.
    fn readd(&self) {
        *self.state.borrow_mut() = (String::new(), String::new());
        ICON_DATA.with(|d| {
            let mut d = d.borrow_mut();
            let nid = d.as_mut().unwrap();
            if !nid.hIcon.is_null() {
                unsafe { DestroyIcon(nid.hIcon) };
                nid.hIcon = std::ptr::null_mut();
            }
        });
        dispatch(Event::Refresh);
    }

    pub fn notify(&self, title: &str, text: &str) {
        ICON_DATA.with(|d| {
            let mut d = d.borrow_mut();
            let nid = d.as_mut().unwrap();
            let mut n = *nid;
            n.uFlags = NIF_INFO;
            copy_into(&mut n.szInfoTitle, title);
            copy_into(&mut n.szInfo, text);
            n.dwInfoFlags = NIIF_USER | NIIF_LARGE_ICON | NIIF_RESPECT_QUIET_TIME;
            let size = unsafe { GetSystemMetricsForDpi(SM_CXICON, GetDpiForSystem()) } * 2;
            n.hBalloonIcon = app_icon(size);
            unsafe {
                Shell_NotifyIconW(NIM_MODIFY, &n);
                if !n.hBalloonIcon.is_null() {
                    DestroyIcon(n.hBalloonIcon);
                }
            }
        });
    }

    pub fn remove(&self) {
        ICON_DATA.with(|d| {
            if let Some(nid) = d.borrow().as_ref() {
                unsafe { Shell_NotifyIconW(NIM_DELETE, nid) };
            }
        });
    }

    pub fn set_menu(&self, m: MenuState) {
        MENU.with(|cur| *cur.borrow_mut() = m);
    }
}

/// The exe's own icon (the logo tile), at any size.
pub fn app_icon(size: i32) -> HICON {
    unsafe {
        LoadImageW(GetModuleHandleW(std::ptr::null()), 1 as _, IMAGE_ICON, size, size, LR_DEFAULTCOLOR) as HICON
    }
}

/// Give a window the exe's icon, for its taskbar button and Alt+Tab. Without one the taskbar shows the icon it
/// remembers for the exe's path, which after an update can be the old one.
pub fn set_window_icon(hwnd: HWND) {
    thread_local! {
        // made once and kept: the window uses them for as long as it's open
        static ICONS: RefCell<Option<(HICON, HICON)>> = const { RefCell::new(None) };
    }
    if hwnd.is_null() {
        return;
    }
    let (big, small) = ICONS.with(|i| {
        *i.borrow_mut().get_or_insert_with(|| unsafe {
            let dpi = GetDpiForSystem();
            (app_icon(GetSystemMetricsForDpi(SM_CXICON, dpi)), app_icon(GetSystemMetricsForDpi(SM_CXSMICON, dpi)))
        })
    });
    for (which, icon) in [(ICON_BIG, big), (ICON_SMALL, small)] {
        if !icon.is_null() {
            unsafe { SendMessageW(hwnd, WM_SETICON, which as usize, icon as isize) };
        }
    }
}

fn copy_into(dst: &mut [u16], s: &str) {
    let w: Vec<u16> = s.encode_utf16().take(dst.len() - 1).collect();
    dst[..w.len()].copy_from_slice(&w);
    dst[w.len()] = 0;
}

fn dispatch(ev: Event) {
    let h = HANDLER.with(|h| h.borrow().clone());
    if let Some(h) = h {
        h(ev);
    }
}

thread_local! {
    pub static TRAY_SELF: RefCell<Option<std::rc::Weak<Tray>>> = const { RefCell::new(None) };
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_TRAY {
        let event = (lparam & 0xFFFF) as u32;
        let x = (wparam & 0xFFFF) as u16 as i16 as i32;
        let y = ((wparam >> 16) & 0xFFFF) as u16 as i16 as i32;
        match event {
            NIN_SELECT | NIN_KEYSELECT_ => dispatch(Event::Click(x, y)),
            WM_CONTEXTMENU => popup(hwnd, x, y),
            _ => {}
        }
        return 0;
    }
    if msg == WM_IPC {
        dispatch(Event::Ipc(wparam));
        return 0;
    }
    if msg == unsafe { TASKBAR_CREATED } || msg == WM_DPICHANGED {
        TRAY_SELF.with(|t| {
            if let Some(t) = t.borrow().as_ref().and_then(|w| w.upgrade()) {
                t.readd();
            }
        });
        return 0;
    }
    if msg == WM_SETTINGCHANGE && lparam != 0 {
        let name = unsafe { std::slice::from_raw_parts(lparam as *const u16, 32) };
        let end = name.iter().position(|&c| c == 0).unwrap_or(32);
        if String::from_utf16_lossy(&name[..end]) == "ImmersiveColorSet" {
            dispatch(Event::ThemeChanged);
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// The right-click menu. Built fresh each time from the latest MenuState, on the window that owns it.
fn popup(hwnd: HWND, _x: i32, _y: i32) {
    let m = MENU.with(|m| m.borrow().clone());
    win::apply_menu_theme();
    const ITEMS: [&str; 12] = ["", "panel", "start", "stop", "unload", "load", "restart", "opencode", "autostart", "quit", "chat", "two-pause"];
    unsafe {
        let menu = CreatePopupMenu();
        let add = |id: usize, text: &str, enabled: bool, checked: bool| {
            let mut flags = MF_STRING;
            if !enabled {
                flags |= MF_GRAYED;
            }
            if checked {
                flags |= MF_CHECKED;
            }
            AppendMenuW(menu, flags, id, wide(text).as_ptr());
        };
        let sep = || {
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        };
        add(0, &m.label, false, false);
        sep();
        add(1, "Open panel", true, false);
        SetMenuDefaultItem(menu, 1, 0);
        sep();
        if m.down {
            add(2, "Start model", !m.busy, false);
        } else {
            add(3, "Stop model", !m.busy, false);
        }
        if m.ready {
            add(4, "Unload (free VRAM)", !m.busy, false);
        } else if m.unloaded {
            add(5, "Load model", !m.busy, false);
        }
        add(6, "Restart", !m.busy && !m.down, false);
        add(7, "Open OpenCode", m.opencode, false);
        if m.chat {
            add(10, "Open QwkChat", true, false);
        }
        if let Some(paused) = m.sharing {
            add(11, "Pause sharing with the other PC", true, paused);
        }
        sep();
        add(8, "Start with Windows", true, m.autostart);
        add(9, "Quit tray", true, false);

        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        let align = match win::taskbar().edge {
            ABE_LEFT => TPM_LEFTALIGN | TPM_BOTTOMALIGN,
            ABE_TOP => TPM_RIGHTALIGN | TPM_TOPALIGN,
            _ => TPM_RIGHTALIGN | TPM_BOTTOMALIGN,
        };
        SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenuEx(menu, align | TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY | TPM_WORKAREA,
                                   pt.x, pt.y, hwnd, std::ptr::null());
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
        if cmd > 0 && (cmd as usize) < ITEMS.len() {
            let name = ITEMS[cmd as usize];
            MENU_PICK.with(|p| {
                if let Some(p) = p.borrow().as_ref() {
                    p(name);
                }
            });
        }
    }
}

/// From a second copy: hand the command to the running tray. False if no tray is running.
pub fn send_to_running(code: usize) -> bool {
    unsafe {
        let hwnd = FindWindowW(wide(CLASS).as_ptr(), std::ptr::null());
        if hwnd.is_null() {
            return false;
        }
        AllowSetForegroundWindow(ASFW_ANY);
        PostMessageW(hwnd, WM_IPC, code, 0) != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The settings window's taskbar button must show the exe's icon, not what Windows remembers for its path.
    #[test]
    fn a_window_gets_the_icon() {
        unsafe {
            let (class, none) = (wide("STATIC"), std::ptr::null_mut());
            let w = CreateWindowExW(0, class.as_ptr(), std::ptr::null(), 0, 0, 0, 10, 10, none, none, none, std::ptr::null());
            assert!(!w.is_null());
            let get = |which: u32| SendMessageW(w, WM_GETICON, which as usize, 0);
            assert_eq!(get(ICON_BIG), 0);
            set_window_icon(w);
            assert_ne!(get(ICON_BIG), 0, "big icon");
            assert_ne!(get(ICON_SMALL), 0, "small icon");
            DestroyWindow(w);
        }
    }
}
