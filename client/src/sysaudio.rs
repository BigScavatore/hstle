//! Audio del computer per la condivisione dello schermo ("condividi audio").
//!
//! - **Windows**: cattura WASAPI "process loopback" di tutto l'audio del sistema *tranne*
//!   quello di Hstle, così chi guarda sente il gioco o il video ma non le voci della chiamata.
//! - **Linux con PipeWire**: un'uscita virtuale a cui si collega l'audio di ogni programma
//!   tranne Hstle (come su Windows). Senza PipeWire (solo PulseAudio) si registra il monitor
//!   delle casse, voci della chiamata comprese, ed è spento di default.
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

/// L'audio catturato esclude le voci della chiamata? (Windows sì; Linux se c'è PipeWire.)
pub fn excludes_call() -> bool {
    #[cfg(target_os = "linux")]
    {
        static PW: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *PW.get_or_init(pw::available)
    }
    #[cfg(not(target_os = "linux"))]
    {
        cfg!(windows)
    }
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

/// Con PipeWire (quasi tutte le distribuzioni recenti) si può fare come su Windows: si crea
/// un'uscita virtuale "Hstle (audio condiviso)" e ci si collega l'audio di ogni programma
/// tranne Hstle, *in più* alle casse (chi condivide continua a sentire tutto). Si registra
/// quell'uscita. Senza PipeWire si ripiega sul monitor delle casse, voci comprese.
#[cfg(target_os = "linux")]
mod pw {
    use serde_json::Value;
    use std::collections::{HashMap, HashSet};
    use std::process::{Command, Stdio};

    pub const SINK: &str = "hstle-share";

    pub struct Share {
        module: String,
    }

    fn run(cmd: &str, args: &[&str]) -> Option<String> {
        let out = Command::new(cmd).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// PipeWire con pactl, pw-link e pw-dump.
    pub fn available() -> bool {
        run("pactl", &["info"]).is_some_and(|i| i.contains("PipeWire"))
            && run("pw-link", &["--version"]).is_some()
            && run("pw-dump", &["--version"]).is_some()
    }

    impl Share {
        /// Crea l'uscita virtuale. Fallisce se non c'è PipeWire (o mancano pw-link / pactl).
        pub fn start() -> Result<Share, String> {
            if !available() {
                return Err("serve PipeWire con pactl, pw-link e pw-dump".into());
            }
            // un'uscita rimasta da una sessione chiusa male
            if let Some(list) = run("pactl", &["list", "short", "modules"]) {
                for line in list.lines().filter(|l| l.contains(&format!("sink_name={SINK}"))) {
                    if let Some(id) = line.split_whitespace().next() {
                        let _ = run("pactl", &["unload-module", id]);
                    }
                }
            }
            let module = run(
                "pactl",
                &[
                    "load-module",
                    "module-null-sink",
                    &format!("sink_name={SINK}"),
                    "sink_properties=device.description=\"Hstle (audio condiviso)\"",
                ],
            )
            .ok_or("impossibile creare l'uscita virtuale")?
            .trim()
            .to_string();
            let share = Share { module };
            share.relink();
            Ok(share)
        }

        /// Collega all'uscita virtuale i programmi che suonano (quelli nuovi compresi).
        pub fn relink(&self) {
            let Some(dump) = run("pw-dump", &[]) else { return };
            for (out, inp) in missing_links(&dump, std::process::id()) {
                let _ = run("pw-link", &[&out.to_string(), &inp.to_string()]);
            }
        }
    }

    impl Drop for Share {
        fn drop(&mut self) {
            let _ = run("pactl", &["unload-module", &self.module]);
        }
    }

    fn num(v: Option<&Value>) -> Option<u64> {
        match v? {
            Value::Number(n) => n.as_u64(),
            Value::String(s) => s.parse().ok(),
            _ => None,
        }
    }

    /// Dall'elenco degli oggetti di PipeWire: i collegamenti (porta d'uscita, porta d'ingresso)
    /// che mancano tra i programmi che suonano (tranne `own_pid`) e l'uscita virtuale.
    pub fn missing_links(dump: &str, own_pid: u32) -> Vec<(u64, u64)> {
        let Ok(Value::Array(objs)) = serde_json::from_str::<Value>(dump) else { return Vec::new() };
        // Il processo di uno stream sta sul nodo (client Pulse) o sul suo client (ALSA, PipeWire).
        let pid_of = |props: &Value| num(props.get("application.process.id")).or_else(|| num(props.get("pipewire.sec.pid")));
        let mut client_pid: HashMap<u64, u64> = HashMap::new();
        for o in objs.iter().filter(|o| o["type"] == "PipeWire:Interface:Client") {
            if let (Some(id), Some(pid)) = (num(o.get("id")), pid_of(&o["info"]["props"])) {
                client_pid.insert(id, pid);
            }
        }
        let mut sink = None;
        let mut sources: HashSet<u64> = HashSet::new();
        for o in &objs {
            if o["type"] != "PipeWire:Interface:Node" {
                continue;
            }
            let props = &o["info"]["props"];
            let id = num(o.get("id"));
            if props["node.name"] == SINK {
                sink = id;
            } else if props["media.class"] == "Stream/Output/Audio" {
                let pid = pid_of(props).or_else(|| num(props.get("client.id")).and_then(|c| client_pid.get(&c).copied()));
                if pid != Some(own_pid as u64) {
                    sources.extend(id);
                }
            }
        }
        let Some(sink) = sink else { return Vec::new() };
        // porte d'ingresso dell'uscita virtuale per canale, e porte d'uscita dei programmi
        let mut sink_ports: HashMap<String, u64> = HashMap::new();
        let mut out_ports: Vec<(u64, String)> = Vec::new();
        let mut links: HashSet<(u64, u64)> = HashSet::new();
        for o in &objs {
            let info = &o["info"];
            match o["type"].as_str() {
                Some("PipeWire:Interface:Port") => {
                    let props = &info["props"];
                    let (Some(id), Some(node)) = (num(o.get("id")), num(props.get("node.id"))) else { continue };
                    let ch = props["audio.channel"].as_str().unwrap_or("MONO").to_string();
                    let dir = info["direction"].as_str().unwrap_or("");
                    if node == sink && dir == "input" {
                        sink_ports.insert(ch, id);
                    } else if sources.contains(&node) && dir == "output" && props["port.monitor"] != true {
                        out_ports.push((id, ch));
                    }
                }
                Some("PipeWire:Interface:Link") => {
                    if let (Some(a), Some(b)) = (num(info.get("output-port-id")), num(info.get("input-port-id"))) {
                        links.insert((a, b));
                    }
                }
                _ => {}
            }
        }
        let mut want = Vec::new();
        for (port, ch) in out_ports {
            let targets: Vec<u64> = match sink_ports.get(&ch) {
                Some(p) => vec![*p],
                // mono (o canali strani): a sinistra e a destra
                None => ["FL", "FR"].iter().filter_map(|c| sink_ports.get(*c).copied()).collect(),
            };
            for t in targets {
                if !links.contains(&(port, t)) {
                    want.push((port, t));
                }
            }
        }
        want
    }
}

#[cfg(target_os = "linux")]
fn capture(
    stop: &AtomicBool,
    ready: &std::sync::mpsc::Sender<Result<(), String>>,
    push: &mut dyn FnMut(&[f32]),
) -> Result<(), String> {
    use std::io::Read;
    use std::process::{Command, Stdio};

    let share = match pw::Share::start() {
        Ok(s) => Some(s),
        Err(e) => {
            eprintln!("audio del computer senza esclusioni: {e}");
            None
        }
    };
    let device = match &share {
        Some(_) => format!("--device={}.monitor", pw::SINK),
        None => "--device=@DEFAULT_MONITOR@".to_string(),
    };
    let mut child = Command::new("parec")
        .args([
            device.as_str(),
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
    // I programmi che iniziano a suonare dopo vanno collegati: si ricontrolla ogni secondo,
    // su un thread a parte (pw-dump ci mette qualche millisecondo).
    let relinker = share.map(|share| {
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let f = flag.clone();
        let t = std::thread::spawn(move || {
            while !f.load(Ordering::Relaxed) {
                for _ in 0..10 {
                    if f.load(Ordering::Relaxed) {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                share.relink();
            }
            drop(share);
        });
        (flag, t)
    });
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
    if let Some((flag, t)) = relinker {
        flag.store(true, Ordering::Relaxed);
        let _ = t.join();
    }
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

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    /// Serve PipeWire acceso: `cargo test pipewire_excludes_own_audio -- --ignored`.
    #[test]
    #[ignore = "serve PipeWire"]
    fn pipewire_excludes_own_audio() {
        let stop = Arc::new(AtomicBool::new(false));
        let levels: Arc<Mutex<Vec<(Instant, f32)>>> = Default::default();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (st, lv) = (stop.clone(), levels.clone());
        let t = std::thread::spawn(move || {
            let mut push = |pcm: &[f32]| lv.lock().unwrap().push((Instant::now(), crate::audio::rms(pcm)));
            capture(&st, &ready_tx, &mut push).unwrap();
        });
        ready_rx.recv().unwrap().unwrap();
        std::thread::sleep(Duration::from_millis(500));
        // 1) suona Hstle stesso: non deve finire nella condivisione
        let tone: Vec<f32> = (0..RATE as usize * 2).map(|i| (i as f32 * 0.06).sin() * 0.5).collect();
        let t_own = Instant::now();
        crate::audio::play_standalone(tone, String::new());
        std::thread::sleep(Duration::from_millis(2300));
        // 2) suona un altro programma: deve esserci
        let t_other = Instant::now();
        let mut other = std::process::Command::new("ffmpeg")
            .args(["-loglevel", "quiet", "-re", "-f", "lavfi", "-i", "sine=frequency=440:duration=3", "-f", "pulse", "default"])
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(3000));
        let _ = other.wait();
        stop.store(true, Ordering::Relaxed);
        t.join().unwrap();
        let lv = levels.lock().unwrap();
        let max_in = |a: Instant, b: Instant| lv.iter().filter(|(t, _)| *t > a && *t < b).map(|(_, l)| *l).fold(0f32, f32::max);
        let own = max_in(t_own + Duration::from_millis(300), t_own + Duration::from_millis(1800));
        let other = max_in(t_other + Duration::from_millis(1500), t_other + Duration::from_millis(2800));
        eprintln!("livello con l'audio di Hstle: {own:.3}, con un altro programma: {other:.3}");
        assert!(own < 0.01, "l'audio di Hstle è finito nella condivisione");
        assert!(other > 0.05, "l'audio degli altri programmi non arriva");
    }
}
