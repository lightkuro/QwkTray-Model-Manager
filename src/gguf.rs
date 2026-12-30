//! Reading a GGUF file's header (its metadata) without loading the model: the chat template, the trained context
//! and the sampling defaults its makers set. Only the key/value section at the start of the file is read.

use std::collections::BTreeMap;
use std::io::{self, BufReader, Read};
use std::path::Path;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Meta {
    pub arch: String,
    /// the model's trained context (<arch>.context_length)
    pub context_length: Option<u64>,
    pub chat_template: Option<String>,
    /// general.sampling.* (temp, top_p, top_k, min_p…)
    pub sampling: BTreeMap<String, f64>,
    /// experts per MoE layer (<arch>.expert_count; 0 for a dense model)
    pub experts: u32,
    /// transformer layers (<arch>.block_count)
    pub layers: u32,
    /// a projector (mmproj) file: it reads pictures, or sound
    pub sees: bool,
    pub hears: bool,
}

fn rd<const N: usize>(r: &mut impl Read) -> io::Result<[u8; N]> {
    let mut b = [0u8; N];
    r.read_exact(&mut b)?;
    Ok(b)
}

fn u32_(r: &mut impl Read) -> io::Result<u32> {
    Ok(u32::from_le_bytes(rd::<4>(r)?))
}

fn u64_(r: &mut impl Read) -> io::Result<u64> {
    Ok(u64::from_le_bytes(rd::<8>(r)?))
}

fn string(r: &mut impl Read) -> io::Result<String> {
    let n = u64_(r)? as usize;
    if n > 64 << 20 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "string too long"));
    }
    let mut b = vec![0u8; n];
    r.read_exact(&mut b)?;
    Ok(String::from_utf8_lossy(&b).into_owned())
}

fn skip(r: &mut impl Read, n: u64) -> io::Result<()> {
    io::copy(&mut r.take(n), &mut io::sink()).map(|_| ())
}

/// Per-layer lists the layout needs (head_count_kv, sliding_window_pattern, recurrent_layers): numbers or booleans.
fn array(r: &mut impl Read) -> io::Result<Vec<f64>> {
    let et = u32_(r)?;
    let n = u64_(r)?;
    if n > 4096 || !matches!(et, 0..=7 | 10..=12) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected per-layer list"));
    }
    (0..n).map(|_| value(r, et).map(|v| v.unwrap_or(0.0))).collect()
}

/// A scalar value as a number (strings and arrays: None, after skipping them).
fn value(r: &mut impl Read, t: u32) -> io::Result<Option<f64>> {
    Ok(match t {
        0 => Some(rd::<1>(r)?[0] as f64),
        1 => Some(rd::<1>(r)?[0] as i8 as f64),
        2 => Some(u16::from_le_bytes(rd::<2>(r)?) as f64),
        3 => Some(i16::from_le_bytes(rd::<2>(r)?) as f64),
        4 => Some(u32_(r)? as f64),
        5 => Some(i32::from_le_bytes(rd::<4>(r)?) as f64),
        6 => Some(f32::from_le_bytes(rd::<4>(r)?) as f64),
        7 => Some(rd::<1>(r)?[0] as f64),
        8 => {
            let n = u64_(r)?;
            skip(r, n)?;
            None
        }
        9 => {
            let et = u32_(r)?;
            let n = u64_(r)?;
            let size = match et {
                0 | 1 | 7 => 1,
                2 | 3 => 2,
                4 | 5 | 6 => 4,
                10 | 11 | 12 => 8,
                _ => 0,
            };
            if size > 0 {
                skip(r, n * size)?;
            } else {
                for _ in 0..n {
                    value(r, et)?;
                }
            }
            None
        }
        10 => Some(u64_(r)? as f64),
        11 => Some(u64_(r)? as i64 as f64),
        12 => Some(f64::from_le_bytes(rd::<8>(r)?)),
        _ => return Err(io::Error::new(io::ErrorKind::InvalidData, format!("unknown value type {t}"))),
    })
}

pub fn read(path: &Path) -> io::Result<Meta> {
    let mut r = BufReader::with_capacity(1 << 20, std::fs::File::open(path)?);
    Ok(header(&mut r)?.0)
}

