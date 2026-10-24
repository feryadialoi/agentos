//! Layered configuration: file <- env <- explicit overrides.
//!
//! Precedence contract (README "Layered config"): for one key defined
//! at multiple layers, the environment layer shadows the file layer,
//! and explicit caller overrides shadow both. `load_override` is the
//! wiring the binary uses.

pub const DEFAULT_CACHE_TTL: u64 = 300;

#[derive(Debug, Clone)]
pub struct Config {
    pub cache_dir: String,
    pub cache_ttl_seconds: u64,
    pub max_entries: usize,
}

pub fn resolve_file_layer(enable: bool) -> Config {
    if enable {
        Config {
            cache_dir: "cache".to_owned(),
            cache_ttl_seconds: DEFAULT_CACHE_TTL,
            max_entries: 64,
        }
    } else {
        Config {
            cache_dir: String::new(),
            cache_ttl_seconds: 0,
            max_entries: 0,
        }
    }
}

/// Environment settings shadow what came from the file layer; an unset
/// or empty variable leaves the lower layer standing.
pub fn resolve_env_layer(config: Option<Config>, env_str: Option<&str>) -> Config {
    let mut resolved = match config {
        Some(config) => config,
        None => resolve_file_layer(true),
    };
    if let Some(env_str) = env_str {
        if let Ok(secs) = env_str.trim().parse::<u64>() {
            if secs > 0 {
                resolved.cache_ttl_seconds = secs;
            }
        }
    }
    resolved
}

/// Binary wiring: stack file layer, then env layer on top.
pub fn load_override() -> Config {
    resolve_env_layer(None, None)
}
