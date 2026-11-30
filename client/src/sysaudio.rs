//! Audio del computer per la condivisione dello schermo ("condividi audio").
//!
//! - **Windows**: cattura WASAPI "process loopback" di tutto l'audio del sistema *tranne*
//!   quello di Hstle, così chi guarda sente il gioco o il video ma non le voci della chiamata.
//! - **Linux**: il "monitor" dell'uscita predefinita (PulseAudio o PipeWire, con `parec`).
//!   Qui il sistema non permette di escludere Hstle: le voci della chiamata finiscono nella
//!   condivisione, quindi è spento di default.
//! - **macOS**: non ancora.
//!
//! L'audio diventa Opus a 48 kHz mono, 20 ms a pacchetto, e parte solo se qualcuno guarda.

use crate::audio::{Shared, FRAME, RATE};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use tokio::sync::mpsc::UnboundedSender;

/// Su questo sistema si può condividere l'audio del computer?
pub fn supported() -> bool {
    cfg!(any(windows, target_os = "linux"))
}

/// L'audio catturato esclude le voci della chiamata?
pub fn excludes_call() -> bool {
    cfg!(windows)
}

/// Cattura in corso; si ferma quando viene lasciata cadere.
pub struct SysAudio {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for SysAudio {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Avvia la cattura. Risponde quando è partita (o non è potuta partire).
pub fn start(shared: Arc<Shared>, out: UnboundedSender<Vec<u8>>) -> Result<SysAudio, String> {
    let stop = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let st = stop.clone();
    let thread = std::thread::Builder::new()
        .name("hstle-sysaudio".into())
        .spawn(move || {
            let mut enc = Encoder::new(shared, out);
            let r = capture(&st, &ready_tx, &mut |pcm| enc.push(pcm));
            if let Err(e) = r {
                // se era già partita, l'errore arriva tardi: lo si scrive e basta
                if ready_tx.send(Err(e.clone())).is_err() {
                    eprintln!("audio del computer: {e}");
                }
            }
        })
        .map_err(|e| e.to_string())?;
    match ready_rx.recv_timeout(std::time::Duration::from_secs(5)) {
        Ok(Ok(())) => Ok(SysAudio { stop, thread: Some(thread) }),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => {
            stop.store(true, Ordering::Relaxed);
            Err("l'audio del computer non risponde".into())
        }
    }
}

/// Opus "music" per l'audio del computer: qualità più alta della voce.
struct Encoder {
    enc: Option<opus::Encoder>,
    acc: Vec<f32>,
    shared: Arc<Shared>,
    out: UnboundedSender<Vec<u8>>,
    buf: Vec<u8>,
}

impl Encoder {
    fn new(shared: Arc<Shared>, out: UnboundedSender<Vec<u8>>) -> Self {
        let enc = opus::Encoder::new(RATE, opus::Channels::Mono, opus::Application::Audio)
            .ok()
            .map(|mut e| {
                let _ = e.set_bitrate(opus::Bitrate::Bits(96_000));
                e
            });
        Self {
            enc,
            acc: Vec::with_capacity(FRAME * 4),
            shared,
            out,
            buf: vec![0u8; 1500],
        }
    }

