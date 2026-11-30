//! Suoni di entrata e uscita dalla chiamata, generati al volo (niente file da caricare).

use crate::audio::RATE;

#[derive(Clone, Copy)]
pub enum Sound {
    /// Qualcuno entra nel canale (o ci entriamo noi).
    Join,
    /// Qualcuno esce dal canale (o ne usciamo noi).
    Leave,
}

/// Due note brevi con attacco morbido e coda che sfuma: salgono per l'entrata, scendono per l'uscita.
pub fn pcm(sound: Sound) -> Vec<f32> {
    let notes: [(f32, f32); 2] = match sound {
        Sound::Join => [(587.33, 0.085), (880.0, 0.13)],
        Sound::Leave => [(880.0, 0.085), (587.33, 0.13)],
    };
    let mut out = Vec::new();
    for (freq, secs) in notes {
        let n = (RATE as f32 * secs) as usize;
        for i in 0..n {
            let t = i as f32 / RATE as f32;
            let attack = (i as f32 / (RATE as f32 * 0.006)).min(1.0);
            let decay = (-t * 22.0).exp();
            // fondamentale più un'ottava leggera: suono "a campanella"
            let wave = (std::f32::consts::TAU * freq * t).sin() + 0.25 * (std::f32::consts::TAU * freq * 2.0 * t).sin();
            out.push(wave * attack * decay * 0.22);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sounds_are_short_and_safe() {
        for s in [Sound::Join, Sound::Leave] {
            let p = pcm(s);
            assert!(p.len() < RATE as usize / 4);
            assert!(p.iter().all(|x| x.abs() < 0.5));
        }
    }
}
