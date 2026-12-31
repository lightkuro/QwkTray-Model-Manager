//! Saved setups per model ("fast, 16K" / "long, 128K"), and how long each model takes to load.

use serde::{Deserialize, Serialize};

use crate::config::{BASALT_PREFIX, LLAMA_PREFIX, Settings};
use crate::engine::{Engine, plain};

/// One saved way to run a model. Strata models only have a context; the rest is llama.cpp's.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct Setup {
    pub name: String,
    pub ctx: u32,
    pub gpu_layers: Option<i32>,
    pub cpu_moe: bool,
    pub cpu_moe_layers: u32,
    pub args: Vec<String>,
}

impl Setup {
    /// The same settings, whatever it's called.
    fn same(&self, o: &Setup) -> bool {
        Setup { name: String::new(), ..self.clone() } == Setup { name: String::new(), ..o.clone() }
    }
}

const NAME_MAX: usize = 24;

impl Settings {
    /// How `id` is set now. `ctx` is what a Strata preset has when nothing is set here.
    pub fn setup_now(&self, id: &str, ctx: u32) -> Option<Setup> {
        match id.strip_prefix(LLAMA_PREFIX) {
            Some(n) => self.llama_models.iter().find(|m| m.name == n).map(|m| Setup {
                name: String::new(),
                ctx: m.ctx,
                gpu_layers: Some(m.gpu_layers),
                cpu_moe: m.cpu_moe,
                cpu_moe_layers: m.cpu_moe_layers,
                args: m.args.clone(),
            }),
            None if Engine::of(id) == Engine::Basalt => None, // its profiles are entries of their own
            None => Some(Setup { ctx: self.model_ctx.get(id).copied().unwrap_or(ctx), ..Default::default() }),
        }
    }

    /// The saved setup in use, if what's set now is one of them.
    pub fn setup_name(&self, id: &str, ctx: u32) -> Option<String> {
        let now = self.setup_now(id, ctx)?;
        self.setups.get(id)?.iter().find(|s| s.same(&now)).map(|s| s.name.clone())
    }

    /// Save how it's set now under a name; the same name again replaces it.
    pub fn save_setup(&mut self, id: &str, name: &str, ctx: u32) -> bool {
        let name: String = name.trim().replace('|', " ").chars().take(NAME_MAX).collect();
        let Some(now) = self.setup_now(id, ctx).filter(|_| !name.is_empty()) else { return false };
        let new = Setup { name: name.clone(), ..now };
        let list = self.setups.entry(id.to_string()).or_default();
        match list.iter_mut().find(|s| s.name.eq_ignore_ascii_case(&name)) {
            Some(s) => *s = new,
            None => list.push(new),
        }
        true
    }

    /// Set the model the way that setup has it. False when there's no such setup or model.
    pub fn use_setup(&mut self, id: &str, name: &str) -> bool {
        let Some(s) = self.setups.get(id).and_then(|l| l.iter().find(|s| s.name == name)).cloned() else { return false };
        match id.strip_prefix(LLAMA_PREFIX) {
            Some(n) => {
                let Some(m) = self.llama_models.iter_mut().find(|m| m.name == n) else { return false };
                m.set_senses(false); // remembers the file, in case this setup is for text only
                (m.ctx, m.cpu_moe, m.cpu_moe_layers, m.args) = (s.ctx, s.cpu_moe, s.cpu_moe_layers, s.args);
                if m.args.iter().any(|x| x == "--mmproj" || x == "-mm") {
                    m.mmproj_off = Default::default();
                }
                m.gpu_layers = s.gpu_layers.unwrap_or(m.gpu_layers);
            }
            None if Engine::of(id) == Engine::Basalt => return false,
            None => {
                self.model_ctx.insert(id.to_string(), s.ctx);
            }
        }
        true
    }