/// The key/value section: the metadata, the numbers by key (for the layout), and how many tensors follow.
fn header(r: &mut BufReader<std::fs::File>) -> io::Result<(Meta, BTreeMap<String, f64>, u64)> {
    header_full(r).map(|(m, n, _, t)| (m, n, t))
}

const PER_LAYER: &[&str] = &[".attention.head_count_kv", ".attention.sliding_window_pattern", ".attention.recurrent_layers"];

#[allow(clippy::type_complexity)]
fn header_full(r: &mut BufReader<std::fs::File>) -> io::Result<(Meta, BTreeMap<String, f64>, BTreeMap<String, Vec<f64>>, u64)> {
    if &rd::<4>(r)? != b"GGUF" {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "not a GGUF file"));
    }
    let version = u32_(r)?;
    if version < 2 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "GGUF v1 isn't supported"));
    }
    let tensors = u64_(r)?;
    let kvs = u64_(r)?;
    let mut m = Meta::default();
    let mut nums: BTreeMap<String, f64> = BTreeMap::new();
    let mut lists: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for _ in 0..kvs {
        let key = string(r)?;
        let t = u32_(r)?;
        if t == 8 && (key == "general.architecture" || key == "tokenizer.chat_template") {
            let s = string(r)?;
            if key == "general.architecture" { m.arch = s } else { m.chat_template = Some(s) }
            continue;
        }
        if t == 9 && PER_LAYER.iter().any(|p| key.ends_with(p)) {
            lists.insert(key, array(r)?);
            continue;
        }
        if let Some(v) = value(r, t)? {
            if let Some(name) = key.strip_prefix("general.sampling.") {
                m.sampling.insert(name.to_string(), v);
            } else {
                nums.insert(key, v);
            }
        }
    }
    let arch_num = |suffix: &str| nums.get(&format!("{}.{suffix}", m.arch)).copied().or_else(|| nums.iter().find(|(k, _)| k.ends_with(&format!(".{suffix}"))).map(|(_, v)| *v));
    m.context_length = arch_num("context_length").map(|v| v as u64);
    m.experts = arch_num("expert_count").unwrap_or(0.0) as u32;
    m.layers = arch_num("block_count").unwrap_or(0.0) as u32;
    m.sees = nums.get("clip.has_vision_encoder").is_some_and(|v| *v != 0.0);
    m.hears = nums.get("clip.has_audio_encoder").is_some_and(|v| *v != 0.0);
    Ok((m, nums, lists, tensors))
}

/// Where a model's weights are: per layer, the bytes of its MoE experts; the rest; and the context cache per token.
/// What `--n-cpu-moe` moves to RAM is the first N layers' experts.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Layout {
    pub layers: u32,
    /// expert bytes of each layer (blk.N), 0 for a layer without experts
    pub expert_bytes: Vec<u64>,
    /// everything else on the GPU: attention, shared experts, output
    pub other_bytes: u64,
    /// input embedding tables (token_embd, per_layer_token_embd): llama.cpp keeps these in RAM
    pub embd_bytes: u64,
    /// context cache per token: of the layers that keep the whole context, and of the sliding-window ones
    pub kv_full_per_token: u64,
    pub kv_swa_per_token: u64,
    pub swa_window: u32,
    /// the context it was trained for (<arch>.context_length), 0 when the header doesn't say
    pub max_ctx: u64,
}

impl Layout {
    /// The context cache (K and V, f16) at `ctx` tokens.
    pub fn kv_bytes(&self, ctx: u32) -> u64 {
        self.kv_full_per_token * ctx as u64 + self.kv_swa_per_token * ctx.min(self.swa_window) as u64
    }

