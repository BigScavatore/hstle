//! Impostazioni salvate su disco: server, sessione, preferenze audio.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

pub const ZOOM_MIN: f32 = 0.5;
pub const ZOOM_MAX: f32 = 2.0;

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
    /// Volume dell'audio delle condivisioni schermo, per persona (0-200).
    pub stream_volumes: HashMap<i64, i32>,
    /// Zoom dell'interfaccia (1.0 = 100%).
    pub zoom: Option<f32>,
    /// Condividere anche l'audio del computer insieme allo schermo.
    pub share_audio: Option<bool>,
    /// Suoni di entrata e uscita dalla chiamata.
    pub sounds: Option<bool>,
    /// Qualità della condivisione schermo: 0 fluidità, 1 bilanciata, 2 nitidezza.
    pub share_mode: Option<i32>,
    /// Scaricare e installare da soli le versioni nuove.
    pub auto_update: Option<bool>,
}

impl Config {
    pub fn noise(&self) -> bool {
        self.noise.unwrap_or(true)
    }

    pub fn zoom(&self) -> f32 {
        self.zoom.unwrap_or(1.0).clamp(ZOOM_MIN, ZOOM_MAX)
    }

    pub fn share_audio(&self) -> bool {
        // Su Linux l'audio catturato include le voci della chiamata: meglio sceglierlo apposta.
        self.share_audio.unwrap_or(crate::sysaudio::excludes_call())
    }

    pub fn share_mode(&self) -> crate::media::ShareMode {
        crate::media::ShareMode::from_index(self.share_mode.unwrap_or(1))
    }

    pub fn auto_update(&self) -> bool {
        self.auto_update.unwrap_or(true)
    }

    pub fn sounds(&self) -> bool {
        self.sounds.unwrap_or(true)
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