    /// Another entry for the same file, with settings of its own from here on. Returns its id. It takes no disk space.
    pub fn copy_model(&mut self, id: &str, name: &str) -> Option<String> {
        let label: String = name.trim().chars().take(60).collect();
        let engine = Engine::of(id);
        let at = match engine {
            Engine::Strata => return None,
            Engine::Llama => self.llama_models.iter().position(|m| m.name == plain(id))?,
            Engine::Basalt => self.basalt_models.iter().position(|m| m.name == plain(id))?,
        };
        // what apps ask for: letters, digits and . _ - only
        let plain: String = label.chars().map(|c| if c.is_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '-' }).collect();
        let plain = plain.split('-').filter(|p| !p.is_empty()).collect::<Vec<_>>().join("-");
        if plain.is_empty() {
            return None;
        }
        let taken = |n: &str| match engine {
            Engine::Basalt => self.basalt_models.iter().any(|m| m.name.eq_ignore_ascii_case(n)),
            _ => self.llama_models.iter().any(|m| m.name.eq_ignore_ascii_case(n)),
        };
        let name = std::iter::once(plain.clone()).chain((2..).map(|i| format!("{plain}-{i}"))).find(|n| !taken(n))?;
        let new = if engine == Engine::Basalt {
            let copy = crate::config::BasaltModel { name: name.clone(), port: self.free_port(8110), ..self.basalt_models[at].clone() };
            self.basalt_models.insert(at + 1, copy);
            format!("{BASALT_PREFIX}{name}")
        } else {
            let copy = crate::config::LlamaModel { name: name.clone(), port: self.free_port(8081), ..self.llama_models[at].clone() };
            self.llama_models.insert(at + 1, copy);
            format!("{LLAMA_PREFIX}{name}")
        };
        if label != name {
            self.model_names.insert(new.clone(), label);
        }
        Some(new)
    }

    /// Take a llama.cpp or Basalt model off the list, with what was kept for it. The file stays.
    pub fn remove_model(&mut self, id: &str) {
        if Engine::of(id) == Engine::Basalt {
            let Some(at) = self.basalt_models.iter().position(|m| m.name == plain(id)) else { return };
            self.basalt_models.remove(at);
        } else {
            let Some(at) = self.llama_models.iter().position(|m| Some(m.name.as_str()) == id.strip_prefix(LLAMA_PREFIX)) else { return };
            let m = self.llama_models.remove(at);
            // from a model folder: the next rescan leaves it out, rather than bringing it back (not while a copy uses the file)
            if !m.source.is_empty() && !self.llama_models.iter().any(|o| o.gguf == m.gguf) {
                self.folder_skip.push(m.gguf);
            }
        }
        self.model_names.remove(id);
        self.setups.remove(id);
        self.speed_tests.remove(id);
        self.last_speeds.remove(id);
        if let Some(l) = &mut self.two_only {
            l.retain(|m| m != id);
        }
        self.hidden_models.retain(|h| h != id);
        self.pinned_models.retain(|h| h != id);
    }

    pub fn delete_setup(&mut self, id: &str, name: &str) {
        if let Some(l) = self.setups.get_mut(id) {
            l.retain(|s| s.name != name);
            if l.is_empty() {
                self.setups.remove(id);
            }
        }
    }

    /// Remember how long a step took, leaning on the newest (a load is quicker while the file is still in memory).
    pub fn learn_time(&mut self, step: &str, secs: f32) {
        if (0.5..900.0).contains(&secs) {
            self.load_secs.entry(step.to_string()).and_modify(|t| *t = *t * 0.4 + secs * 0.6).or_insert(secs);
        }
    }
}