    /// Fill in what a token of context takes, from the model's settings.
    pub fn count_context(&mut self, m: &Meta, nums: &BTreeMap<String, f64>, lists: &BTreeMap<String, Vec<f64>>) {
        let get = |suffix: &str| nums.get(&format!("{}.{suffix}", m.arch)).copied();
        let list = |suffix: &str| lists.get(&format!("{}.{suffix}", m.arch));
        let heads = get("attention.head_count").unwrap_or(0.0);
        let embd = get("embedding_length").unwrap_or(0.0);
        let head_dim = if heads > 0.0 { embd / heads } else { 0.0 };
        let k = get("attention.key_length").unwrap_or(head_dim);
        let v = get("attention.value_length").unwrap_or(head_dim);
        let k_swa = get("attention.key_length_swa").unwrap_or(k);
        let v_swa = get("attention.value_length_swa").unwrap_or(v);
        self.swa_window = get("attention.sliding_window").unwrap_or(0.0) as u32;
        let (mut full, mut swa) = (0.0, 0.0);
        for l in 0..m.layers as usize {
            // recurrent (state-space / linear-attention) layers keep a small fixed state, not a cache that grows with
            // the context: listed per layer, or (Qwen 3.5) every layer but each full_attention_interval-th one
            if list("attention.recurrent_layers").and_then(|r| r.get(l)).is_some_and(|x| *x != 0.0) {
                continue;
            }
            let listed = list("attention.recurrent_layers").is_some() || list("attention.head_count_kv").is_some();
            if !listed && get("full_attention_interval").filter(|n| *n >= 1.0).is_some_and(|n| (l + 1) % (n as usize) != 0) {
                continue;
            }
            let kvh = list("attention.head_count_kv").and_then(|h| h.get(l).copied()).or(get("attention.head_count_kv")).unwrap_or(heads);
            let windowed = self.swa_window > 0 && list("attention.sliding_window_pattern").and_then(|p| p.get(l)).is_some_and(|x| *x != 0.0);
            if windowed {
                swa += kvh * (k_swa + v_swa) * 2.0;
            } else {
                full += kvh * (k + v) * 2.0;
            }
        }
        self.kv_full_per_token = full as u64;
        self.kv_swa_per_token = swa as u64;
    }
}

/// The model's layout from its header and tensor list (all parts of a split file). Nothing past the header is read.
pub fn layout(path: &Path) -> io::Result<Layout> {
    use std::io::{Seek, SeekFrom};
    let mut parts = vec![path.to_path_buf()];
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    if let Some(i) = name.find("-00001-of-") {
        let total: u32 = name[i + 10..].trim_end_matches(".gguf").parse().unwrap_or(1);
        for k in 2..=total {
            parts.push(path.with_file_name(format!("{}-{k:05}-of-{}", &name[..i], &name[i + 10..])));
        }
    }
    let mut out = Layout::default();
    let mut first: Option<(Meta, BTreeMap<String, f64>, BTreeMap<String, Vec<f64>>)> = None;
    for part in &parts {
        let file = std::fs::File::open(part)?;
        let len = file.metadata()?.len();
        let mut r = BufReader::with_capacity(1 << 20, file);
        let (meta, nums, lists, n) = header_full(&mut r)?;
        let align = nums.get("general.alignment").copied().unwrap_or(32.0).max(1.0) as u64;
        let mut tensors: Vec<(String, u64)> = Vec::with_capacity(n as usize);
        for _ in 0..n {
            let name = string(&mut r)?;
            let dims = u32_(&mut r)?;
            skip(&mut r, dims as u64 * 8 + 4)?; // the dimensions, then the type
            tensors.push((name, u64_(&mut r)?));
        }
        let pos = r.seek(SeekFrom::Current(0))?;
        let data = pos.div_ceil(align) * align;
        tensors.sort_by_key(|t| t.1);
        if first.is_none() {
            out.layers = meta.layers;
            out.max_ctx = meta.context_length.unwrap_or(0);
            out.expert_bytes = vec![0; meta.layers as usize];
            first = Some((meta, nums, lists));
        }
        for (i, (name, off)) in tensors.iter().enumerate() {
            let end = tensors.get(i + 1).map(|t| t.1).unwrap_or(len.saturating_sub(data));
            let size = end.saturating_sub(*off);
            let layer = name.strip_prefix("blk.").and_then(|r| r.split('.').next()).and_then(|n| n.parse::<usize>().ok());
            match layer {
                Some(l) if name.contains("_exps") && l < out.expert_bytes.len() => out.expert_bytes[l] += size,
                _ if name.starts_with("token_embd") || name.starts_with("per_layer_token_embd") => out.embd_bytes += size,
                _ => out.other_bytes += size,
            }
        }
    }
    if let Some((m, nums, lists)) = first {
        out.count_context(&m, &nums, &lists);
    }
    Ok(out)
}

