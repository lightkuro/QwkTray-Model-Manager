//! The "Model folders" module: GGUF models from other folders (Jan's, or any folder of .gguf files) run with
//! llama.cpp in place, without copying. Each one found becomes an ordinary llama.cpp model marked with the folder it
//! came from, so the panel, the gateway and the model settings all treat it like one added by hand. Folders are scanned
//! only when asked (adding one, or its Scan button): a scan adds new models and drops those whose files are gone,
//! keeping what was changed in the tray (context, name, experts in RAM).
use std::path::{Path, PathBuf};

use crate::config::{LlamaModel, Settings, LLAMA_PREFIX};

/// One model found in a folder.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    /// its folder name (Jan) or file name, made safe for an id
    pub key: String,
    /// the name to show: Jan's `name`, else the key
    pub label: String,
    pub gguf: PathBuf,
    /// vision projector (Jan's mmproj.gguf)
    pub mmproj: Option<PathBuf>,
    /// multi-token-prediction draft (Jan's mtp.gguf, `spec_type: draft-mtp`)
    pub mtp: Option<PathBuf>,
    /// the context Jan runs it with
    pub ctx: Option<u32>,
    pub experts: u32,
    pub bytes: u64,
}

/// Jan's models folder: `<data_folder>\llamacpp\models`, with the data folder from Jan's own settings (it can be moved).
pub fn jan_models_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let (settings, usual) = (PathBuf::from(std::env::var_os("APPDATA")?).join("Jan"), PathBuf::from(std::env::var_os("APPDATA")?).join("Jan"));
    #[cfg(unix)]
    let (settings, usual) = (crate::linux::dirs::config_home().join("Jan"), crate::linux::dirs::data_home().join("Jan"));
    let data = std::fs::read_to_string(settings.join("settings.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v["data_folder"].as_str().map(PathBuf::from))
        .unwrap_or_else(|| usual.join("data"));
    let dir = data.join("llamacpp").join("models");
    dir.is_dir().then_some(dir)
}

/// Jan's model.yml: flat `key: value` lines.
fn yml(path: &Path) -> Vec<(String, String)> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once(':').map(|(k, v)| (k.trim().to_string(), v.trim().trim_matches('"').to_string())))
        .collect()
}

/// A name usable as a model id, a file name and a llama-server alias.
fn safe(s: &str) -> String {
    let t: String = s.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '-' }).collect();
    t.trim_matches('-').to_string()
}

/// Files that ride along with a model and aren't models themselves.
fn companion(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.starts_with("mmproj") || n.starts_with("mtp") || n.contains("-draft") || (n.contains("-of-0") && !n.contains("-00001-of-"))
}

/// The models in a folder: Jan's layout (a folder per model with model.yml), else loose .gguf files and
/// subfolders holding one. Embedding models are left out: they can't chat.
pub fn scan(dir: &Path) -> Vec<Found> {
    let mut out = vec![];
    let Ok(entries) = std::fs::read_dir(dir) else { return out };
    let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    entries.sort();
    // Jan's paths in model.yml are relative to its data folder, two levels up from the models folder
    let data = dir.parent().and_then(Path::parent).map(Path::to_path_buf);
    for p in entries {
        if p.is_dir() {
            let yml_path = p.join("model.yml");
            let folder = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            if yml_path.is_file() {
                let y = yml(&yml_path);
                let get = |k: &str| y.iter().find(|(a, _)| a == k).map(|(_, v)| v.clone()).filter(|v| !v.is_empty());
                if get("embedding").as_deref() == Some("true") {
                    continue;
                }
                let resolve = |rel: Option<String>, fallback: &str| -> Option<PathBuf> {
                    let from_yml = rel.and_then(|r| data.as_ref().map(|d| d.join(r.replace(['/', '\\'], std::path::MAIN_SEPARATOR_STR))));
                    from_yml.filter(|f| f.is_file()).or_else(|| Some(p.join(fallback)).filter(|f| f.is_file()))
                };
                let Some(gguf) = resolve(get("model_path"), "model.gguf") else { continue };
                let mtp = (get("mtp").as_deref() == Some("true") || get("spec_type").as_deref() == Some("draft-mtp"))
                    .then(|| resolve(get("mtp_model_path"), "mtp.gguf"))
                    .flatten();
                out.push(Found {
                    key: safe(&folder),
                    label: get("name").unwrap_or_else(|| folder.clone()),
                    mmproj: resolve(get("mmproj_path"), "mmproj.gguf"),
                    mtp,
                    ctx: get("ctx_size").and_then(|c| c.parse().ok()),
                    experts: get("expert_count").and_then(|c| c.parse().ok()).unwrap_or(0),
                    bytes: std::fs::metadata(&gguf).map(|m| m.len()).unwrap_or(0),
                    gguf,
                });
            } else if let Some(gguf) = single_gguf(&p) {
                out.push(loose(&gguf, &folder, Some(&p)));
            }
        } else if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("gguf")) {
            let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            if !companion(&name) {
                let stem = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                out.push(loose(&p, &stem, None));
            }
        }
    }
    out
}

