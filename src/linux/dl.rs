//! Libraries opened while running, with the names Windows' functions for it have: hotspot.rs is the same on both.
#![allow(non_snake_case)]

use std::ffi::{CString, c_void};

pub type HMODULE = *mut c_void;

/// SAFETY: opening a library runs its start-up code.
pub unsafe fn LoadLibrary(name: &str) -> HMODULE {
    let Ok(name) = CString::new(name) else { return std::ptr::null_mut() };
    unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) }
}

/// SAFETY: `name` ends with a 0.
pub unsafe fn GetProcAddress(lib: HMODULE, name: *const u8) -> Option<*mut c_void> {
    let p = unsafe { libc::dlsym(lib, name.cast()) };
    (!p.is_null()).then_some(p)
}

/// SAFETY: nothing of it is used afterwards.
pub unsafe fn FreeLibrary(lib: HMODULE) {
    unsafe { libc::dlclose(lib) };
}

/// Is a library here to be used?
pub fn there(name: &str) -> bool {
    unsafe {
        let l = LoadLibrary(name);
        if l.is_null() {
            return false;
        }
        FreeLibrary(l);
        true
    }
}