/// `layout`, remembered per file (by size and time) since the panel asks on each refresh.
pub fn layout_cached(path: &Path) -> Option<Layout> {
    use std::collections::HashMap;
    use std::sync::Mutex;
    static CACHE: Mutex<Option<HashMap<std::path::PathBuf, (u64, std::time::SystemTime, Option<Layout>)>>> = Mutex::new(None);
    let md = crate::files::stat(path)?;
    let stamp = (md.len, md.modified);
    let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let map = c.get_or_insert_with(HashMap::new);
    if let Some((l, t, v)) = map.get(path) {
        if (*l, *t) == stamp {
            return v.clone();
        }
    }
    let v = layout(path).ok().filter(|l| l.layers > 0);
    map.insert(path.to_path_buf(), (stamp.0, stamp.1, v.clone()));
    v
}

/// What a model can do besides writing text.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct Abilities {
    pub sees: bool,
    pub hears: bool,
    pub tools: bool,
    pub thinks: bool,
}

pub fn abilities_in(model: &Meta, projector: Option<&Meta>) -> Abilities {
    let t = model.chat_template.as_deref().unwrap_or("");
    Abilities {
        sees: projector.is_some_and(|p| p.sees),
        hears: projector.is_some_and(|p| p.hears),
        tools: t.contains("tools"),
        thinks: ["enable_thinking", "<think>", "reasoning_content", "reasoning_effort"].iter().any(|w| t.contains(w)),
    }
}

/// The same from a model's files (and its projector's). Reading them takes a moment, so the first question starts that on
/// another thread and is answered with None; a later one has it.
pub fn abilities(model: &Path, projector: Option<&Path>) -> Option<Abilities> {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Mutex;
    type Key = (PathBuf, Option<PathBuf>, u64);
    static KNOWN: Mutex<Option<HashMap<Key, Option<Abilities>>>> = Mutex::new(None);
    let key: Key = (model.to_path_buf(), projector.map(Path::to_path_buf), crate::files::len(model).unwrap_or(0));
    let mut k = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    let map = k.get_or_insert_with(HashMap::new);
    if let Some(a) = map.get(&key) {
        return *a;
    }
    map.insert(key.clone(), None);
    drop(k);
    std::thread::spawn(move || {
        let a = read(&key.0).map(|m| abilities_in(&m, key.1.as_deref().and_then(|p| read(p).ok()).as_ref())).unwrap_or_default();
        KNOWN.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(key, Some(a));
    });
    None
}

