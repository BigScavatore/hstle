//! Microfono e altoparlanti (cpal), riduzione del rumore (RNNoise) e Opus.
//!
//! Tutto lavora a 48 kHz mono, come Opus nei browser. Se la scheda audio usa un'altra
//! frequenza si converte con un ricampionamento lineare: per la voce basta e avanza.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample, StreamConfig};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;

pub const RATE: u32 = 48_000;
/// L'audio dello schermo di una persona sta nel mixer con l'id + questo valore.
pub const SCREEN_AUDIO: i64 = 1 << 40;
/// 20 ms a 48 kHz: un pacchetto Opus.
pub const FRAME: usize = 960;
/// Buffer contro il jitter di rete: si parte da 60 ms e si adatta tra 40 e 200 ms.
const TARGET_START: usize = FRAME * 3;
const TARGET_MIN: usize = FRAME * 2;
const TARGET_MAX: usize = FRAME * 10;
/// Oltre questa soglia si butta il vecchio (solo in casi estremi: di norma basta l'accelerazione).
const MAX_BUFFER: usize = RATE as usize;
/// Se il buffer supera l'obiettivo di tanto, si salta un campione ogni tanti: recupera il
/// ritardo (orologi delle schede audio diversi, raffiche di pacchetti) senza buchi udibili.
const SKIP_EVERY: usize = 40;
/// Pezzi da 10 ms senza buchi dopo i quali il buffer prova a ridursi un po' (circa 8 s).
const STABLE_CHUNKS: u32 = 800;

/// Stato condiviso tra interfaccia, rete e thread audio.
pub struct Shared {
    pub muted: AtomicBool,
    pub deaf: AtomicBool,
    pub noise: AtomicBool,
    /// Livello del proprio microfono (f32 in bit), per l'indicatore "sta parlando".
    my_level: AtomicU32,
    pub mixer: Mutex<Mixer>,
    /// Richieste di fotogramma completo per la nostra webcam e il nostro schermo.
    pub key_cam: AtomicBool,
    pub key_screen: AtomicBool,
    /// Quante persone stanno guardando il nostro schermo.
    pub screen_watchers: AtomicU32,
}

impl Shared {
    pub fn new(noise: bool) -> Arc<Self> {
        Arc::new(Self {
            muted: AtomicBool::new(false),
            deaf: AtomicBool::new(false),
            noise: AtomicBool::new(noise),
            my_level: AtomicU32::new(0),
            mixer: Mutex::new(Mixer::default()),
            key_cam: AtomicBool::new(true),
            key_screen: AtomicBool::new(true),
            screen_watchers: AtomicU32::new(0),
        })
    }

    pub fn my_level(&self) -> f32 {
        f32::from_bits(self.my_level.load(Ordering::Relaxed))
    }

    pub fn mixer(&self) -> std::sync::MutexGuard<'_, Mixer> {
        self.mixer.lock().unwrap_or_else(|e| e.into_inner())
    }
}

struct PeerBuf {
    buf: VecDeque<f32>,
    buffering: bool,
    level: f32,
    /// Quanto audio tenere da parte prima di suonare (campioni).
    target: usize,
    /// Il buffer si è svuotato: se arriva subito altro audio era jitter, non una pausa.
    underrun_at: Option<std::time::Instant>,
    /// Pezzi suonati senza svuotarsi.
    stable: u32,
    /// Contatore per saltare un campione ogni SKIP_EVERY quando si è troppo indietro.
    skip_phase: usize,
}

impl PeerBuf {
    fn new() -> Self {
        Self {
            buf: VecDeque::new(),
            buffering: true,
            level: 0.0,
            target: TARGET_START,
            underrun_at: None,
            stable: 0,
            skip_phase: 0,
        }
    }

    /// Prossimo campione, o None se il buffer è vuoto.
    fn next_sample(&mut self) -> Option<f32> {
        if self.buf.len() > self.target + FRAME * 4 {
            self.skip_phase += 1;
            if self.skip_phase >= SKIP_EVERY {
                self.skip_phase = 0;
                self.buf.pop_front();
            }
        }
        self.buf.pop_front()
    }
}

/// Mescola le voci degli altri. Ognuno ha il suo buffer e il suo volume.
#[derive(Default)]
pub struct Mixer {
    peers: HashMap<i64, PeerBuf>,
    gains: HashMap<i64, f32>,
    /// Suoni dell'interfaccia (entrata e uscita dalla chiamata), sommati all'uscita.
    effects: VecDeque<f32>,
}

