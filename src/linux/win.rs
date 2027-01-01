//! Windows, screens, clipboard and files on Linux: the functions win.rs has for Windows.
//!
//! The panel belongs beside the tray icon and on top of other windows. Wayland lets no program place its own windows,
//! X11 does, and GNOME and KDE both run X11 programs (XWayland). So the tray uses X11 where it's there. Without it, or with
//! QWKTRAY_WAYLAND=1, the panel is an ordinary window that the desktop places.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Mutex, OnceLock};

use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{Atom, AtomEnum, ClientMessageEvent, ConnectionExt as _, EventMask, KeyButMask, PropMode, Window};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

pub use crate::linux::CommandExt;

/// An X11 window's number; 0: none, or not on X11.
pub type HWND = isize;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RECT {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        _NET_ACTIVE_WINDOW,
        _NET_CURRENT_DESKTOP,
        _NET_WORKAREA,
        _NET_WM_PID,
        _NET_WM_STATE,
        _NET_WM_STATE_ABOVE,
        _NET_WM_STATE_FULLSCREEN,
        _NET_WM_STATE_SKIP_PAGER,
        _NET_WM_STATE_SKIP_TASKBAR,
        _NET_WM_USER_TIME,
    }
}

struct X {
    c: RustConnection,
    root: Window,
    atoms: Atoms,
}

impl X {
    fn open() -> Option<X> {
        std::env::var_os("DISPLAY").filter(|d| !d.is_empty())?;
        let (c, screen) = x11rb::connect(None).ok()?;
        let root = c.setup().roots.get(screen)?.root;
        let atoms = Atoms::new(&c).ok()?.reply().ok()?;
        Some(X { c, root, atoms })
    }

    fn numbers(&self, w: Window, what: Atom) -> Vec<u32> {
        let r = self.c.get_property(false, w, what, AtomEnum::ANY, 0, 1024).ok().and_then(|r| r.reply().ok());
        r.and_then(|r| Some(r.value32()?.collect())).unwrap_or_default()
    }

    fn active(&self) -> Window {
        self.numbers(self.root, self.atoms._NET_ACTIVE_WINDOW).first().copied().unwrap_or(0)
    }

    /// Ask the desktop for something about a window.
    fn ask(&self, w: Window, what: Atom, data: [u32; 5]) {
        let m = ClientMessageEvent::new(32, w, what, data);
        let _ = self.c.send_event(false, self.root, EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY, m);
        let _ = self.c.flush();
    }

    /// The screens, and the part of each that panels and docks leave free.
    fn screens(&self) -> Vec<(RECT, RECT)> {
        let all: Vec<RECT> = self
            .c
            .randr_get_monitors(self.root, true)
            .ok()
            .and_then(|r| r.reply().ok())
            .map(|r| r.monitors.iter().map(|m| rect(m.x as i32, m.y as i32, m.width as i32, m.height as i32)).collect())
            .unwrap_or_default();
        let desktop = self.numbers(self.root, self.atoms._NET_CURRENT_DESKTOP).first().copied().unwrap_or(0);
        // GTK's list has every screen's own free part; the older one has a single box around all of them
        let per_screen = self
            .c
            .intern_atom(true, format!("_GTK_WORKAREAS_D{desktop}").as_bytes())
            .ok()
            .and_then(|r| r.reply().ok())
            .filter(|r| r.atom != 0)
            .map(|r| self.numbers(self.root, r.atom))
            .unwrap_or_default();
        let (list, from) = if per_screen.len() >= 4 { (per_screen, 0) } else { (self.numbers(self.root, self.atoms._NET_WORKAREA), desktop as usize * 4) };
        let free: Vec<RECT> = list.get(from..).unwrap_or_default().chunks_exact(4).map(|a| rect(a[0] as i32, a[1] as i32, a[2] as i32, a[3] as i32)).collect();
        all.into_iter().map(|s| (s, free_part(s, &free))).collect()
    }
}

