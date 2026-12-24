//! The first-run page: finding what's already on this PC, only when asked and only what's ticked.
//!
//! What was ticked is kept (`Settings::look_for`), and later starts look for nothing else. Everything here reads
//! file names and settings files on this PC; nothing is sent anywhere.

use std::path::{Path, PathBuf};

use crate::config::{self, Settings};

pub const STRATA: &str = "strata";
pub const LLAMA: &str = "llama";
pub const JAN: &str = "jan";
pub const OPENCODE: &str = "opencode";

/// What the page can look for: key, name, what it's for, and exactly where it looks.
pub const PLACES: [(&str, &str, &str, &str); 4] = [
    (STRATA, "Strata", "Runs large models by keeping their busiest parts on the GPU", r"PATH and %LOCALAPPDATA%\Strata"),
    (LLAMA, "llama.cpp", "Runs GGUF models", r"PATH, C:\llama.cpp and %LOCALAPPDATA%\Programs\llama.cpp"),
    (JAN, "Jan's models", "Uses the models Jan downloaded, where they are", r"%APPDATA%\Jan (its settings, and its models folder)"),
    (OPENCODE, "OpenCode", "A button to open it with your model", r"%LOCALAPPDATA%\Programs\ai.opencode.desktop"),
];

/// What was found for one of them: where, and a few words about it. None: looked, and it isn't there.
pub type Found = Option<(PathBuf, String)>;

fn local() -> PathBuf {
    PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default())
}

pub fn strata() -> Option<PathBuf> {
    config::find_on_path(&["strata.cmd", "strata.exe", "strata.bat"])
        .or_else(|| Some(local().join(r"Strata\terminal\current\bin\strata.cmd")).filter(|p| p.is_file()))
}

pub fn opencode() -> PathBuf {
    local().join(r"Programs\ai.opencode.desktop\opencode-desktop.exe")
}

/// The folder llama-server is in: the one the settings name, else on PATH or in the usual places.
fn llama_dir(set: &Path) -> Option<PathBuf> {
    let has = |d: &PathBuf| crate::llama::server_exe(d).is_file();
    Some(set.to_path_buf())
        .filter(has)
        .or_else(|| config::find_on_path(&["llama-server.exe"]).and_then(|p| p.parent().map(Path::to_path_buf)))
        .or_else(|| [PathBuf::from(r"C:\llama.cpp"), local().join(r"Programs\llama.cpp")].into_iter().find(has))
}

fn count(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// Look for one of them now. Strata is asked for its presets, which can take a few seconds.
pub fn look(key: &str, llama_set: &Path) -> Found {
    match key {
        STRATA => strata().map(|p| {
            let n = config::list_presets(&p).len();
            (p, if n > 0 { count(n, "model") } else { "no models set up yet".into() })
        }),
        LLAMA => llama_dir(llama_set).map(|p| {
            let d = p.display().to_string();
            (p, d)
        }),
        JAN => crate::folders::jan_models_dir().map(|p| {
            let n = crate::folders::scan(&p).len();
            (p, count(n, "model"))
        }),
        OPENCODE => Some(opencode()).filter(|p| p.is_file()).map(|p| (p, "installed".into())),
        _ => None,
    }
}

impl Settings {
    /// May the app look for this one on its own? What the first-run page was told; a setup from before that page
    /// existed keeps finding everything it used to.
    pub fn may_look(&self, key: &str) -> bool {
        self.look_for.as_ref().is_none_or(|l| l.iter().any(|k| k == key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_looked_for_until_its_ticked() {
        let dir = std::env::temp_dir().join(format!("qt-setup-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("tray-settings.json");
        let _ = std::fs::remove_file(&file);
        // a fresh install: the page is due, and nothing may be looked for
        let mut s = Settings::load(&file);
        assert!(!s.setup_done);
        assert!(PLACES.iter().all(|p| !s.may_look(p.0)));
        // ticked ones stay allowed after a restart, the rest don't
        s.look_for = Some(vec![JAN.into()]);
        s.setup_done = true;
        s.save(&file);
        let s = Settings::load(&file);
        assert!(s.setup_done && s.may_look(JAN) && !s.may_look(STRATA) && !s.may_look(OPENCODE));
        // settings from before the page: nothing changes for them
        std::fs::write(&file, "{}").unwrap();
        let s = Settings::load(&file);
        assert!(s.setup_done && PLACES.iter().all(|p| s.may_look(p.0)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