/// A subfolder that holds one model file (plus maybe its vision projector).
fn single_gguf(dir: &Path) -> Option<PathBuf> {
    let files: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("gguf")))
        .filter(|p| !companion(&p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()))
        .collect();
    (files.len() == 1).then(|| files[0].clone())
}

fn loose(gguf: &Path, name: &str, dir: Option<&Path>) -> Found {
    let base = name.find("-00001-of-").map(|i| &name[..i]).unwrap_or(name);
    let mmproj = dir.and_then(|d| {
        std::fs::read_dir(d).ok()?.flatten().map(|e| e.path()).find(|p| {
            p.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase().starts_with("mmproj")).unwrap_or(false)
        })
    });
    let info = crate::gguf::read(gguf);
    Found {
        key: safe(base),
        label: base.to_string(),
        gguf: gguf.to_path_buf(),
        mmproj,
        mtp: None,
        ctx: None,
        experts: info.as_ref().map(|i| i.experts).unwrap_or(0),
        bytes: std::fs::metadata(gguf).map(|m| m.len()).unwrap_or(0),
    }
}

/// The llama-server options a found model needs beyond the usual ones.
fn extra_args(f: &Found) -> Vec<String> {
    let mut a = vec![];
    if let Some(p) = &f.mmproj {
        a.extend(["--mmproj".to_string(), p.display().to_string()]);
    }
    if let Some(p) = &f.mtp {
        a.extend(["--spec-type".to_string(), "draft-mtp".to_string(), "--model-draft".to_string(), p.display().to_string()]);
    }
    a
}

/// Scan one folder (adding it, or its Scan button): its new models come in, those whose files are gone leave.
/// Returns (added, removed).
pub fn scan_folder(s: &mut Settings, dir: &Path) -> (usize, usize) {
    let key = dir.display().to_string();
    let found: Vec<Found> = scan(dir).into_iter().filter(|f| !s.folder_skip.contains(&f.gguf)).collect();
    let removed = drop_where(s, |m| m.source == key && !found.iter().any(|f| f.gguf == m.gguf));
    let mut added = 0;
    for f in found {
        if s.llama_models.iter().any(|m| m.gguf == f.gguf) {
            continue; // already there (found before, or added by hand)
        }
        let mut name = f.key.clone();
        let mut n = 2;
        while s.llama_models.iter().any(|m| m.name == name) {
            name = format!("{}-{n}", f.key);
            n += 1;
        }
        let mut port = 8081;
        while s.llama_models.iter().any(|m| m.port == port) {
            port += 1;
        }
        // a big mixture-of-experts model keeps its experts in RAM, as when one is added by hand
        let cpu_moe = f.experts > 0 && f.bytes > 9 << 30;
        s.model_names.entry(format!("{LLAMA_PREFIX}{name}")).or_insert_with(|| f.label.chars().take(60).collect());
        s.llama_models.push(LlamaModel {
            name,
            gguf: f.gguf.clone(),
            ctx: f.ctx.unwrap_or(16384),
            cpu_moe,
            port,
            args: extra_args(&f),
            source: key.clone(),
            ..Default::default()
        });
        added += 1;
    }
    (added, removed)
}

/// A folder taken off the list: its models go with it (the files stay where they are). Returns how many.
pub fn drop_folder(s: &mut Settings, dir: &Path) -> usize {
    let key = dir.display().to_string();
    drop_where(s, |m| m.source == key)
}