fn rect(x: i32, y: i32, w: i32, h: i32) -> RECT {
    RECT { left: x, top: y, right: x + w, bottom: y + h }
}

/// What the desktop leaves free of one screen: the free area that covers most of it.
fn free_part(s: RECT, free: &[RECT]) -> RECT {
    let cut = |f: &RECT| RECT { left: s.left.max(f.left), top: s.top.max(f.top), right: s.right.min(f.right), bottom: s.bottom.min(f.bottom) };
    let area = |r: &RECT| (r.right - r.left).max(0) as i64 * (r.bottom - r.top).max(0) as i64;
    free.iter().map(cut).max_by_key(area).filter(|r| area(r) > 0).unwrap_or(s)
}

fn x() -> Option<&'static X> {
    static CONNECTION: OnceLock<Option<X>> = OnceLock::new();
    if cfg!(test) || std::env::var_os("QWKTRAY_WAYLAND").is_some_and(|v| v == "1") {
        return None;
    }
    CONNECTION.get_or_init(X::open).as_ref()
}

/// The windows are X11's: they can be placed and kept on top.
pub fn on_x11() -> bool {
    x().is_some()
}

fn window(h: HWND) -> Option<(&'static X, Window)> {
    (h != 0).then(x).flatten().map(|x| (x, h as Window))
}

/// A game, a film or a presentation fills the screen. (One that runs on Wayland itself doesn't say.)
pub fn full_screen() -> bool {
    x().is_some_and(|x| {
        let w = x.active();
        w != 0 && x.numbers(w, x.atoms._NET_WM_STATE).contains(&x.atoms._NET_WM_STATE_FULLSCREEN)
    })
}

// ---- dark or light ----------------------------------------------------------------------------------------------------

static DARK: AtomicBool = AtomicBool::new(false);

/// The desktop's choice of dark or light (GNOME: Settings › Appearance), as `watch_theme` last saw it.
pub fn system_dark() -> bool {
    static FIRST: std::sync::Once = std::sync::Once::new();
    FIRST.call_once(|| DARK.store(color_scheme().unwrap_or(false), Ordering::Relaxed));
    DARK.load(Ordering::Relaxed)
}

const PORTAL: (&str, &str, &str) = ("org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop", "org.freedesktop.portal.Settings");
const APPEARANCE: (&str, &str) = ("org.freedesktop.appearance", "color-scheme");

/// 1 is "prefers dark".
fn scheme(v: &zbus::zvariant::Value) -> Option<bool> {
    match v {
        zbus::zvariant::Value::Value(v) => scheme(v), // (older portals wrap it twice)
        zbus::zvariant::Value::U32(n) => Some(*n == 1),
        _ => None,
    }
}

fn color_scheme() -> Option<bool> {
    if cfg!(test) {
        return None;
    }
    let ask = || {
        let c = zbus::blocking::connection::Builder::session().ok()?.method_timeout(std::time::Duration::from_secs(3)).build().ok()?;
        let v = c.call_method(Some(PORTAL.0), PORTAL.1, Some(PORTAL.2), "Read", &APPEARANCE).ok()?;
        let v: zbus::zvariant::OwnedValue = v.body().deserialize().ok()?;
        scheme(&v)
    };
    // a desktop without the portal: GNOME's own setting
    ask().or_else(|| {
        let out = std::process::Command::new("gsettings").args(["get", "org.gnome.desktop.interface", "color-scheme"]).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).contains("dark"))
    })
}

/// Call `changed` whenever the desktop switches between dark and light.
pub fn watch_theme(changed: impl Fn() + Send + 'static) {
    std::thread::spawn(move || {
        let watch = || -> zbus::Result<()> {
            let c = zbus::blocking::Connection::session()?;
            let p = zbus::blocking::Proxy::new(&c, PORTAL.0, PORTAL.1, PORTAL.2)?;
            for m in p.receive_signal_with_args("SettingChanged", &[(0, APPEARANCE.0), (1, APPEARANCE.1)])? {
                let (_, _, v): (String, String, zbus::zvariant::OwnedValue) = m.body().deserialize()?;
                if let Some(dark) = scheme(&v) {
                    if DARK.swap(dark, Ordering::Relaxed) != dark {
                        changed();
                    }
                }
            }
            Ok(())
        };
        if let Err(e) = watch() {
            crate::log(&format!("the desktop doesn't say when it changes between dark and light: {e}"));
        }
    });
}