impl Mixer {
    /// Aggiunge un suono; se ne sta già suonando un altro, si sovrappongono.
    pub fn play_effect(&mut self, pcm: &[f32]) {
        for (i, s) in pcm.iter().enumerate() {
            match self.effects.get_mut(i) {
                Some(x) => *x += s,
                None => self.effects.push_back(*s),
            }
        }
    }

    fn effects_done(&self) -> bool {
        self.effects.is_empty()
    }

    pub fn push(&mut self, id: i64, pcm: &[f32]) {
        let p = self.peers.entry(id).or_insert_with(PeerBuf::new);
        // Svuotato da poco e l'audio riprende: la rete è più irregolare del previsto.
        if let Some(t) = p.underrun_at.take() {
            if t.elapsed() < std::time::Duration::from_millis(400) {
                p.target = (p.target + FRAME).min(TARGET_MAX);
            }
        }
        p.buf.extend(pcm);
        if p.buf.len() > MAX_BUFFER {
            let extra = p.buf.len() - p.target;
            p.buf.drain(..extra);
        }
        p.level = rms(pcm);
    }

    pub fn set_gain(&mut self, id: i64, gain: f32) {
        self.gains.insert(id, gain);
    }

    pub fn remove(&mut self, id: i64) {
        self.peers.remove(&id);
    }

    pub fn clear(&mut self) {
        self.peers.clear();
    }

    /// Livello attuale di ognuno (0 se non arriva audio).
    pub fn levels(&mut self) -> Vec<(i64, f32)> {
        self.peers
            .iter_mut()
            .map(|(id, p)| {
                let l = if p.buffering && p.buf.is_empty() { 0.0 } else { p.level };
                // decade se non arrivano pacchetti
                p.level *= 0.5;
                (*id, l)
            })
            .collect()
    }

    fn mix(&mut self, out: &mut [f32], deaf: bool) {
        out.fill(0.0);
        for (id, p) in self.peers.iter_mut() {
            if p.buffering {
                if p.buf.len() < p.target {
                    continue;
                }
                p.buffering = false;
            }
            let gain = self.gains.get(id).copied().unwrap_or(1.0);
            let mut emptied = false;
            for o in out.iter_mut() {
                match p.next_sample() {
                    Some(s) => *o += s * gain,
                    None => {
                        emptied = true;
                        break;
                    }
                }
            }
            if emptied {
                p.buffering = true;
                p.stable = 0;
                p.underrun_at = Some(std::time::Instant::now());
            } else {
                p.stable += 1;
                if p.stable >= STABLE_CHUNKS {
                    p.stable = 0;
                    p.target = (p.target - FRAME / 2).max(TARGET_MIN);
                }
            }
        }
        if deaf {
            out.fill(0.0);
        }
        for o in out.iter_mut() {
            match self.effects.pop_front() {
                Some(e) => *o += e,
                None => break,
            }
        }
        for o in out.iter_mut() {
            *o = o.clamp(-1.0, 1.0);
        }
    }
}

pub fn rms(pcm: &[f32]) -> f32 {
    if pcm.is_empty() {
        return 0.0;
    }
    (pcm.iter().map(|s| s * s).sum::<f32>() / pcm.len() as f32).sqrt()
}

/// Ricampionamento lineare a flusso continuo.
struct Resampler {
    step: f64,
    pos: f64,
    last: f32,
    same: bool,
}

impl Resampler {
    fn new(from: u32, to: u32) -> Self {
        Self {
            step: from as f64 / to as f64,
            pos: 0.0,
            last: 0.0,
            same: from == to,
        }
    }

    fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.same {
            out.extend_from_slice(input);
            return;
        }
        let n = input.len();
        if n == 0 {
            return;
        }
        // Sequenza virtuale: [ultimo campione precedente] + input.
        while self.pos < n as f64 {
            let i = self.pos.floor() as usize;
            let frac = (self.pos - i as f64) as f32;
            let a = if i == 0 { self.last } else { input[i - 1] };
            let b = input[i];
            out.push(a + (b - a) * frac);
            self.pos += self.step;
        }
        self.pos -= n as f64;
        self.last = input[n - 1];
    }
}

