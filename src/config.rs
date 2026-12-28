use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::env;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Local,
    Remote,
}

impl Default for Mode {
    fn default() -> Self {
        Self::Local
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub mode: Mode,
    #[serde(default)]
    pub remote_url: Option<String>,
    #[serde(default)]
    pub zoom_level: Option<f64>,
    #[serde(default)]
    pub hide_titlebar: Option<bool>,
    #[serde(default)]
    pub fullscreen: bool,
    #[serde(default)]
    pub maximized: bool,
    #[serde(default)]
    pub window_width: Option<i32>,
    #[serde(default)]
    pub window_height: Option<i32>,
    #[serde(default)]
    pub permissions: BTreeMap<String, Vec<String>>,
}

pub fn is_permission_allowed(origin: &str, keys: &[&str]) -> bool {
    let cfg = load_config();
    let Some(allowed) = cfg.permissions.get(origin) else {
        return false;
    };
    keys.iter().all(|k| allowed.iter().any(|a| a == k))
}

pub fn grant_permissions(origin: &str, keys: &[&str]) {
    let mut cfg = load_config();
    let entry = cfg.permissions.entry(origin.to_string()).or_default();
    for k in keys {
        if !entry.iter().any(|a| a == k) {
            entry.push((*k).to_string());
        }
    }
    entry.sort();
    save_config(&cfg);
}

pub fn revoke_permission(origin: &str, key: &str) {
    let mut cfg = load_config();
    if let Some(entry) = cfg.permissions.get_mut(origin) {
        entry.retain(|a| a != key);
        if entry.is_empty() {
            cfg.permissions.remove(origin);
        }
        save_config(&cfg);
    }
}

pub fn clear_permissions() {
    let mut cfg = load_config();
    cfg.permissions.clear();
    save_config(&cfg);
}

pub fn saved_permission_count() -> usize {
    load_config()
        .permissions
        .values()
        .map(|v| v.len())
        .sum()
}

fn config_path() -> PathBuf {
    let home = env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    let config_home = env::var("XDG_CONFIG_HOME").unwrap_or_else(|_| format!("{home}/.config"));
    PathBuf::from(format!("{config_home}/pi-roam-gtk/config.json"))
}

pub fn load_config() -> AppConfig {
    let path = config_path();
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_config(cfg: &AppConfig) {
    let path = config_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(cfg) {
        let _ = std::fs::write(&path, format!("{json}\n"));
    }
}

/// Extract `scheme://host[:port]` from an HTTP(S) URL.
pub fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme_lower = scheme.to_ascii_lowercase();
    if scheme_lower != "http" && scheme_lower != "https" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    Some(format!("{scheme_lower}://{authority}"))
}

/// Normalize a user-entered URL into `(load_url, saved_base_url)`:
/// - Adds `https://` if no scheme is given (or `http://` for localhost / 127.0.0.1).
/// - `load_url` preserves any path/fragment (so one-time sign-in links work).
/// - `saved_base_url` strips one-time sign-in/invite paths and `#fragments` so secrets are never stored.
pub fn normalize_remote_url(raw: &str) -> Result<(String, String), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Please enter a remote URL.".to_string());
    }

    let load_url = if trimmed.contains("://") {
        trimmed.to_string()
    } else if trimmed.starts_with("localhost")
        || trimmed.starts_with("127.0.0.1")
        || trimmed.starts_with("[::1]")
    {
        format!("http://{trimmed}")
    } else {
        format!("https://{trimmed}")
    };

    let origin = origin_of(&load_url)
        .ok_or_else(|| "URL must be a valid http:// or https:// address.".to_string())?;

    // Strip fragment and any one-time sign-in / invite route before persisting
    let without_frag = load_url.split('#').next().unwrap_or(&load_url);
    let saved_base_url = if without_frag.contains("/_pi-roam/") || without_frag.contains("/_p4/") {
        format!("{origin}/")
    } else {
        without_frag.to_string()
    };

    Ok((load_url, saved_base_url))
}