/// The desktop's own font: the first of the usual ones that's here ("": whatever fontconfig says).
pub fn ui_font() -> &'static str {
    let out = std::process::Command::new("fc-list").args([":", "family"]).stdin(std::process::Stdio::null()).output();
    let here = out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    let here: Vec<&str> = here.lines().flat_map(|l| l.split(',')).map(str::trim).collect();
    ["Adwaita Sans", "Ubuntu Sans", "Ubuntu", "Cantarell", "Noto Sans", "DejaVu Sans"].into_iter().find(|f| here.contains(f)).unwrap_or("")
}

// ---- the panel's windows ------------------------------------------------------------------------------------------------

/// How a window starts: which desktop file it belongs to (for its icon), and for the panel, no place in the dock.
pub fn attributes(a: slint::winit_030::winit::window::WindowAttributes, in_dock: bool) -> slint::winit_030::winit::window::WindowAttributes {
    use slint::winit_030::winit::platform::{wayland::WindowAttributesExtWayland, x11::{WindowAttributesExtX11, WindowType}};
    if !on_x11() {
        return WindowAttributesExtWayland::with_name(a, "qwktray", "");
    }
    let a = WindowAttributesExtX11::with_name(a, "qwktray", "qwktray");
    if in_dock {
        return a;
    }
    // about where it goes, until its size is known
    let at = tray_corner();
    let at = flyout_position(at.0, at.1, 340, 420, 1.0);
    a.with_x11_window_type(vec![WindowType::Utility]).with_position(slint::winit_030::winit::dpi::PhysicalPosition::new(at.0, at.1))
}

/// X11 where it's there, also in a Wayland session (see the top).
pub fn event_loop() -> slint::winit_030::EventLoopBuilder {
    use slint::winit_030::winit::platform::x11::EventLoopBuilderExtX11;
    let mut b = slint::winit_030::winit::event_loop::EventLoop::with_user_event();
    if on_x11() {
        b.with_x11();
    }
    b
}

/// The panel isn't listed in the dock, the overview or Alt+Tab.
pub fn style_flyout(h: HWND) {
    if let Some((x, w)) = window(h) {
        x.ask(w, x.atoms._NET_WM_STATE, [1, x.atoms._NET_WM_STATE_SKIP_TASKBAR, x.atoms._NET_WM_STATE_SKIP_PAGER, 1, 0]);
    }
}

/// Call before a window of the panel is shown: the desktop reads how to treat it as it appears, and forgets it when it goes.
pub fn before_show(h: HWND) {
    if let Some((x, w)) = window(h) {
        let a = &x.atoms;
        let state = [a._NET_WM_STATE_ABOVE, a._NET_WM_STATE_SKIP_TASKBAR, a._NET_WM_STATE_SKIP_PAGER];
        let _ = x.c.change_property32(PropMode::REPLACE, w, a._NET_WM_STATE, AtomEnum::ATOM, &state);
        let _ = x.c.flush();
    }
}

/// The panel stays on top of other apps, except the full settings window (`under`) while that one is in use.
pub fn stack_panel(panel: HWND, under: Option<HWND>) {
    if let Some((x, w)) = window(panel) {
        x.ask(w, x.atoms._NET_WM_STATE, [under.is_none() as u32, x.atoms._NET_WM_STATE_ABOVE, 0, 1, 0]);
    }
}

/// The main mouse button is held down right now.
pub fn button_down() -> bool {
    match x() {
        Some(x) => x.c.query_pointer(x.root).ok().and_then(|r| r.reply().ok()).is_some_and(|p| p.mask.contains(KeyButMask::BUTTON1)),
        None => true, // (it can't be asked: a drag is only begun from a press anyway)
    }
}

