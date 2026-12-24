//! Model packs: one small JSON file per voice or image server, in the `extensions` folder next to the settings.
//! `<id>.json` is on, `<id>.json.off` is switched off, and a removed pack moves to `extensions\removed`.
//! A pack that doesn't parse is listed with the reason and never loaded, so a bad file can't take the tray down.

use std::path::{Path, PathBuf};

use crate::config::Service;

#[derive(Clone)]
pub struct Pack {
    pub file: PathBuf,
    pub on: bool,
    /// the server it adds, when the file is on and valid
    pub service: Option<Service>,
    /// what it would add, also when it's off
    pub parsed: Option<Service>,
    pub error: String,
}

const BACKENDS: [&str; 5] = ["breeze", "audiocpp", "comfy", crate::image_apps::SWARM, crate::image_apps::OPENAI];

fn parse(text: &str) -> Result<Service, String> {
    let s: Service = serde_json::from_str(text).map_err(|e| format!("not a valid pack: {e}"))?;
    if s.id.trim().is_empty() {
        return Err("the pack has no id".into());
    }
    if !BACKENDS.contains(&s.backend.as_str()) {
        return Err(format!("unknown backend {:?} (breeze, audiocpp, comfy, swarm or openai-image)", s.backend));
    }
    if s.port == 0 {
        return Err("the pack has no port".into());
    }
    Ok(s)
}

/// Every pack in the folder, on or off, in name order.
pub fn load(dir: &Path) -> Vec<Pack> {
    let Ok(rd) = std::fs::read_dir(dir) else { return vec![] };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .filter(|p| {
            let n = p.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
            n.ends_with(".json") || n.ends_with(".json.off")
        })
        .collect();
    files.sort();
    let mut seen: Vec<String> = vec![];
    files
        .into_iter()
        .map(|file| {
            let on = file.extension().map(|e| e.eq_ignore_ascii_case("json")).unwrap_or(false);
            let (parsed, mut error) = match std::fs::read_to_string(&file).map_err(|e| e.to_string()).and_then(|t| parse(&t)) {
                Ok(s) => (Some(s), String::new()),
                Err(e) => (None, e),
            };
            if let Some(s) = &parsed {
                if on && seen.contains(&s.id) {
                    error = format!("another pack already adds {}", s.id);
                } else if on {
                    seen.push(s.id.clone());
                }
            }
            let service = if on && error.is_empty() { parsed.clone() } else { None };
            Pack { file, on, service, parsed, error }
        })
        .collect()
}

/// Write a server's pack (`<id>.json`, or keep its `.off` name if it's switched off).
pub fn save(dir: &Path, s: &Service) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let on = dir.join(format!("{}.json", s.id));
    let off = dir.join(format!("{}.json.off", s.id));
    let path = if !on.exists() && off.exists() { off } else { on };
    std::fs::write(&path, serde_json::to_string_pretty(s).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
}

/// Switch a pack on or off by renaming it.
pub fn toggle(file: &Path) -> Result<PathBuf, String> {
    let name = file.file_name().map(|n| n.to_string_lossy().to_string()).ok_or("no file name")?;
    let to = match name.strip_suffix(".off") {
        Some(base) => file.with_file_name(base),
        None => file.with_file_name(format!("{name}.off")),
    };
    std::fs::rename(file, &to).map_err(|e| e.to_string())?;
    Ok(to)
}

/// Move a pack out of the way, into `removed` next to it (not deleted, so it can come back).
pub fn remove(file: &Path) -> Result<(), String> {
    let dir = file.parent().ok_or("no folder")?.join("removed");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut to = dir.join(file.file_name().ok_or("no file name")?);
    let mut n = 2;
    while to.exists() {
        to = dir.join(format!("{} ({n})", file.file_name().unwrap_or_default().to_string_lossy()));
        n += 1;
    }
    std::fs::rename(file, &to).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_load_toggle_and_remove_without_breaking_on_bad_files() {
        let dir = std::env::temp_dir().join(format!("qwen-tray-packs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let s = Service { id: "breeze".into(), backend: "breeze".into(), port: 8092, ..Default::default() };
        save(&dir, &s).unwrap();
        std::fs::write(dir.join("broken.json"), "{ not json").unwrap();
        std::fs::write(dir.join("dupe.json"), serde_json::to_string(&s).unwrap()).unwrap();
        let p = load(&dir);
        assert_eq!(p.len(), 3);
        let ok: Vec<&Pack> = p.iter().filter(|p| p.service.is_some()).collect();
        assert_eq!(ok.len(), 1, "the broken pack and the second breeze aren't loaded");
        assert!(p.iter().any(|p| p.error.contains("not a valid pack")));
        assert!(p.iter().any(|p| p.error.contains("already adds")));
        let off = toggle(&dir.join("breeze.json")).unwrap();
        assert!(off.to_string_lossy().ends_with("breeze.json.off"));
        assert!(load(&dir).iter().all(|p| p.service.is_none() || p.file.ends_with("dupe.json")));
        remove(&off).unwrap();
        assert!(dir.join("removed").join("breeze.json.off").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
