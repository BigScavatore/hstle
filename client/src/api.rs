//! Le poche chiamate HTTP del server: accesso, registrazione, uscita, inviti.
//! Sono bloccanti (ureq): si chiamano da `spawn_blocking`.

use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize, Clone, Debug)]
pub struct User {
    pub id: i64,
    pub username: String,
    #[serde(default)]
    pub is_admin: bool,
}

#[derive(Deserialize)]
pub struct AuthResponse {
    pub token: String,
    #[allow(dead_code)]
    pub user: User,
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(20)))
        // Gli errori 4xx hanno un corpo JSON con il motivo: li leggiamo noi.
        .http_status_as_error(false)
        .build()
        .into()
}

fn error_of(status: u16, body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
        .unwrap_or_else(|| match status {
            404 => "A questo indirizzo non c'è un server Hstle. Apri Hstle nel browser e copia \
                    l'indirizzo dalla barra (con l'eventuale /percorso o :porta)."
                .to_string(),
            _ => format!("il server ha risposto {status}"),
        })
}

/// Accesso (`invite` = None) o registrazione.
pub fn auth(
    server: &str,
    username: &str,
    password: &str,
    invite: Option<&str>,
    register: bool,
) -> Result<AuthResponse, String> {
    let path = if register { "register" } else { "login" };
    let body = json!({ "username": username, "password": password, "invite": invite });
    let mut res = agent()
        .post(&format!("{server}/api/{path}"))
        .send_json(&body)
        .map_err(|e| format!("impossibile raggiungere il server: {e}"))?;
    let status = res.status().as_u16();
    let text = res.body_mut().read_to_string().unwrap_or_default();
    if status != 200 {
        return Err(error_of(status, &text));
    }
    serde_json::from_str(&text).map_err(|_| "risposta del server non valida".to_string())
}

pub fn logout(server: &str, token: &str) {
    let _ = agent()
        .post(&format!("{server}/api/logout"))
        .header("Authorization", &format!("Bearer {token}"))
        .send_empty();
}

pub fn create_invite(server: &str, token: &str) -> Result<String, String> {
    let mut res = agent()
        .post(&format!("{server}/api/invites"))
        .header("Authorization", &format!("Bearer {token}"))
        .send_empty()
        .map_err(|e| e.to_string())?;
    let status = res.status().as_u16();
    let text = res.body_mut().read_to_string().unwrap_or_default();
    if status != 200 {
        return Err(error_of(status, &text));
    }
    serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| v.get("code").and_then(|c| c.as_str()).map(str::to_string))
        .ok_or_else(|| "risposta del server non valida".to_string())
}