/// (Windows needs a hand to end a drag.)
pub fn end_drag_after(_h: isize) {}

pub fn on_top(h: HWND) -> bool {
    window(h).is_none_or(|(x, w)| x.numbers(w, x.atoms._NET_WM_STATE).contains(&x.atoms._NET_WM_STATE_ABOVE))
}

/// The window in front, when it's an X11 one.
pub fn front() -> HWND {
    x().map(|x| x.active() as HWND).unwrap_or(0)
}

/// Is the window in front one of ours, other than `panel` (the full settings window)?
pub fn ours_in_front(panel: HWND) -> bool {
    let w = front();
    w != 0 && w != panel && window(w).is_some_and(|(x, w)| x.numbers(w, x.atoms._NET_WM_PID).first() == Some(&std::process::id()))
}

pub fn to_front(h: HWND) {
    if let Some((x, w)) = window(h) {
        // (2: as a pager asks, on the user's behalf. Otherwise GNOME only says that the window is ready)
        x.ask(w, x.atoms._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]);
    }
}

/// Show a window that was only hidden, without giving it the keyboard.
pub fn show_quietly(h: HWND) {
    if let Some((x, w)) = window(h) {
        before_show(h);
        let _ = x.c.change_property32(PropMode::REPLACE, w, x.atoms._NET_WM_USER_TIME, AtomEnum::CARDINAL, &[0]);
        let _ = x.c.map_window(w);
        let _ = x.c.flush();
    }
}

pub fn hide(h: HWND) {
    if let Some((x, w)) = window(h) {
        // (the desktop is told too, as the X11 rules ask)
        let e = x11rb::protocol::xproto::UnmapNotifyEvent { response_type: x11rb::protocol::xproto::UNMAP_NOTIFY_EVENT, sequence: 0, event: x.root, window: w, from_configure: false };
        let _ = x.c.unmap_window(w);
        let _ = x.c.send_event(false, x.root, EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY, e);
        let _ = x.c.flush();
    }
}

// ---- where the panel goes -----------------------------------------------------------------------------------------------

fn screen_at(px: i32, py: i32) -> (RECT, RECT) {
    let away = |s: &RECT| {
        let d = |v: i32, a: i32, b: i32| if v < a { a - v } else if v >= b { v - b + 1 } else { 0 } as i64;
        d(px, s.left, s.right) + d(py, s.top, s.bottom)
    };
    let all = rect(0, 0, 1 << 14, 1 << 14); // unknown: no limits worth the name
    x().map(X::screens).unwrap_or_default().into_iter().min_by_key(|s| away(&s.0)).unwrap_or((all, all))
}

pub fn work_area_at(x: i32, y: i32) -> RECT {
    screen_at(x, y).1
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Edge {
    Left,
    Top,
    Right,
    Bottom,
}

/// The side of the screen the desktop's bar is on. GNOME's is at the top; a dock elsewhere doesn't have the tray, so a bar at the
/// top or the bottom comes before one at the side.
fn bar(screen: RECT, free: RECT) -> Edge {
    let (top, bottom) = (free.top - screen.top, screen.bottom - free.bottom);
    let (left, right) = (free.left - screen.left, screen.right - free.right);
    match () {
        _ if gnome() || (top > 0 && bottom <= 0) => Edge::Top,
        _ if bottom > 0 => Edge::Bottom,
        _ if left > 0 && left >= right => Edge::Left,
        _ if right > 0 => Edge::Right,
        _ => Edge::Top,
    }
}

pub fn gnome() -> bool {
    !cfg!(test) && std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.to_ascii_uppercase().contains("GNOME"))
}

/// Where a w×h flyout goes for a tray icon at (ax, ay): beside the desktop's bar, on whichever side it is.
pub fn flyout_position(ax: i32, ay: i32, w: i32, h: i32, scale: f32) -> (i32, i32) {
    let (screen, free) = screen_at(ax, ay);
    place(bar(screen, free), free, (ax, ay), (w, h), scale)
}

