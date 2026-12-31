//! Settings › Extensions › CPU temperature. On Windows this gets a driver; on Linux the kernel has the reading already.

use std::sync::atomic::AtomicBool;

/// The extension is on.
pub static ON: AtomicBool = AtomicBool::new(false);

pub fn view() -> (String, &'static str) {
    match crate::cputemp::read() {
        Some(_) => ("Read from the processor's own sensor. Add CPU temp to the panel in Panel.".into(), "builtin"),
        None => ("The kernel has no temperature sensor for this processor.".into(), "builtin"),
    }
}

pub fn plain() -> bool {
    true
}

pub fn ask(_on: bool) {}

pub fn go(_get: bool, _window: isize, _redraw: impl Fn() + Send + 'static, _done: impl FnOnce(bool) + Send + 'static) {}

pub struct Keeper;

impl Keeper {
    pub fn new() -> Self {
        Keeper
    }

    pub fn keep(&mut self, _reading: bool) {}
}
