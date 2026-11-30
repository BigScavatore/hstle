//! Impostazioni salvate su disco: server, sessione, preferenze audio.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(default)]
pub struct Config {
    pub server: String,
    pub username: String,
    /// Token della sessione: chi ha questo file è dentro all'account, come un cookie del browser.
    pub token: String,
    pub noise: Option<bool>,
    pub input_device: String,
    pub output_device: String,
    /// Volume per persona (id utente -> percentuale 0-200).
    pub volumes: HashMap<i64, i32>,
}

impl Config {
    pub fn noise(&self) -> bool {
        self.noise.unwrap_or(true)
    }

    fn path() -> Option<PathBuf> {
        let dirs = directories::ProjectDirs::from("it", "hstle", "Hstle")?;
        Some(dirs.config_dir().join("client.json"))
    }

    pub fn load() -> Self {
        Self::path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let Some(path) = Self::path() else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(&path, s);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
            }
        }
    }
}

/// "esempio.it" -> "https://esempio.it"; toglie la barra finale.
pub fn normalize_server(raw: &str) -> String {
    let s = raw.trim().trim_end_matches('/');
    if s.starts_with("http://") || s.starts_with("https://") {
        s.to_string()
    } else if s.starts_with("127.") || s.starts_with("localhost") || s.starts_with("192.168.") {
        format!("http://{s}")
    } else {
        format!("https://{s}")
    }
}

/// Indirizzo del WebSocket a partire da quello del server.
pub fn ws_url(server: &str) -> String {
    if let Some(rest) = server.strip_prefix("https://") {
        format!("wss://{rest}/ws")
    } else if let Some(rest) = server.strip_prefix("http://") {
        format!("ws://{rest}/ws")
    } else {
        format!("wss://{server}/ws")
    }
}
