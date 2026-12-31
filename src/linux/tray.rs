//! The icon in the desktop's bar, its menu, notifications, and commands from a second copy (`qwktray --stop`).
//!
//! The icon is a StatusNotifierItem: KDE, Cinnamon, XFCE and Ubuntu's GNOME show those. Plain GNOME (Fedora, Debian) needs the
//! AppIndicator extension. Without one the tray works the same, and opening QwkTray from the app menu shows the panel.

use std::cell::RefCell;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, OnceLock};

use ksni::blocking::{Handle, TrayMethods};
use ksni::menu::{CheckmarkItem, MenuItem, StandardItem};

use crate::win;

pub enum Event {
    Click(i32, i32),
    Ipc(usize),
    ThemeChanged,
    /// (Windows' bar can start over)
    #[allow(dead_code)]
    Refresh,
}

/// What the menu shows; kept current by the app so the menu never has to wait on it.
#[derive(Clone, Default, PartialEq)]
pub struct MenuState {
    pub label: String,
    pub down: bool,
    pub ready: bool,
    pub unloaded: bool,
    pub busy: bool,
    pub autostart: bool,
    pub opencode: bool,
    pub chat: bool,
    pub sharing: Option<bool>,
}

/// A picture of the icon: its size, and its pixels as the desktop wants them (ARGB).
pub type HICON = Vec<ksni::Icon>;

type Handler = dyn Fn(Event) + Send + Sync;
type Pick = dyn Fn(&'static str) + Send + Sync;

struct Item {
    handler: Arc<Handler>,
    pick: Arc<Pick>,
    icon: HICON,
    tip: String,
    menu: MenuState,
}

impl ksni::Tray for Item {
    fn id(&self) -> String {
        "qwktray".into()
    }
    fn title(&self) -> String {
        "QwkTray".into()
    }
    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.icon.clone()
    }
    fn tool_tip(&self) -> ksni::ToolTip {
        let (title, rest) = self.tip.split_once('\n').unwrap_or((&self.tip, ""));
        ksni::ToolTip { title: title.into(), description: rest.into(), ..Default::default() }
    }
    fn activate(&mut self, x: i32, y: i32) {
        (self.handler)(Event::Click(x, y));
    }
    /// The middle button: on GNOME a click opens the menu, so this is the quick way to the panel there.
    fn secondary_activate(&mut self, x: i32, y: i32) {
        (self.handler)(Event::Click(x, y));
    }
    fn menu(&self) -> Vec<MenuItem<Self>> {
        let m = &self.menu;
        let add = |name: &'static str, text: &str, enabled: bool| -> MenuItem<Self> {
            StandardItem { label: plain(text), enabled, activate: Box::new(move |t: &mut Self| (t.pick)(name)), ..Default::default() }.into()
        };
        let tick = |name: &'static str, text: &str, checked: bool| -> MenuItem<Self> {
            CheckmarkItem { label: plain(text), checked, activate: Box::new(move |t: &mut Self| (t.pick)(name)), ..Default::default() }.into()
        };
        let mut v = vec![add("", &m.label, false), MenuItem::Separator, add("panel", "Open panel", true), MenuItem::Separator];
        v.push(if m.down { add("start", "Start model", !m.busy) } else { add("stop", "Stop model", !m.busy) });
        if m.ready {
            v.push(add("unload", "Unload (free VRAM)", !m.busy));
        } else if m.unloaded {
            v.push(add("load", "Load model", !m.busy));
        }
        v.push(add("restart", "Restart", !m.busy && !m.down));
        if m.opencode {
            v.push(add("opencode", "Open OpenCode", true));
        }
        if m.chat {
            v.push(add("chat", "Open QwkChat", true));
        }
        if let Some(paused) = m.sharing {
            v.push(tick("two-pause", "Pause sharing with the other PC", paused));
        }
        v.extend([MenuItem::Separator, tick("autostart", "Start at login", m.autostart), add("quit", "Quit tray", true)]);
        v
    }
}

/// A _ in a menu's text would underline the next letter.
fn plain(s: &str) -> String {
    s.replace('_', "__")
}

macro_rules! sizes {
    ($s:literal) => {
        [
            include_bytes!(concat!("../../assets/tray-", $s, "-16.png")).as_slice(),
            include_bytes!(concat!("../../assets/tray-", $s, "-24.png")).as_slice(),
            include_bytes!(concat!("../../assets/tray-", $s, "-32.png")).as_slice(),
            include_bytes!(concat!("../../assets/tray-", $s, "-48.png")).as_slice(),
        ]
    };
}