/// How far a step is and what to say about it, from how long it has run and how long it took before. It slows down
/// near the end instead of claiming to be done; past the usual time it says so.
pub fn progress(elapsed: f32, usual: Option<f32>) -> (f32, String) {
    let Some(usual) = usual.filter(|u| *u > 0.0) else {
        return (-1.0, if elapsed >= 3.0 { format!("{elapsed:.0} s") } else { String::new() });
    };
    let t = elapsed / usual;
    let frac = if t < 0.9 { t } else { 0.9 + 0.09 * (1.0 - (-(t - 0.9) * 3.0).exp()) };
    let left = usual - elapsed;
    let text = if left > 12.0 {
        format!("about {:.0} s left", (left / 5.0).round() * 5.0)
    } else if left >= 2.0 {
        format!("about {left:.0} s left")
    } else if t < 1.4 {
        "almost done".into()
    } else {
        format!("longer than usual, {elapsed:.0} s")
    };
    (frac.clamp(0.0, 0.99), text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LlamaModel;

    #[test]
    fn a_setup_saves_and_comes_back() {
        let mut s = Settings::default();
        s.llama_models = vec![LlamaModel { name: "m".into(), ctx: 16384, gpu_layers: 30, args: vec!["-fa".into(), "on".into()], ..Default::default() }];
        assert!(s.save_setup("llama:m", " fast ", 0));
        let m = &mut s.llama_models[0];
        (m.ctx, m.gpu_layers, m.args) = (131072, 20, vec![]);
        assert_eq!(s.setup_name("llama:m", 0), None, "changed by hand: no setup is in use");
        assert!(s.save_setup("llama:m", "long", 0));
        assert_eq!(s.setup_name("llama:m", 0).as_deref(), Some("long"));
        assert!(s.use_setup("llama:m", "fast"));
        assert_eq!((s.llama_models[0].ctx, s.llama_models[0].gpu_layers, s.llama_models[0].args.len()), (16384, 30, 2));
        // same name: replaced, not doubled; an empty name isn't saved
        s.llama_models[0].ctx = 8192;
        assert!(s.save_setup("llama:m", "FAST", 0) && !s.save_setup("llama:m", "  ", 0));
        assert_eq!(s.setups["llama:m"].len(), 2);
        s.delete_setup("llama:m", "long");
        s.delete_setup("llama:m", "FAST");
        assert!(s.setups.is_empty() && !s.use_setup("llama:m", "fast"));
    }

    fn seeing() -> Settings {
        let mut s = Settings::default();
        s.llama_models = vec![LlamaModel { name: "m".into(), gguf: "m.gguf".into(), port: 8081, source: "dir".into(),
                                           args: ["--temp", "1", "--mmproj", "eyes.gguf", "-fa", "on"].map(String::from).to_vec(), ..Default::default() }];
        s
    }

    #[test]
    fn pictures_and_sound_can_be_off_and_on_again() {
        let mut s = seeing();
        let m = &mut s.llama_models[0];
        assert_eq!(m.senses(), Some(("eyes.gguf".into(), true)));
        m.set_senses(false);
        m.set_senses(false);
        assert_eq!((m.args.join(" ").as_str(), m.senses()), ("--temp 1 -fa on", Some(("eyes.gguf".into(), false))));
        assert!(s.save_setup("llama:m", "text", 0));
        s.llama_models[0].set_senses(true);
        assert_eq!(s.llama_models[0].args.join(" "), "--temp 1 -fa on --mmproj eyes.gguf");
        assert!(s.save_setup("llama:m", "all", 0));
        // a setup without it doesn't lose the file
        assert!(s.use_setup("llama:m", "text"));
        assert_eq!(s.llama_models[0].senses(), Some(("eyes.gguf".into(), false)));
        assert!(s.use_setup("llama:m", "all"));
        assert_eq!((s.llama_models[0].senses(), s.llama_models[0].mmproj_off.as_os_str().is_empty()), (Some(("eyes.gguf".into(), true)), true));
        assert_eq!(LlamaModel::default().senses(), None);
        // in normal RAM: once in the arguments, and still so after off and on
        let m = &mut s.llama_models[0];
        m.set_senses_in_ram(true);
        m.set_senses_in_ram(true);
        m.set_senses(false);
        m.set_senses(true);
        assert_eq!((m.senses_in_ram(), m.args.iter().filter(|a| *a == "--no-mmproj-offload").count()), (true, 1));
        m.set_senses_in_ram(false);
        assert_eq!(m.args.join(" "), "--temp 1 -fa on --mmproj eyes.gguf");
    }

    #[test]
    fn a_copy_has_settings_of_its_own() {
        let mut s = seeing();
        let id = s.copy_model("llama:m", " My model: 8K ").unwrap();
        assert_eq!((id.as_str(), s.model_label(&id).as_str()), ("llama:My-model-8K", "My model: 8K"));
        assert_eq!(s.copy_model("llama:m", "my-model-8k").as_deref(), Some("llama:my-model-8k-2"));
        assert!(s.copy_model("llama:m", " / ").is_none() && s.copy_model("llama:x", "a").is_none());
        let c = s.llama_models.iter().position(|m| m.name == "My-model-8K").unwrap();
        s.llama_models[c].ctx = 8192;
        s.llama_models[c].set_senses(false);
        let m = &s.llama_models[0];
        assert_eq!((m.ctx, m.senses().unwrap().1, &m.gguf == &s.llama_models[c].gguf), (16384, true, true));
        let mut ports: Vec<u16> = s.llama_models.iter().map(|m| m.port).collect();
        ports.sort();
        assert_eq!(ports, [8081, 8082, 8083]);
        // the file is only left out of rescans once nothing uses it
        s.remove_model("llama:m");
        s.remove_model("llama:my-model-8k-2");
        assert!(s.folder_skip.is_empty() && s.llama_models.len() == 1);
        s.remove_model(&id);
        assert!(s.folder_skip.len() == 1 && s.llama_models.is_empty() && !s.model_names.contains_key(&id));
    }

    #[test]
    fn a_strata_setup_is_its_context() {
        let mut s = Settings::default();
        assert!(s.save_setup("big", "normal", 65536));
        s.model_ctx.insert("big".into(), 262144);
        assert!(s.save_setup("big", "long", 65536));
        assert!(s.use_setup("big", "normal"));
        assert_eq!((s.model_ctx["big"], s.setup_name("big", 65536).as_deref()), (65536, Some("normal")));
    }

    #[test]
    fn progress_never_goes_back_or_claims_to_be_done() {
        let mut last = 0.0;
        for i in 0..400 {
            let (f, _) = progress(i as f32 * 0.5, Some(40.0));
            assert!(f >= last && f < 1.0);
            last = f;
        }
        assert_eq!(progress(10.0, Some(40.0)).1, "about 30 s left");
        assert_eq!(progress(35.0, Some(40.0)).1, "about 5 s left");
        assert_eq!(progress(39.5, Some(40.0)).1, "almost done");
        assert!(progress(80.0, Some(40.0)).1.starts_with("longer than usual"));
        assert_eq!(progress(10.0, None).0, -1.0, "never timed: no made-up bar");
    }

    #[test]
    fn times_lean_on_the_newest() {
        let mut s = Settings::default();
        s.learn_time("loading|m", 60.0);
        s.learn_time("loading|m", 10.0);
        assert!((s.load_secs["loading|m"] - 30.0).abs() < 0.01);
        s.learn_time("loading|m", 5000.0);
        assert!((s.load_secs["loading|m"] - 30.0).abs() < 0.01, "a PC that slept isn't a load time");
    }

    #[test]
    fn a_basalt_model_is_copied_and_removed() {
        use crate::config::BasaltModel;
        let mut s = Settings::default();
        s.basalt_models = vec![BasaltModel { name: "m".into(), file: "m.basalt".into(), port: 8110, kv: "compact".into(), ..Default::default() }];
        s.llama_models = vec![LlamaModel { name: "m".into(), port: 8111, ..Default::default() }];
        assert_eq!(s.copy_model("basalt:m", "m").as_deref(), Some("basalt:m-2"));
        assert_eq!((s.basalt_models[1].port, s.basalt_models[1].kv.as_str(), s.llama_models.len()), (8112, "compact", 1), "a port nothing else has");
        assert!(!s.save_setup("basalt:m", "fast", 0) && s.model_ctx.is_empty());
        s.model_names.insert("basalt:m".into(), "Mine".into());
        s.remove_model("basalt:m");
        assert_eq!((s.basalt_models.len(), s.llama_models.len()), (1, 1));
        assert!(!s.model_names.contains_key("basalt:m") && s.model_names.contains_key("basalt:m-2"), "the copy keeps its own name");
    }
}