// ---------- dispositivi ----------

fn device_name(d: &cpal::Device) -> String {
    d.description()
        .map(|desc| desc.name().to_string())
        .unwrap_or_else(|_| "?".into())
}

pub fn list_inputs() -> Vec<String> {
    let host = cpal::default_host();
    host.input_devices()
        .map(|it| it.map(|d| device_name(&d)).collect())
        .unwrap_or_default()
}

pub fn list_outputs() -> Vec<String> {
    let host = cpal::default_host();
    host.output_devices()
        .map(|it| it.map(|d| device_name(&d)).collect())
        .unwrap_or_default()
}

fn find_input(pref: &str) -> Option<cpal::Device> {
    let host = cpal::default_host();
    if !pref.is_empty() {
        if let Ok(mut it) = host.input_devices() {
            if let Some(d) = it.find(|d| device_name(d) == pref) {
                return Some(d);
            }
        }
    }
    host.default_input_device()
}

fn find_output(pref: &str) -> Option<cpal::Device> {
    let host = cpal::default_host();
    if !pref.is_empty() {
        if let Ok(mut it) = host.output_devices() {
            if let Some(d) = it.find(|d| device_name(d) == pref) {
                return Some(d);
            }
        }
    }
    host.default_output_device()
}

/// Sceglie una configurazione: se possibile 48 kHz (niente ricampionamento) e float.
fn pick_config(
    configs: Vec<cpal::SupportedStreamConfigRange>,
    default: Option<cpal::SupportedStreamConfig>,
) -> Option<(StreamConfig, SampleFormat)> {
    let rank = |f: SampleFormat| match f {
        SampleFormat::F32 => 0,
        SampleFormat::I16 => 1,
        SampleFormat::I32 => 2,
        SampleFormat::U16 => 3,
        _ => 9,
    };
    let mut best: Option<(i32, cpal::SupportedStreamConfig)> = None;
    for c in configs {
        let r = rank(c.sample_format());
        if r == 9 || c.min_sample_rate() > RATE || c.max_sample_rate() < RATE {
            continue;
        }
        let score = r * 10 + (c.channels() as i32).min(8);
        if best.as_ref().is_none_or(|(s, _)| score < *s) {
            best = Some((score, c.with_sample_rate(RATE)));
        }
    }
    let chosen = best.map(|(_, c)| c).or(default)?;
    if rank(chosen.sample_format()) == 9 {
        return None;
    }
    let fmt = chosen.sample_format();
    Some((chosen.config(), fmt))
}

// ---------- motore audio ----------

pub struct Audio {
    stop: mpsc::Sender<()>,
    thread: Option<JoinHandle<()>>,
    pub has_mic: bool,
}