static READY: [&[u8]; 4] = sizes!("ready");
static IDLE: [&[u8]; 4] = sizes!("idle");
static BUSY: [&[u8]; 4] = sizes!("busy");
static DOWN: [&[u8]; 4] = sizes!("down");
static ERROR: [&[u8]; 4] = sizes!("error");

/// The icon for `state` (ready | idle | busy | down | error) from the embedded PNGs, in the sizes a bar may want.
pub fn icon(state: &str, _size: i32) -> HICON {
    let set = match state {
        "ready" => &READY,
        "idle" => &IDLE,
        "busy" => &BUSY,
        "error" => &ERROR,
        _ => &DOWN,
    };
    set.iter().filter_map(|b| decode(b)).collect()
}

fn decode(bytes: &[u8]) -> Option<ksni::Icon> {
    let mut d = png::Decoder::new(std::io::Cursor::new(bytes));
    d.set_transformations(png::Transformations::normalize_to_color8() | png::Transformations::ALPHA);
    let mut r = d.read_info().ok()?;
    let mut buf = vec![0; r.output_buffer_size()?];
    let i = r.next_frame(&mut buf).ok()?;
    let rgba = match i.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::GrayscaleAlpha => buf.chunks_exact(2).flat_map(|p| [p[0], p[0], p[0], p[1]]).collect(),
        _ => return None,
    };
    Some(from_rgba(i.width as i32, &rgba))
}

pub fn from_rgba(px: i32, rgba: &[u8]) -> ksni::Icon {
    ksni::Icon { width: px, height: px, data: rgba.chunks_exact(4).flat_map(|p| [p[3], p[0], p[1], p[2]]).collect() }
}

pub struct Tray {
    pub hwnd: win::HWND,
    item: OnceLock<Option<Handle<Item>>>,
    handler: Arc<Handler>,
    pick: Arc<Pick>,
    state: RefCell<(String, String)>,
    menu: RefCell<MenuState>,
}

impl Tray {
    pub fn create(handler: impl Fn(Event) + Send + Sync + 'static, pick: impl Fn(&'static str) + Send + Sync + 'static) -> Tray {
        let handler: Arc<Handler> = Arc::new(handler);
        listen(handler.clone());
        let h = handler.clone();
        win::watch_theme(move || h(Event::ThemeChanged));
        std::thread::spawn(say_if_hidden);
        Tray { hwnd: 0, item: OnceLock::new(), handler, pick: Arc::new(pick), state: Default::default(), menu: Default::default() }
    }

    fn item(&self) -> Option<&Handle<Item>> {
        self.item
            .get_or_init(|| {
                let i = Item { handler: self.handler.clone(), pick: self.pick.clone(), icon: vec![], tip: String::new(), menu: self.menu.borrow().clone() };
                // (it waits by itself for a bar that shows icons, should one come later)
                i.assume_sni_available(true).spawn().map_err(|e| crate::log(&format!("no tray icon: {e}"))).ok()
            })
            .as_ref()
    }

    /// Show or update the icon. `key` names what the icon shows; `make` draws it only when the key changed.
    pub fn set(&self, state: &str, make: impl FnOnce(i32) -> HICON, tip: &str) {
        let mut cur = self.state.borrow_mut();
        if cur.0 == state && cur.1 == tip {
            return;
        }
        let icon = (cur.0 != state).then(|| make(32));
        *cur = (state.to_string(), tip.to_string());
        if let Some(i) = self.item() {
            let tip = tip.to_string();
            i.update(move |t: &mut Item| {
                t.tip = tip;
                if let Some(icon) = icon {
                    t.icon = icon;
                }
            });
        }
    }

    pub fn notify(&self, title: &str, text: &str) {
        notify(title, text);
    }

    pub fn remove(&self) {
        if let Some(Some(i)) = self.item.get() {
            i.shutdown().wait();
        }
        let _ = std::fs::remove_file(socket());
    }

    pub fn set_menu(&self, m: MenuState) {
        if *self.menu.borrow() == m {
            return;
        }
        *self.menu.borrow_mut() = m.clone();
        if let Some(i) = self.item() {
            i.update(move |t: &mut Item| t.menu = m);
        }
    }
}