fn place(edge: Edge, wa: RECT, (ax, ay): (i32, i32), (w, h): (i32, i32), scale: f32) -> (i32, i32) {
    let m = (8.0 * scale).round() as i32;
    let reach = (24.0 * scale).round() as i32;
    let (x, y) = match edge {
        Edge::Left => (wa.left + m, ay + reach - h),
        Edge::Right => (wa.right - w - m, ay + reach - h),
        Edge::Top => (ax + reach - w, wa.top + m),
        Edge::Bottom => (ax + reach - w, wa.bottom - h - m),
    };
    (x.clamp(wa.left + m, (wa.right - w - m).max(wa.left + m)), y.clamp(wa.top + m, (wa.bottom - h - m).max(wa.top + m)))
}

/// The end of the bar where tray icons are, for opening the panel without a click (from the app menu, say).
pub fn tray_corner() -> (i32, i32) {
    // the screen the pointer is on
    let at = x().and_then(|x| x.c.query_pointer(x.root).ok()?.reply().ok()).map(|p| (p.root_x as i32, p.root_y as i32)).unwrap_or((0, 0));
    let (screen, free) = screen_at(at.0, at.1);
    match bar(screen, free) {
        Edge::Left => (screen.left, screen.bottom),
        Edge::Top => (screen.right, screen.top),
        Edge::Right | Edge::Bottom => (screen.right - 1, screen.bottom - 1),
    }
}

// ---- clipboard, files, programs -----------------------------------------------------------------------------------------

pub fn copy_text(_owner: HWND, text: &str) {
    // kept: on Linux the text stays with the program it was copied in, for as long as that runs
    static CLIPBOARD: Mutex<Option<arboard::Clipboard>> = Mutex::new(None);
    let mut c = CLIPBOARD.lock().unwrap_or_else(|e| e.into_inner());
    if c.is_none() {
        *c = arboard::Clipboard::new().map_err(|e| crate::log(&format!("the clipboard can't be used: {e}"))).ok();
    }
    if let Some(Err(e)) = c.as_mut().map(|c| c.set_text(text)) {
        crate::log(&format!("couldn't copy: {e}"));
    }
}

/// Start a program that's on its own from then on.
fn start(mut c: std::process::Command, what: &str) {
    use std::process::Stdio;
    match c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).creation_flags(0).spawn() {
        // (one that has ended stays listed until it's asked about)
        Ok(mut child) => drop(std::thread::spawn(move || child.wait())),
        Err(e) => crate::log(&format!("couldn't open {what}: {e}")),
    }
}

/// Tell the desktop that the user is starting a program, so that its window may come to the front: otherwise GNOME opens it
/// behind the others and only says that it's ready. The answer is what the program has to know. (X11's startup notification,
/// which GNOME and KDE accept from a window on Wayland as well.)
fn announce(name: &str, desktop_file: &str) -> Option<String> {
    use x11rb::protocol::{Event, xproto::{CreateWindowAux, WindowClass}};
    let (c, screen) = x11rb::connect(None).ok()?;
    let root = c.setup().roots.get(screen)?.root;
    let atom = |n: &str| Some(c.intern_atom(false, n.as_bytes()).ok()?.reply().ok()?.atom);
    let (first, more) = (atom("_NET_STARTUP_INFO_BEGIN")?, atom("_NET_STARTUP_INFO")?);
    let w = c.generate_id().ok()?;
    let look = CreateWindowAux::new().override_redirect(1).event_mask(EventMask::PROPERTY_CHANGE);
    c.create_window(0, w, root, -10, -10, 1, 1, 0, WindowClass::INPUT_ONLY, 0, &look).ok()?;
    // what time it is for the desktop: a change of our own comes back with it
    c.change_property8(PropMode::REPLACE, w, more, AtomEnum::STRING, b"").ok()?;
    c.flush().ok()?;
    let until = std::time::Instant::now() + std::time::Duration::from_millis(500);
    let time = loop {
        match c.poll_for_event().ok()? {
            Some(Event::PropertyNotify(e)) if e.window == w => break e.time,
            Some(_) => {}
            None if std::time::Instant::now() >= until => return None,
            None => std::thread::sleep(std::time::Duration::from_millis(2)),
        }
    };
    let id = format!("qwktray-{}-{w}_TIME{time}", std::process::id());
    let text = format!("new: ID=\"{id}\" NAME=\"{name}\" SCREEN={screen} APPLICATION_ID=\"{desktop_file}.desktop\" TIMESTAMP={time}\0");
    for (i, part) in text.as_bytes().chunks(20).enumerate() {
        let mut data = [0u8; 20];
        data[..part.len()].copy_from_slice(part);
        c.send_event(false, root, EventMask::PROPERTY_CHANGE, ClientMessageEvent::new(8, w, if i == 0 { first } else { more }, data)).ok()?;
    }
    c.sync().ok()?;
    Some(id)
}