/// Variables a chat template reads as `name | default(value)`, minus the ones every chat request sets anyway.
pub fn template_flags(t: &str) -> Vec<(String, String)> {
    const STANDARD: &[&str] = &["bos_token", "eos_token", "add_generation_prompt", "messages", "tools", "documents", "tool_choice",
                                "date_string", "strftime_now", "custom_tools", "tools_in_user_message", "builtin_tools", "pad_token", "unk_token"];
    let mut out: Vec<(String, String)> = vec![];
    let mut rest = t;
    while let Some(i) = rest.find("default(") {
        let before = &rest[..i];
        let after = &rest[i + "default(".len()..];
        rest = after;
        let b = before.trim_end();
        let Some(b) = b.strip_suffix('|') else { continue };
        let b = b.trim_end();
        let name: String = b.chars().rev().take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '.').collect::<Vec<_>>().into_iter().rev().collect();
        if name.is_empty() || name.contains('.') || name.chars().next().is_some_and(|c| c.is_ascii_digit()) || STANDARD.contains(&name.as_str()) {
            continue;
        }
        let Some(end) = after.find(')') else { continue };
        let default = after[..end].trim().trim_matches(['"', '\'']).to_string();
        if !out.iter().any(|(n, _)| *n == name) {
            out.push((name, default));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_template_flags_but_not_the_standard_ones() {
        let t = "{%- if conversational_mode | default(false) %}x{% endif %}{{ bos_token | default('') }}\
                 {%- set think = enable_thinking|default(false) -%}{% if message.x | default(1) %}{% endif %}\
                 {% if preserve_thinking | default(false) %}{% endif %}{% if enable_thinking | default(true) %}{% endif %}";
        assert_eq!(template_flags(t), vec![
            ("conversational_mode".to_string(), "false".to_string()),
            ("enable_thinking".to_string(), "false".to_string()),
            ("preserve_thinking".to_string(), "false".to_string()),
        ]);
    }

    #[test]
    fn reads_a_small_gguf_header() {
        let mut f: Vec<u8> = b"GGUF".to_vec();
        f.extend(3u32.to_le_bytes());
        f.extend(0u64.to_le_bytes());
        f.extend(5u64.to_le_bytes());
        let key = |f: &mut Vec<u8>, k: &str| { f.extend((k.len() as u64).to_le_bytes()); f.extend(k.as_bytes()); };
        let s = |f: &mut Vec<u8>, v: &str| { f.extend((v.len() as u64).to_le_bytes()); f.extend(v.as_bytes()); };
        key(&mut f, "general.architecture"); f.extend(8u32.to_le_bytes()); s(&mut f, "gemma4");
        key(&mut f, "general.sampling.temp"); f.extend(6u32.to_le_bytes()); f.extend(1.0f32.to_le_bytes());
        key(&mut f, "tokenizer.ggml.tokens"); f.extend(9u32.to_le_bytes()); f.extend(8u32.to_le_bytes()); f.extend(2u64.to_le_bytes()); s(&mut f, "a"); s(&mut f, "bc");
        key(&mut f, "gemma4.context_length"); f.extend(4u32.to_le_bytes()); f.extend(65536u32.to_le_bytes());
        key(&mut f, "tokenizer.chat_template"); f.extend(8u32.to_le_bytes()); s(&mut f, "{{ x | default(false) }}");
        let dir = std::env::temp_dir().join("qwen-tray-gguf-test.gguf");
        std::fs::write(&dir, &f).unwrap();
        let m = read(&dir).unwrap();
        let _ = std::fs::remove_file(&dir);
        assert_eq!(m.arch, "gemma4");
        assert_eq!(m.context_length, Some(65536));
        assert_eq!(m.sampling.get("temp"), Some(&1.0));
        assert_eq!(m.chat_template.as_deref(), Some("{{ x | default(false) }}"));
    }
}

#[cfg(test)]
mod live {
    /// Prints the layout of the models listed in the developer's data file (read only):
    /// `cargo test -- --ignored --nocapture layouts`, with QWEN_TRAY_DEV set (see `crate::dev_data`)
    #[test]
    #[ignore]
    fn layouts() {
        let Some(data) = crate::dev_data() else { return };
        for p in data["ggufs"].as_array().into_iter().flatten().filter_map(|p| p.as_str()) {
            let Ok(l) = super::layout(std::path::Path::new(p)) else { println!("{p}: unreadable"); continue };
            let exp: u64 = l.expert_bytes.iter().sum();
            println!("{} | layers {} | experts {:.2} GB ({:.3} GB/layer) | other {:.2} GB | embd {:.2} GB | kv at 16K {:.2} GB",
                std::path::Path::new(p).file_name().unwrap().to_string_lossy(), l.layers, exp as f64 / 1e9, exp as f64 / 1e9 / l.layers.max(1) as f64,
                l.other_bytes as f64 / 1e9, l.embd_bytes as f64 / 1e9, l.kv_bytes(16384) as f64 / 1e9);
        }
    }

    #[test]
    fn what_a_model_can_do() {
        use super::{Abilities, Meta, abilities_in};
        let m = |t: &str| Meta { chat_template: Some(t.into()), ..Default::default() };
        let eyes = Meta { sees: true, ..Default::default() };
        assert_eq!(abilities_in(&m("{% if tools %}{% endif %}{{ enable_thinking }}"), Some(&eyes)), Abilities { sees: true, hears: false, tools: true, thinks: true });
        assert_eq!(abilities_in(&Meta::default(), None), Abilities::default());
    }
}