fn notify(title: &str, text: &str) {
    // kept: GNOME takes an app's notifications away as soon as the connection they came over is closed
    static DESKTOP: std::sync::Mutex<Option<zbus::blocking::Connection>> = std::sync::Mutex::new(None);
    let (title, text) = (title.to_string(), text.replace('&', "&amp;").replace('<', "&lt;"));
    // (the desktop can take its time to answer)
    std::thread::spawn(move || {
        let send = || -> zbus::Result<()> {
            let hints = std::collections::HashMap::from([("desktop-entry", zbus::zvariant::Value::from("qwktray"))]);
            let c = {
                let mut kept = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
                match &*kept {
                    Some(c) => c.clone(),
                    None => kept.insert(zbus::blocking::Connection::session()?).clone(),
                }
            };
            c.call_method(
                Some("org.freedesktop.Notifications"), "/org/freedesktop/Notifications", Some("org.freedesktop.Notifications"), "Notify",
                &("QwkTray", 0u32, "qwktray", title, text, Vec::<&str>::new(), hints, -1i32),
            )?;
            Ok(())
        };
        if let Err(e) = send() {
            // (a new connection the next time)
            *DESKTOP.lock().unwrap_or_else(|e| e.into_inner()) = None;
            crate::log(&format!("a notification couldn't be shown: {e}"));
        }
    });
}

/// Say once how to get to the panel where the desktop shows no tray icons.
fn say_if_hidden() {
    let told = crate::linux::dirs::state().join("told-no-tray");
    std::thread::sleep(std::time::Duration::from_secs(8)); // (at sign-in the bar may still be coming)
    if told.exists() || shown() != Some(false) {
        return;
    }
    crate::log("this desktop shows no tray icons");
    let how = if win::gnome() { " For an icon in the top bar, install the GNOME extension \"AppIndicator and KStatusNotifierItem Support\"." } else { "" };
    notify("QwkTray is running", &format!("This desktop shows no tray icons: open QwkTray from your apps to see its panel.{how}"));
    let _ = std::fs::write(told, "");
}

/// Does anything on this desktop show tray icons? (None: it can't be asked.)
fn shown() -> Option<bool> {
    let c = zbus::blocking::Connection::session().ok()?;
    let p = zbus::blocking::Proxy::new(&c, "org.kde.StatusNotifierWatcher", "/StatusNotifierWatcher", "org.kde.StatusNotifierWatcher").ok()?;
    Some(p.get_property::<bool>("IsStatusNotifierHostRegistered").unwrap_or(false))
}

/// The settings window's icon comes from its desktop file.
pub fn set_window_icon(_h: win::HWND) {}

thread_local! {
    pub static TRAY_SELF: RefCell<Option<std::rc::Weak<Tray>>> = const { RefCell::new(None) };
}

// ---- commands from a second copy -----------------------------------------------------------------------------------------

fn socket() -> std::path::PathBuf {
    crate::linux::dirs::runtime().join("qwktray.sock")
}

fn listen(handler: Arc<Handler>) {
    // (this copy holds the lock, so a socket that's there is an old one's)
    let _ = std::fs::remove_file(socket());
    let l = match UnixListener::bind(socket()) {
        Ok(l) => l,
        Err(e) => return crate::log(&format!("commands can't be taken from other copies: {e}")),
    };
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(2)));
            let mut text = String::new();
            let _ = s.take(16).read_to_string(&mut text);
            if let Ok(code) = text.trim().parse() {
                handler(Event::Ipc(code));
            }
        }
    });
}

/// From a second copy: hand the command to the running tray. False if no tray is running.
pub fn send_to_running(code: usize) -> bool {
    // (one that has only just started may not listen yet)
    (0..20).any(|i| {
        if i > 0 {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        UnixStream::connect(socket()).and_then(|mut s| s.write_all(code.to_string().as_bytes())).is_ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_state_has_its_pictures() {
        for s in ["ready", "idle", "busy", "error", "down"] {
            let i = icon(s, 32);
            assert_eq!(i.iter().map(|i| i.width).collect::<Vec<_>>(), [16, 24, 32, 48]);
            assert!(i.iter().all(|i| i.data.len() == (i.width * i.height * 4) as usize && i.data.iter().any(|b| *b != 0)));
        }
        assert_eq!(from_rgba(1, &[1, 2, 3, 4]).data, [4, 1, 2, 3]);
    }
}