/// Open an address or a folder with the app the user has for it.
pub fn shell_open(target: &str) {
    let mut c = std::process::Command::new("xdg-open");
    c.arg(target);
    start(c, target);
}

/// A program of ours, or any other. What's inside an AppImage is only there while that copy of it runs, so one of ours is
/// started through the AppImage's file, as a copy of its own (linux/AppRun knows the names).
pub fn program(p: &Path) -> std::process::Command {
    let place = |k: &str| std::env::var_os(k).map(PathBuf::from);
    match (place("APPIMAGE"), place("APPDIR"), p.file_name()) {
        (Some(image), Some(dir), Some(name)) if p.starts_with(&dir) && image.is_file() => {
            let mut c = std::process::Command::new(image);
            c.arg(name);
            c
        }
        _ => std::process::Command::new(p),
    }
}

pub fn shell_run(p: &Path, args: &str) {
    let mut c = program(p);
    c.args(args.split_whitespace());
    // (only for QwkChat: with a program that doesn't answer to it, the pointer would show it as starting for a while)
    if p.file_name().is_some_and(|n| n.eq_ignore_ascii_case("qwkchat"))
        && let Some(id) = x().and_then(|_| announce("QwkChat", "qwkchat"))
    {
        c.env("DESKTOP_STARTUP_ID", &id).env("XDG_ACTIVATION_TOKEN", &id);
    }
    start(c, &p.display().to_string());
}

/// A program is started; a folder or a document is opened.
pub fn shell_open_path(p: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0) {
        shell_run(p, "");
    } else {
        shell_open(&p.display().to_string());
    }
}

/// Open the folder a file is in.
pub fn show_file(p: &Path) {
    shell_open(&p.parent().unwrap_or(p).display().to_string());
}

/// How a script or a program is run.
pub fn script(p: &Path) -> std::process::Command {
    std::process::Command::new(p)
}

pub fn today() -> String {
    let t = crate::linux::local_now();
    format!("{:04}-{:02}-{:02}", t.tm_year + 1900, t.tm_mon + 1, t.tm_mday)
}

/// The local date and time, as numbers: year, month, day, hour, minute, second.
pub fn now_parts() -> [i32; 6] {
    let t = crate::linux::local_now();
    [t.tm_year + 1900, t.tm_mon + 1, t.tm_mday, t.tm_hour, t.tm_min, t.tm_sec]
}

/// "14:32" for a unix time, in this computer's time zone.
pub fn local_clock(unix: f64) -> String {
    let t = crate::linux::local_time(unix as i64);
    format!("{:02}:{:02}", t.tm_hour, t.tm_min)
}

static INSTANCE: AtomicIsize = AtomicIsize::new(-1);

/// Only one tray at a time. Returns false if another copy already holds the lock.
pub fn single_instance() -> bool {
    use std::os::fd::IntoRawFd;
    let Ok(f) = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(crate::linux::dirs::runtime().join("qwktray.lock")) else { return true };
    let fd = f.into_raw_fd();
    if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        unsafe { libc::close(fd) };
        return false;
    }
    INSTANCE.store(fd as isize, Ordering::Relaxed);
    true
}