    fn push(&mut self, pcm: &[f32]) {
        // nessuno guarda: niente codifica
        if self.shared.screen_watchers.load(Ordering::Relaxed) == 0 {
            self.acc.clear();
            return;
        }
        let Some(enc) = self.enc.as_mut() else { return };
        self.acc.extend_from_slice(pcm);
        let mut start = 0;
        while self.acc.len() - start >= FRAME {
            if let Ok(n) = enc.encode_float(&self.acc[start..start + FRAME], &mut self.buf) {
                let _ = self.out.send(self.buf[..n].to_vec());
            }
            start += FRAME;
        }
        self.acc.drain(..start);
    }
}

// ---------------------------------------------------------------- Windows

#[cfg(windows)]
fn capture(
    stop: &AtomicBool,
    ready: &std::sync::mpsc::Sender<Result<(), String>>,
    push: &mut dyn FnMut(&[f32]),
) -> Result<(), String> {
    use std::collections::VecDeque;
    use wasapi::{AudioClient, Direction, SampleType, StreamMode, WaveFormat};

    let _ = wasapi::initialize_mta();
    let fmt = WaveFormat::new(32, 32, SampleType::Float, RATE as usize, 2, None);
    // Tutto il sistema tranne Hstle (e i processi figli): niente voci della chiamata.
    let mut client = AudioClient::new_application_loopback_client(std::process::id(), false)
        .map_err(|e| format!("cattura dell'audio non disponibile (serve Windows 10 2004 o più recente): {e}"))?;
    client
        .initialize_client(
            &fmt,
            Direction::Capture,
            StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 0 },
            None,
        )
        .map_err(|e| format!("audio del computer: {e}"))?;
    let event = client.set_get_eventhandle().map_err(|e| e.to_string())?;
    let cap = client.get_audiocaptureclient().map_err(|e| e.to_string())?;
    client.start_stream().map_err(|e| e.to_string())?;
    let _ = ready.send(Ok(()));
    let mut raw: VecDeque<u8> = VecDeque::new();
    let mut mono: Vec<f32> = Vec::with_capacity(FRAME * 2);
    while !stop.load(Ordering::Relaxed) {
        // Se nessun programma suona non arrivano eventi: si ricontrolla lo stop ogni 100 ms.
        if event.wait_for_event(100).is_err() {
            continue;
        }
        loop {
            match cap.get_next_packet_size() {
                Ok(Some(n)) if n > 0 => {}
                _ => break,
            }
            if cap.read_from_device_to_deque(&mut raw).is_err() {
                break;
            }
        }
        // 8 byte a campione stereo (due f32): si fa la media dei due canali.
        mono.clear();
        while raw.len() >= 8 {
            let mut b = [0u8; 8];
            for x in b.iter_mut() {
                *x = raw.pop_front().unwrap_or(0);
            }
            let l = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            let r = f32::from_le_bytes([b[4], b[5], b[6], b[7]]);
            mono.push((l + r) * 0.5);
        }
        if !mono.is_empty() {
            push(&mono);
        }
    }
    let _ = client.stop_stream();
    Ok(())
}

// ---------------------------------------------------------------- Linux

#[cfg(target_os = "linux")]
fn capture(
    stop: &AtomicBool,
    ready: &std::sync::mpsc::Sender<Result<(), String>>,
    push: &mut dyn FnMut(&[f32]),
) -> Result<(), String> {
    use std::io::Read;
    use std::process::{Command, Stdio};

    let mut child = Command::new("parec")
        .args([
            "--device=@DEFAULT_MONITOR@",
            "--raw",
            "--format=float32le",
            "--rate=48000",
            "--channels=1",
            "--latency-msec=20",
            "--client-name=Hstle (audio condiviso)",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "per l'audio del computer serve parec (pacchetto pulseaudio-utils)".to_string())?;
    let mut out = child.stdout.take().ok_or("parec non risponde")?;
    let _ = ready.send(Ok(()));
    // Il monitor manda audio di continuo (anche silenzio): la lettura non resta ferma a lungo.
    let mut buf = vec![0u8; 960 * 4];
    let mut pcm: Vec<f32> = Vec::with_capacity(960);
    let mut rest: Vec<u8> = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        let n = match out.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        rest.extend_from_slice(&buf[..n]);
        let whole = rest.len() / 4 * 4;
        pcm.clear();
        pcm.extend(rest[..whole].chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])));
        rest.drain(..whole);
        push(&pcm);
    }
    let _ = child.kill();
    let _ = child.wait();
    Ok(())
}

#[cfg(not(any(windows, target_os = "linux")))]
fn capture(
    _stop: &AtomicBool,
    _ready: &std::sync::mpsc::Sender<Result<(), String>>,
    _push: &mut dyn FnMut(&[f32]),
) -> Result<(), String> {
    Err("su questo sistema l'audio del computer non si può ancora condividere".into())
}
