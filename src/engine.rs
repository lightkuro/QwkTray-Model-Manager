//! The programs that run text models: Strata, which has presets of its own, and those the tray starts itself for a model
//! file (llama.cpp's llama-server, Basalt). A model's id says which: "llama:<name>", "basalt:<name>", else a Strata preset.

use std::path::{Path, PathBuf};

use crate::config::{BASALT_PREFIX, BasaltModel, LLAMA_PREFIX, LlamaModel, Settings};
use crate::strata::{self, Metrics, Server};
use crate::{basalt, llama};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Engine {
    #[default]
    Strata,
    Llama,
    Basalt,
}

impl Engine {
    pub fn of(id: &str) -> Engine {
        if id.starts_with(LLAMA_PREFIX) {
            Engine::Llama
        } else if id.starts_with(BASALT_PREFIX) {
            Engine::Basalt
        } else {
            Engine::Strata
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Engine::Strata => "Strata",
            Engine::Llama => "llama.cpp",
            Engine::Basalt => "Basalt",
        }
    }

    /// What apps are told ("backend").
    pub fn key(self) -> &'static str {
        match self {
            Engine::Strata => "strata",
            Engine::Llama => "llama",
            Engine::Basalt => "basalt",
        }
    }

    /// Unloading a model ends its server. (Strata's stays up, and loads the model again with the next request: from
    /// these, "unloaded" means it's still loading.)
    pub fn ends(self) -> bool {
        self != Engine::Strata
    }

    pub fn health(self, port: u16) -> Server {
        match self {
            Engine::Strata => strata::health(port),
            Engine::Llama => llama::health(port),
            Engine::Basalt => basalt::health(port),
        }
    }

    /// Basalt's figures have the same names as Strata's.
    pub fn metrics(self, port: u16) -> Option<Metrics> {
        if self == Engine::Llama { llama::metrics(port) } else { strata::metrics(port) }
    }

    /// When the tray started this model's server.
    pub fn started(self, log_dir: &Path, name: &str) -> Option<f64> {
        match self {
            Engine::Strata => None,
            Engine::Llama => llama::started(log_dir, name),
            Engine::Basalt => basalt::started(log_dir, name),
        }
    }
}

/// A model's id without what says who runs it.
pub fn plain(id: &str) -> &str {
    id.strip_prefix(LLAMA_PREFIX).or_else(|| id.strip_prefix(BASALT_PREFIX)).unwrap_or(id)
}

/// Where the programs are, and what every Basalt start gets.
#[derive(Clone)]
pub struct Tools {
    pub strata: PathBuf,
    pub llama_dir: PathBuf,
    pub basalt_dir: PathBuf,
    pub think: basalt::Think,
    pub log_dir: PathBuf,
}

/// A model whose server the tray starts itself.
#[derive(Clone, Debug, PartialEq)]
pub enum Own {
    Llama(LlamaModel),
    Basalt(BasaltModel),
}

impl Own {
    pub fn find(id: &str, s: &Settings) -> Option<Own> {
        let name = plain(id);
        match Engine::of(id) {
            Engine::Strata => None,
            Engine::Llama => s.llama_models.iter().find(|m| m.name == name).cloned().map(Own::Llama),
            Engine::Basalt => s.basalt_models.iter().find(|m| m.name == name).cloned().map(Own::Basalt),
        }
    }

    pub fn engine(&self) -> Engine {
        match self {
            Own::Llama(_) => Engine::Llama,
            Own::Basalt(_) => Engine::Basalt,
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Own::Llama(m) => &m.name,
            Own::Basalt(m) => &m.name,
        }
    }

    pub fn port(&self) -> u16 {
        match self {
            Own::Llama(m) => m.port,
            Own::Basalt(m) => m.port,
        }
    }

    pub fn ctx(&self) -> u32 {
        match self {
            Own::Llama(m) => m.ctx,
            Own::Basalt(m) => m.ctx,
        }
    }

    pub fn with_ctx(mut self, ctx: u32) -> Own {
        match &mut self {
            Own::Llama(m) => m.ctx = ctx,
            Own::Basalt(m) => m.ctx = ctx,
        }
        self
    }

    pub fn health(&self) -> Server {
        self.engine().health(self.port())
    }

    /// (llama-server is up by then and still loading; Basalt has loaded)
    pub fn start(&self, t: &Tools) -> Result<(), String> {
        match self {
            Own::Llama(m) => llama::start(&t.llama_dir, m, &t.log_dir),
            Own::Basalt(m) => basalt::start(&t.basalt_dir, m, &t.think, &t.log_dir),
        }
    }

    pub fn stop(&self, log_dir: &Path) -> Result<(), String> {
        stop(self.engine(), self.name(), self.port(), log_dir)
    }
}

/// End the server of a model that may be off the list already.
pub fn stop(engine: Engine, name: &str, port: u16, log_dir: &Path) -> Result<(), String> {
    match engine {
        Engine::Strata => Err("Strata stops its own".into()),
        Engine::Llama => llama::stop(log_dir, name, port),
        Engine::Basalt => basalt::stop(log_dir, name, port),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_says_who_runs_it() {
        assert_eq!(["qwen4-35b", "llama:a", "basalt:a"].map(Engine::of), [Engine::Strata, Engine::Llama, Engine::Basalt]);
        assert_eq!(["qwen4-35b", "llama:a", "basalt:a"].map(plain), ["qwen4-35b", "a", "a"]);
        let mut s = Settings::default();
        s.llama_models = vec![LlamaModel { name: "a".into(), port: 8081, ..Default::default() }];
        s.basalt_models = vec![BasaltModel { name: "a".into(), port: 8110, ..Default::default() }];
        assert_eq!(["llama:a", "basalt:a", "basalt:b", "a"].map(|id| Own::find(id, &s).map(|o| o.port())), [Some(8081), Some(8110), None, None]);
        assert_eq!(Own::find("basalt:a", &s).unwrap().with_ctx(4096).ctx(), 4096);
    }
}