/// Let go of the one-at-a-time lock.
pub fn release_instance() {
    let fd = INSTANCE.swap(-1, Ordering::Relaxed);
    if fd >= 0 {
        unsafe { libc::close(fd as i32) };
    }
}

pub fn home() -> PathBuf {
    crate::linux::dirs::home()
}

/// Where other programs keep this user's data.
pub fn local_data() -> Option<PathBuf> {
    Some(crate::linux::dirs::data_home())
}

/// Strata's folder there, with its launch settings in `launch`.
pub fn strata_data() -> Option<PathBuf> {
    Some(crate::linux::dirs::data_home().join("strata"))
}

/// The first of `dirs` that exists, or the user's own folder.
pub fn first_dir(dirs: &[&Path]) -> PathBuf {
    dirs.iter().find(|d| d.is_absolute() && d.is_dir()).map(|d| d.to_path_buf()).unwrap_or_else(home)
}

pub const GGUF_FILES: (&str, &str) = ("Add a llama.cpp model", "GGUF models|gguf");
pub const BASALT_FILES: (&str, &str) = ("Add a Basalt model", "Basalt models|basalt");
pub const START_FILES: (&str, &str) = ("The file you start the app with", "Start files|sh");

/// The desktop's own dialog (through its portal) for one file, opened in `dir`. None when cancelled.
/// It returns once the dialog is closed, so never call this or `pick_folder` on the window's own thread.
pub fn pick_file(_owner: isize, (title, filter): (&str, &str), dir: &Path) -> Option<PathBuf> {
    let (name, ext) = filter.split_once('|').unwrap_or(("Files", "*"));
    rfd::FileDialog::new().set_title(title).set_directory(dir).add_filter(name, &[ext]).add_filter("All files", &["*"]).pick_file()
}

pub fn dialog_thread() {}

pub fn pick_folder(_owner: isize, title: &str) -> Option<PathBuf> {
    rfd::FileDialog::new().set_title(title).pick_folder()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_panel_opens_beside_the_bar() {
        let screen = rect(0, 0, 1920, 1080);
        // GNOME's top bar, the icon near its right end
        let free = rect(0, 32, 1920, 1048);
        assert_eq!(bar(screen, free), Edge::Top);
        assert_eq!(place(Edge::Top, free, (1700, 10), (340, 600), 1.0), (1384, 40));
        assert_eq!(place(Edge::Top, free, (1919, 0), (340, 600), 1.0), (1572, 40), "kept on the screen");
        // KDE's at the bottom, with a second screen to the right
        let free = rect(0, 0, 1920, 1036);
        assert_eq!(bar(screen, free), Edge::Bottom);
        assert_eq!(place(Edge::Bottom, free, (1800, 1060), (340, 600), 1.0), (1484, 428));
        // taller than the screen: its top stays in reach
        assert_eq!(place(Edge::Bottom, free, (1800, 1060), (340, 2000), 1.0).1, 8);
    }

    #[test]
    fn each_screen_has_its_own_free_part() {
        let (a, b) = (rect(0, 0, 1920, 1080), rect(1920, 0, 2560, 1440));
        let per = [rect(0, 32, 1920, 1048), rect(1920, 0, 2560, 1440)];
        assert_eq!((free_part(a, &per), free_part(b, &per)), (per[0], per[1]));
        // one box around everything
        let one = [rect(0, 32, 4480, 1408)];
        assert_eq!(free_part(a, &one), rect(0, 32, 1920, 1048));
        assert_eq!(free_part(a, &[]), a, "the desktop doesn't say");
    }

    #[test]
    fn a_file_dialog_opens_somewhere_useful() {
        let (t, gone) = (std::env::temp_dir(), Path::new("/no such folder/at all"));
        assert_eq!(first_dir(&[gone, &t]), t);
        assert_eq!(first_dir(&["".as_ref(), gone]), home());
    }
}
