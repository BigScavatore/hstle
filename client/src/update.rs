//! Aggiornamenti automatici, come nelle app: all'avvio e ogni qualche ora si guarda su GitHub
//! se c'è una Release più nuova; se sì, si scarica l'eseguibile, si controlla che sia integro
//! (SHA-256 pubblicato insieme) e si sostituisce quello in uso. La versione nuova parte al
//! prossimo avvio, o subito con "riavvia".
//!
//! Solo le build fatte dal workflow hanno un numero di versione (`HSTLE_VERSION`): quelle
//! compilate a mano non si aggiornano da sole.

use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::time::Duration;

/// Versione di questa build ("0.1.3"), o None se compilata a mano.
pub const VERSION: Option<&str> = option_env!("HSTLE_VERSION");

const LATEST: &str = "https://api.github.com/repos/BigScavatore/hstle/releases/latest";
/// L'eseguibile più grande che si accetta di scaricare.
const MAX_SIZE: u64 = 200 * 1024 * 1024;

/// Nome del file dell'eseguibile per questo sistema, tra quelli allegati alla Release.
fn asset_name() -> Option<&'static str> {
    if cfg!(all(windows, target_arch = "x86_64")) {
        Some("hstle-client-windows-x64.exe")
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("hstle-client-linux-x64")
    } else {
        None
    }
}

/// Esito di un controllo.
pub enum Found {
    /// Già all'ultima versione (o aggiornamenti non possibili per questa build).
    UpToDate,
    /// Versione nuova scaricata e installata: parte al prossimo avvio.
    Installed(String),
    /// Versione nuova che non si è potuta installare da sola (pagina da cui scaricarla).
    Manual { version: String, page: String },
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

/// "client-v0.1.3" o "0.1.3" -> (0, 1, 3).
pub fn parse(v: &str) -> Option<(u32, u32, u32)> {
    let v = v.trim().trim_start_matches("client-v").trim_start_matches('v');
    let mut it = v.split(['.', '-']).map(|p| p.parse::<u32>());
    Some((it.next()?.ok()?, it.next()?.ok()?, it.next()?.ok()?))
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(120)))
        .build()
        .into()
}

fn get_bytes(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>, String> {
    let mut res = agent
        .get(url)
        .header("User-Agent", "hstle-client")
        .call()
        .map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    res.body_mut()
        .as_reader()
        .take(MAX_SIZE)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    Ok(buf)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Controlla e, se serve, installa. Bloccante: va chiamata fuori dal thread dell'interfaccia.
pub fn check_and_install() -> Result<Found, String> {
    let (Some(current), Some(asset)) = (VERSION.and_then(parse), asset_name()) else {
        return Ok(Found::UpToDate);
    };
    let agent = agent();
    // HSTLE_UPDATE_URL: solo per provare gli aggiornamenti con un server locale.
    let latest_url = std::env::var("HSTLE_UPDATE_URL").unwrap_or_else(|_| LATEST.to_string());
    let mut res = agent
        .get(&latest_url)
        .header("User-Agent", "hstle-client")
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| format!("controllo aggiornamenti: {e}"))?;
    let rel: Release = res.body_mut().read_json().map_err(|e| e.to_string())?;
    let Some(latest) = parse(&rel.tag_name) else { return Ok(Found::UpToDate) };
    if latest <= current {
        return Ok(Found::UpToDate);
    }
    let version = format!("{}.{}.{}", latest.0, latest.1, latest.2);
    let manual = |why: String| {
        eprintln!("aggiornamento a {version}: {why}");
        Ok(Found::Manual { version: version.clone(), page: rel.html_url.clone() })
    };
    let url = |name: &str| rel.assets.iter().find(|a| a.name == name).map(|a| a.browser_download_url.clone());
    let (Some(bin_url), Some(sum_url)) = (url(asset), url(&format!("{asset}.sha256"))) else {
        return manual("la Release non ha l'eseguibile per questo sistema".into());
    };
    let expected = String::from_utf8_lossy(&get_bytes(&agent, &sum_url)?)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_lowercase();
    let bin = get_bytes(&agent, &bin_url)?;
    if expected.len() != 64 || hex(&Sha256::digest(&bin)) != expected {
        return manual("il file scaricato non corrisponde (SHA-256)".into());
    }
    let tmp = std::env::temp_dir().join(format!("hstle-update-{version}{}", std::env::consts::EXE_SUFFIX));
    std::fs::write(&tmp, &bin).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755));
    }
    let r = self_replace::self_replace(&tmp);
    let _ = std::fs::remove_file(&tmp);
    match r {
        Ok(()) => Ok(Found::Installed(version)),
        // per esempio l'eseguibile sta in una cartella in cui non si può scrivere
        Err(e) => manual(format!("impossibile sostituire l'eseguibile: {e}")),
    }
}

/// Percorso dell'eseguibile, preso all'avvio: dopo la sostituzione il sistema indica il file
/// vecchio (su Linux "... (deleted)", su Windows spostato altrove), non quello nuovo.
static EXE: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Da chiamare all'avvio, prima di qualsiasi aggiornamento.
pub fn remember_exe() {
    if let Ok(p) = std::env::current_exe() {
        let _ = EXE.set(p);
    }
}

/// Riavvia Hstle (la versione appena installata) e chiude questa.
pub fn restart() {
    let Some(exe) = EXE.get() else { return };
    match std::process::Command::new(exe).args(std::env::args_os().skip(1)).spawn() {
        Ok(_) => {
            let _ = slint::quit_event_loop();
        }
        Err(e) => eprintln!("riavvio: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(parse("client-v0.1.3"), Some((0, 1, 3)));
        assert_eq!(parse("0.2.10"), Some((0, 2, 10)));
        assert_eq!(parse("client-v1.0.0-rc"), Some((1, 0, 0)));
        assert_eq!(parse("boh"), None);
        assert!(parse("client-v0.1.10") > parse("client-v0.1.9"));
    }

    #[test]
    fn sha_hex() {
        assert_eq!(hex(&Sha256::digest(b"abc"))[..16], *"ba7816bf8f01cfea");
    }
}