impl Drop for Audio {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Avvia microfono e altoparlanti. I pacchetti Opus del microfono escono da `packets`.
/// Senza microfono si entra comunque, solo in ascolto.
pub fn start(
    shared: Arc<Shared>,
    input_pref: String,
    output_pref: String,
    packets: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
) -> Result<Audio, String> {
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<bool, String>>();
    // Gli stream di cpal non sempre si possono spostare tra thread: nascono e muoiono qui.
    let thread = std::thread::Builder::new()
        .name("hstle-audio".into())
        .spawn(move || {
            let out = match build_output(&shared, &output_pref) {
                Ok(s) => s,
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            let input = build_input(&shared, &input_pref, packets);
            let has_mic = input.is_ok();
            if let Err(e) = &input {
                eprintln!("microfono: {e}");
            }
            let _ = ready_tx.send(Ok(has_mic));
            let _ = stop_rx.recv();
            drop(input);
            drop(out);
        })
        .map_err(|e| e.to_string())?;
    match ready_rx.recv() {
        Ok(Ok(has_mic)) => Ok(Audio {
            stop: stop_tx,
            thread: Some(thread),
            has_mic,
        }),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => Err("il thread audio si è chiuso".into()),
    }
}

/// Suona `pcm` (48 kHz mono) aprendo l'uscita solo per il tempo necessario:
/// serve quando non si è in chiamata (per esempio il suono di uscita).
pub fn play_standalone(pcm: Vec<f32>, output_pref: String) {
    let _ = std::thread::Builder::new().name("hstle-sound".into()).spawn(move || {
        let shared = Shared::new(false);
        shared.mixer().play_effect(&pcm);
        let Ok(stream) = build_output(&shared, &output_pref) else { return };
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !shared.mixer().effects_done() && std::time::Instant::now() < limit {
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        // lascia uscire quello che è già nel buffer della scheda audio
        std::thread::sleep(std::time::Duration::from_millis(150));
        drop(stream);
    });
}

fn build_output(shared: &Arc<Shared>, pref: &str) -> Result<cpal::Stream, String> {
    let dev = find_output(pref).ok_or("nessuna uscita audio")?;
    let configs = dev
        .supported_output_configs()
        .map(|c| c.collect())
        .unwrap_or_default();
    let (config, fmt) = pick_config(configs, dev.default_output_config().ok())
        .ok_or("formato dell'uscita audio non supportato")?;
    let stream = match fmt {
        SampleFormat::F32 => output_stream::<f32>(&dev, config, shared.clone()),
        SampleFormat::I16 => output_stream::<i16>(&dev, config, shared.clone()),
        SampleFormat::I32 => output_stream::<i32>(&dev, config, shared.clone()),
        SampleFormat::U16 => output_stream::<u16>(&dev, config, shared.clone()),
        _ => return Err("formato dell'uscita audio non supportato".into()),
    }?;
    stream.play().map_err(|e| e.to_string())?;
    Ok(stream)
}

fn output_stream<T>(
    dev: &cpal::Device,
    config: StreamConfig,
    shared: Arc<Shared>,
) -> Result<cpal::Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = config.channels as usize;
    let mut rs = Resampler::new(RATE, config.sample_rate);
    let mut ready: VecDeque<f32> = VecDeque::new();
    let mut chunk = vec![0f32; FRAME / 2];
    let mut tmp = Vec::new();
    dev.build_output_stream(
        config,
        move |data: &mut [T], _| {
            let frames = data.len() / channels;
            while ready.len() < frames {
                {
                    let deaf = shared.deaf.load(Ordering::Relaxed);
                    shared.mixer().mix(&mut chunk, deaf);
                }
                tmp.clear();
                rs.process(&chunk, &mut tmp);
                ready.extend(tmp.iter());
            }
            for frame in data.chunks_mut(channels) {
                let s = ready.pop_front().unwrap_or(0.0);
                for c in frame.iter_mut() {
                    *c = T::from_sample(s);
                }
            }
        },
        |e| eprintln!("uscita audio: {e}"),
        None,
    )
    .map_err(|e| e.to_string())
}

fn build_input(
    shared: &Arc<Shared>,
    pref: &str,
    packets: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
) -> Result<cpal::Stream, String> {
    let dev = find_input(pref).ok_or("nessun microfono")?;
    let configs = dev
        .supported_input_configs()
        .map(|c| c.collect())
        .unwrap_or_default();
    let (config, fmt) = pick_config(configs, dev.default_input_config().ok())
        .ok_or("formato del microfono non supportato")?;
    // Il callback del microfono deve essere velocissimo: passa i campioni a un altro thread
    // che fa ricampionamento, riduzione del rumore e Opus.
    let (tx, rx) = mpsc::sync_channel::<Vec<f32>>(64);
    let rate = config.sample_rate;
    let sh = shared.clone();
    std::thread::Builder::new()
        .name("hstle-encoder".into())
        .spawn(move || encoder_loop(rx, rate, sh, packets))
        .map_err(|e| e.to_string())?;
    let stream = match fmt {
        SampleFormat::F32 => input_stream::<f32>(&dev, config, tx),
        SampleFormat::I16 => input_stream::<i16>(&dev, config, tx),
        SampleFormat::I32 => input_stream::<i32>(&dev, config, tx),
        SampleFormat::U16 => input_stream::<u16>(&dev, config, tx),
        _ => return Err("formato del microfono non supportato".into()),
    }?;
    stream.play().map_err(|e| e.to_string())?;
    Ok(stream)
}

fn input_stream<T>(
    dev: &cpal::Device,
    config: StreamConfig,
    tx: mpsc::SyncSender<Vec<f32>>,
) -> Result<cpal::Stream, String>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = config.channels as usize;
    dev.build_input_stream(
        config,
        move |data: &[T], _| {
            let mono: Vec<f32> = data
                .chunks(channels)
                .map(|f| f.iter().map(|s| f32::from_sample(*s)).sum::<f32>() / channels as f32)
                .collect();
            let _ = tx.try_send(mono);
        },
        |e| eprintln!("microfono: {e}"),
        None,
    )
    .map_err(|e| e.to_string())
}

fn encoder_loop(
    rx: mpsc::Receiver<Vec<f32>>,
    rate: u32,
    shared: Arc<Shared>,
    packets: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
) {
    let Ok(mut enc) = opus::Encoder::new(RATE, opus::Channels::Mono, opus::Application::Voip) else {
        eprintln!("impossibile creare l'encoder Opus");
        return;
    };
    let _ = enc.set_bitrate(opus::Bitrate::Bits(48_000));
    let _ = enc.set_inband_fec(true);
    let _ = enc.set_packet_loss_perc(5);
    let mut denoise = nnnoiseless::DenoiseState::new();
    let mut rs = Resampler::new(rate, RATE);
    let mut acc: Vec<f32> = Vec::with_capacity(FRAME * 4);
    let mut frame = [0f32; FRAME];
    let mut clean = [0f32; FRAME];
    let mut scaled = [0f32; nnnoiseless::FRAME_SIZE];
    let mut out = [0u8; 1500];
    while let Ok(chunk) = rx.recv() {
        rs.process(&chunk, &mut acc);
        while acc.len() >= FRAME {
            frame.copy_from_slice(&acc[..FRAME]);
            acc.drain(..FRAME);
            let pcm: &[f32] = if shared.noise.load(Ordering::Relaxed) {
                // RNNoise lavora su blocchi da 480 campioni nella scala di un i16.
                for half in 0..2 {
                    let r = half * nnnoiseless::FRAME_SIZE..(half + 1) * nnnoiseless::FRAME_SIZE;
                    for (d, s) in scaled.iter_mut().zip(&frame[r.clone()]) {
                        *d = s * 32767.0;
                    }
                    denoise.process_frame(&mut clean[r.clone()], &scaled);
                    for s in clean[r].iter_mut() {
                        *s /= 32767.0;
                    }
                }
                &clean
            } else {
                &frame
            };
            let silent = shared.muted.load(Ordering::Relaxed) || shared.deaf.load(Ordering::Relaxed);
            let level = if silent { 0.0 } else { rms(pcm) };
            shared.my_level.store(level.to_bits(), Ordering::Relaxed);
            if silent {
                continue;
            }
            if let Ok(n) = enc.encode_float(pcm, &mut out) {
                if packets.send(out[..n].to_vec()).is_err() {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Simula 10 s: pacchetti da 20 ms che arrivano a raffiche irregolari, mixer che chiede 10 ms.
    fn run(jitter_ms: u64, drift: f64) -> (usize, usize) {
        let mut m = Mixer::default();
        let tone = vec![0.5f32; FRAME];
        let mut out = vec![0f32; FRAME / 2];
        let (mut silent_chunks, mut t_send) = (0usize, 0f64);
        let mut rng = 7u64;
        for step in 0..1000u64 {
            let now = step as f64 * 10.0; // ms
            // il mittente produce ogni 20 ms * drift, il pacchetto arriva con un ritardo casuale
            while t_send <= now {
                rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let late = (rng >> 33) % (jitter_ms + 1);
                if (t_send + late as f64) <= now + 10.0 {
                    m.push(1, &tone);
                    t_send += 20.0 * drift;
                } else {
                    break;
                }
            }
            m.mix(&mut out, false);
            if step > 50 && out[0] == 0.0 {
                silent_chunks += 1;
            }
        }
        (silent_chunks, m.peers[&1].buf.len())
    }

    #[test]
    fn mixer_rides_out_jitter_and_drift() {
        let (silent, _) = run(30, 1.0);
        assert!(silent < 20, "troppi buchi con 30 ms di jitter: {silent}");
        // mittente un po' più veloce: il buffer non deve crescere senza limite
        let (_, left) = run(10, 0.99);
        assert!(left < FRAME * 12, "il ritardo cresce: {left} campioni");
    }

    #[test]
    #[ignore = "serve una scheda audio"]
    fn standalone_sound() {
        super::play_standalone(crate::sounds::pcm(crate::sounds::Sound::Leave), String::new());
        std::thread::sleep(std::time::Duration::from_millis(1500));
    }
}