fn drop_where(s: &mut Settings, gone: impl Fn(&LlamaModel) -> bool) -> usize {
    let names: Vec<String> = s.llama_models.iter().filter(|m| gone(m)).map(|m| m.name.clone()).collect();
    s.llama_models.retain(|m| !names.contains(&m.name));
    for n in &names {
        s.model_names.remove(&format!("{LLAMA_PREFIX}{n}"));
    }
    names.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(p: &Path, text: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    #[test]
    fn reads_jan_and_loose_models_and_keeps_edits_on_rescan() {
        let root = std::env::temp_dir().join(format!("qwen-tray-folders-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let models = root.join("data/llamacpp/models");
        // Jan: vision + MTP, an embedding model (left out), and a loose GGUF with a split second part (left out)
        let g = models.join("Gemma4-12B-Q4_K_M");
        for f in ["model.gguf", "mmproj.gguf", "mtp.gguf"] {
            write(&g.join(f), "x");
        }
        write(
            &g.join("model.yml"),
            "model_path: llamacpp/models/Gemma4-12B-Q4_K_M/model.gguf\nmmproj_path: llamacpp/models/Gemma4-12B-Q4_K_M/mmproj.gguf\nname: Gemma4 12B\nembedding: false\nexpert_count: 0\nmtp_model_path: llamacpp/models/Gemma4-12B-Q4_K_M/mtp.gguf\nmtp: true\nspec_type: draft-mtp\nctx_size: 32768\n",
        );
        write(&models.join("mini/model.gguf"), "x");
        write(&models.join("mini/model.yml"), "model_path: llamacpp/models/mini/model.gguf\nname: mini\nembedding: true\n");
        write(&models.join("Big Model-00001-of-00002.gguf"), "x");
        write(&models.join("Big Model-00002-of-00002.gguf"), "x");

        let found = scan(&models);
        assert_eq!(found.iter().map(|f| f.key.as_str()).collect::<Vec<_>>(), vec!["Big-Model", "Gemma4-12B-Q4_K_M"]);
        let gem = &found[1];
        assert_eq!((gem.label.as_str(), gem.ctx), ("Gemma4 12B", Some(32768)));
        assert_eq!(gem.mmproj.as_deref(), Some(g.join("mmproj.gguf").as_path()));
        assert_eq!(gem.mtp.as_deref(), Some(g.join("mtp.gguf").as_path()));

        let mut s = Settings::default();
        s.model_folders = vec![models.clone()];
        assert_eq!(scan_folder(&mut s, &models), (2, 0));
        let m = s.llama_models.iter().find(|m| m.name == "Gemma4-12B-Q4_K_M").unwrap();
        assert_eq!(m.ctx, 32768);
        assert!(m.args.windows(2).any(|w| w[0] == "--spec-type" && w[1] == "draft-mtp"));
        assert!(m.args.iter().any(|a| a == "--mmproj"));
        assert_eq!(s.model_label("llama:Gemma4-12B-Q4_K_M"), "Gemma4 12B");

        // a change made in the tray survives a scan; a deleted file's model goes
        s.llama_models.iter_mut().find(|m| m.name == "Gemma4-12B-Q4_K_M").unwrap().ctx = 8192;
        std::fs::remove_file(models.join("Big Model-00001-of-00002.gguf")).unwrap();
        assert_eq!(scan_folder(&mut s, &models), (0, 1));
        assert_eq!(s.llama_models.len(), 1);
        assert_eq!(s.llama_models[0].ctx, 8192);

        // taking the folder off the list takes its models with it
        s.model_folders.clear();
        assert_eq!(drop_folder(&mut s, &models), 1);
        assert!(s.llama_models.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod live {
    /// Reads this PC's Jan folder, if there is one (read only): `cargo test -- --ignored --nocapture jan`
    #[test]
    #[ignore]
    fn jan_on_this_pc() {
        let Some(dir) = super::jan_models_dir() else { return };
        for f in super::scan(&dir) {
            println!("{} | {} | ctx {:?} | experts {} | {:.1} GB | vision {} | mtp {}", f.key, f.label, f.ctx, f.experts, f.bytes as f64 / 1e9, f.mmproj.is_some(), f.mtp.is_some());
        }
    }
}
