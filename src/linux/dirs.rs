//! Where things are kept on Linux (the XDG folders).

use std::path::PathBuf;

const APP: &str = "qwktray";

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

/// An XDG folder: relative ones don't count, as the specification says.
fn xdg(var: &str, usual: &str) -> PathBuf {
    std::env::var_os(var).map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home().join(usual))
}

/// ~/.local/share: other programs' data too.
pub fn data_home() -> PathBuf {
    xdg("XDG_DATA_HOME", ".local/share")
}

pub fn config_home() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config")
}

/// The settings.
pub fn config() -> PathBuf {
    config_home().join(APP)
}

/// Model packs, add-ons, llama.cpp.
pub fn data() -> PathBuf {
    data_home().join(APP)
}

/// Logs, and the process ids of what the tray started.
pub fn state() -> PathBuf {
    xdg("XDG_STATE_HOME", ".local/state").join(APP)
}

/// For the one-at-a-time lock and the socket: only this user can get in.
pub fn runtime() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_absolute() && p.is_dir()) {
        Some(d) => d,
        None => {
            // (no login session: a folder of its own among the state files)
            let d = state().join("run");
            let _ = std::fs::create_dir_all(&d);
            let _ = std::fs::set_permissions(&d, std::os::unix::fs::PermissionsExt::from_mode(0o700));
            d
        }
    }
}
