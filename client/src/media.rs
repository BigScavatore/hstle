//! Video in uscita: webcam e condivisione dello schermo.
//!
//! Un thread cattura (nokhwa per la webcam, xcap per schermi e finestre), riduce
//! l'immagine se serve, la codifica in H.264 con openh264 e manda i pacchetti al
//! motore WebRTC. Ogni tanto manda anche una copia piccola all'interfaccia, per
//! l'anteprima.

use crate::audio::Shared;
use crate::video::FrameSink;
use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, RateControlMode, UsageType};
use openh264::formats::{RgbaSliceU8, YUVBuffer};
use openh264::OpenH264API;
use slint::{Rgb8Pixel, SharedPixelBuffer};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;

/// Un fotogramma codificato da mandare agli altri.
pub struct VideoOut {
    pub screen: bool,
    /// Tempo RTP a 90 kHz.
    pub ts: u64,
    pub data: Vec<u8>,
}

/// Cosa condividere.
#[derive(Clone, Debug)]
pub enum Target {
    Monitor(u32),
    Window(u32),
}

/// Una sorgente condivisibile, per l'elenco di scelta.
pub struct SourceInfo {
    pub target: Target,
    pub name: String,
}

/// Schermi e finestre che si possono condividere.
pub fn list_sources() -> Vec<SourceInfo> {
    let mut out = Vec::new();
    if let Ok(monitors) = xcap::Monitor::all() {
        for (i, m) in monitors.iter().enumerate() {
            let Ok(id) = m.id() else { continue };
            let size = format!("{}×{}", m.width().unwrap_or(0), m.height().unwrap_or(0));
            let primary = if m.is_primary().unwrap_or(false) { ", principale" } else { "" };
            out.push(SourceInfo {
                target: Target::Monitor(id),
                name: format!("Schermo {} ({size}{primary})", i + 1),
            });
        }
    }
    if let Ok(windows) = xcap::Window::all() {
        for w in windows {
            if w.is_minimized().unwrap_or(false) || w.width().unwrap_or(0) < 120 || w.height().unwrap_or(0) < 80 {
                continue;
            }
            let title = w.title().unwrap_or_default();
            let app = w.app_name().unwrap_or_default();
            if title.trim().is_empty() || title == "Hstle" {
                continue;
            }
            let Ok(id) = w.id() else { continue };
            let name = if app.is_empty() { title } else { format!("{title} — {app}") };
            out.push(SourceInfo {
                target: Target::Window(id),
                name,
            });
        }
    }
    out
}

/// Una cattura in corso. Si ferma quando viene lasciata cadere.
pub struct Capture {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Ctx {
    screen: bool,
    me: i64,
    out: UnboundedSender<VideoOut>,
    shared: Arc<Shared>,
    preview: FrameSink,
    stop: Arc<AtomicBool>,
}

/// Avvia la webcam. Risponde solo quando la camera è aperta (o non si apre).
pub fn start_camera(
    me: i64,
    shared: Arc<Shared>,
    out: UnboundedSender<VideoOut>,
    preview: FrameSink,
) -> Result<Capture, String> {
    let stop = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let ctx = Ctx {
        screen: false,
        me,
        out,
        shared,
        preview,
        stop: stop.clone(),
    };
    let thread = std::thread::Builder::new()
        .name("hstle-camera".into())
        .spawn(move || camera_loop(ctx, ready_tx))
        .map_err(|e| e.to_string())?;
    match ready_rx.recv_timeout(Duration::from_secs(15)) {
        Ok(Ok(())) => Ok(Capture { stop, thread: Some(thread) }),
        Ok(Err(e)) => Err(e),
        Err(_) => {
            stop.store(true, Ordering::Relaxed);
            Err("la webcam non risponde".into())
        }
    }
}

/// Qualità della condivisione schermo: si sceglie prima di condividere.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShareMode {
    /// Giochi e video: 720p fino a 60 fotogrammi al secondo.
    Fluid,
    /// Un po' di tutto: 1080p a 30 fotogrammi al secondo.
    Balanced,
    /// Testo e programmi: fino a 1440p, 15 fotogrammi al secondo.
    Sharp,
}

struct ModeParams {
    max_w: u32,
    max_h: u32,
    fps: u32,
    /// Banda massima per ogni persona che guarda.
    max_bps: u32,
    usage: UsageType,
}

impl ShareMode {
    pub fn from_index(i: i32) -> Self {
        match i {
            0 => Self::Fluid,
            2 => Self::Sharp,
            _ => Self::Balanced,
        }
    }

    pub fn index(self) -> i32 {
        match self {
            Self::Fluid => 0,
            Self::Balanced => 1,
            Self::Sharp => 2,
        }
    }

    fn params(self) -> ModeParams {
        match self {
            Self::Fluid => ModeParams { max_w: 1280, max_h: 720, fps: 60, max_bps: 6_000_000, usage: UsageType::CameraVideoRealTime },
            Self::Balanced => ModeParams { max_w: 1920, max_h: 1080, fps: 30, max_bps: 6_000_000, usage: UsageType::CameraVideoRealTime },
            Self::Sharp => ModeParams { max_w: 2560, max_h: 1440, fps: 15, max_bps: 6_000_000, usage: UsageType::ScreenContentRealTime },
        }
    }
}

/// Banda totale per lo schermo, divisa tra chi guarda (ognuno riceve una sua copia).
const SCREEN_BUDGET: u32 = 14_000_000;
const SCREEN_MIN: u32 = 1_500_000;

/// Avvia la condivisione di uno schermo o di una finestra.
pub fn start_screen(
    me: i64,
    target: Target,
    mode: ShareMode,
    shared: Arc<Shared>,
    out: UnboundedSender<VideoOut>,
    preview: FrameSink,
) -> Result<Capture, String> {
    // Prima prova: se la cattura non funziona lo diciamo subito. Non su Wayland: lì ogni
    // screenshot passa dal portale (lento, e può chiedere il permesso); lo schermo si sceglie
    // nella finestra del sistema che compare all'avvio della condivisione.
    if !(is_wayland() && matches!(target, Target::Monitor(_))) {
        grab(&target).map_err(|e| format!("impossibile catturare lo schermo: {e}"))?;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let ctx = Ctx {
        screen: true,
        me,
        out,
        shared,
        preview,
        stop: stop.clone(),
    };
    let thread = std::thread::Builder::new()
        .name("hstle-screen".into())
        .spawn(move || screen_loop(ctx, target, mode))
        .map_err(|e| e.to_string())?;
    Ok(Capture { stop, thread: Some(thread) })
}

fn grab(target: &Target) -> Result<image::RgbaImage, String> {
    let img = match target {
        Target::Monitor(id) => find_monitor(*id)?.capture_image(),
        Target::Window(id) => xcap::Window::all()
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|w| w.id().ok() == Some(*id))
            .ok_or("la finestra non c'è più")?
            .capture_image(),
    }
    .map_err(|e| e.to_string())?;
    Ok(img)
}

/// Sessione Wayland (GNOME, KDE, ... recenti): la cattura passa dai portali del desktop.
fn is_wayland() -> bool {
    cfg!(target_os = "linux")
        && (std::env::var("XDG_SESSION_TYPE").is_ok_and(|v| v == "wayland")
            || std::env::var("WAYLAND_DISPLAY").is_ok_and(|v| !v.is_empty()))
}

fn find_monitor(id: u32) -> Result<xcap::Monitor, String> {
    xcap::Monitor::all()
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|m| m.id().ok() == Some(id))
        .ok_or_else(|| "schermo non trovato".to_string())
}

/// Ridimensiona immagini RGBA con SIMD (dieci volte più veloce di `image`).
struct Scaler {
    resizer: fr::Resizer,
    opts: fr::ResizeOptions,
}

use fast_image_resize as fr;

impl Scaler {
    fn new() -> Self {
        Self {
            resizer: fr::Resizer::new(),
            opts: fr::ResizeOptions::new()
                .resize_alg(fr::ResizeAlg::Convolution(fr::FilterType::Bilinear))
                .use_alpha(false),
        }
    }

    /// RGBA `w`×`h` -> RGBA che sta in `max_w`×`max_h`, con lati pari (H.264 li vuole pari).
    /// Se è già della misura giusta non copia niente.
    fn fit<'a>(&mut self, rgba: &'a [u8], w: u32, h: u32, max_w: u32, max_h: u32, dst: &'a mut Vec<u8>) -> (&'a [u8], u32, u32) {
        let (tw, th) = fit(w, h, max_w, max_h);
        if (tw, th) == (w, h) {
            return (rgba, w, h);
        }
        let Ok(src) = fr::images::ImageRef::new(w, h, rgba, fr::PixelType::U8x4) else {
            return (rgba, w, h);
        };
        dst.resize(tw as usize * th as usize * 4, 0);
        let Ok(mut out) = fr::images::Image::from_slice_u8(tw, th, dst.as_mut_slice(), fr::PixelType::U8x4) else {
            return (rgba, w, h);
        };
        if self.resizer.resize(&src, &mut out, &self.opts).is_err() {
            return (rgba, w, h);
        }
        (dst.as_slice(), tw, th)
    }
}

/// Codifica e invio, uguali per webcam e schermo.
struct Pipeline {
    enc: Option<Encoder>,
    bitrate: u32,
    size: (u32, u32),
    fps: f32,
    max_bps: u32,
    usage: UsageType,
    start: Instant,
    last_preview: Instant,
    scaler: Scaler,
    preview_buf: Vec<u8>,
}

impl Pipeline {
    fn new(fps: f32, max_bps: u32, usage: UsageType) -> Self {
        Self {
            enc: None,
            bitrate: 0,
            size: (0, 0),
            fps,
            max_bps,
            usage,
            start: Instant::now(),
            last_preview: Instant::now() - Duration::from_secs(1),
            scaler: Scaler::new(),
            preview_buf: Vec::new(),
        }
    }

    /// Banda: la webcam ha un tetto fisso; lo schermo divide un budget tra chi guarda.
    fn target_bitrate(&self, ctx: &Ctx) -> u32 {
        if !ctx.screen {
            return self.max_bps;
        }
        let n = ctx.shared.screen_watchers.load(Ordering::Relaxed).max(1);
        (SCREEN_BUDGET / n).clamp(SCREEN_MIN, self.max_bps)
    }

    /// `rgba`: pixel RGBA già della dimensione da inviare (lati pari).
    fn push(&mut self, ctx: &Ctx, rgba: &[u8], w: u32, h: u32) {
        let send = !ctx.screen || ctx.shared.screen_watchers.load(Ordering::Relaxed) > 0;
        let br = self.target_bitrate(ctx);
        if send {
            if self.enc.is_none() || br != self.bitrate || self.size != (w, h) {
                // più thread solo per le immagini grandi: ogni thread è una "fetta" in più
                let threads = if w * h > 1280 * 720 { 2 } else { 1 };
                let cfg = EncoderConfig::new()
                    .bitrate(BitRate::from_bps(br))
                    .max_frame_rate(FrameRate::from_hz(self.fps))
                    .usage_type(self.usage)
                    .rate_control_mode(RateControlMode::Bitrate)
                    .num_threads(threads)
                    // Senza saltare fotogrammi OpenH264 non controlla la banda: su immagini difficili
                    // arriva a 100+ Mbit/s, intasa l'upload e fa arrivare in ritardo anche la voce.
                    // Con contenuti normali non ne salta nessuno (vedi il test `real_bitrate`).
                    .skip_frames(true);
                self.enc = Encoder::with_api_config(OpenH264API::from_source(), cfg).ok();
                self.bitrate = br;
                self.size = (w, h);
            }
            let flag = if ctx.screen { &ctx.shared.key_screen } else { &ctx.shared.key_cam };
            if let Some(enc) = self.enc.as_mut() {
                if flag.swap(false, Ordering::Relaxed) {
                    enc.force_intra_frame();
                }
                let yuv = YUVBuffer::from_rgba8_source(RgbaSliceU8::new(rgba, (w as usize, h as usize)));
                if let Ok(bits) = enc.encode(&yuv) {
                    let data = bits.to_vec();
                    if !data.is_empty() {
                        let ts = (self.start.elapsed().as_secs_f64() * 90_000.0) as u64;
                        let _ = ctx.out.send(VideoOut { screen: ctx.screen, ts, data });
                    }
                }
            }
        } else {
            // nessuno guarda lo schermo: niente codifica, e al primo spettatore si riparte da un keyframe
            ctx.shared.key_screen.store(true, Ordering::Relaxed);
        }
        // anteprima per noi, piccola e a pochi fotogrammi al secondo
        if self.last_preview.elapsed() >= Duration::from_millis(100) {
            self.last_preview = Instant::now();
            let mut buf = std::mem::take(&mut self.preview_buf);
            let (small, pw, ph) = self.scaler.fit(rgba, w, h, 480, 270, &mut buf);
            let mut px = SharedPixelBuffer::<Rgb8Pixel>::new(pw, ph);
            for (d, s) in px.make_mut_bytes().chunks_exact_mut(3).zip(small.chunks_exact(4)) {
                d.copy_from_slice(&s[..3]);
            }
            self.preview_buf = buf;
            (ctx.preview)(ctx.me, ctx.screen, px);
        }
    }
}

/// Dimensioni che stanno in (max_w, max_h) mantenendo le proporzioni, con lati pari.
fn fit(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let s = (max_w as f64 / w as f64).min(max_h as f64 / h as f64).min(1.0);
    let even = |v: f64| ((v as u32) & !1).max(2);
    (even(w as f64 * s), even(h as f64 * s))
}

/// L'ultimo fotogramma catturato, in attesa del codificatore: se il codificatore è indietro,
/// quello vecchio viene sostituito (si salta un fotogramma, non si accumula ritardo).
#[derive(Default)]
struct Latest {
    frame: std::sync::Mutex<Option<(u32, u32, Vec<u8>)>>,
    ready: std::sync::Condvar,
}

impl Latest {
    fn put(&self, w: u32, h: u32, rgba: Vec<u8>) {
        *self.frame.lock().unwrap_or_else(|e| e.into_inner()) = Some((w, h, rgba));
        self.ready.notify_one();
    }

    fn take(&self, wait: Duration) -> Option<(u32, u32, Vec<u8>)> {
        let mut g = self.frame.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_none() {
            g = self.ready.wait_timeout(g, wait).map(|r| r.0).unwrap_or_else(|e| e.into_inner().0);
        }
        g.take()
    }
}

fn screen_loop(ctx: Ctx, target: Target, mode: ShareMode) {
    let p = mode.params();
    let latest = Arc::new(Latest::default());
    // Cattura su un thread, codifica su questo: lavorano in parallelo.
    let capture = {
        let (latest, stop, target) = (latest.clone(), ctx.stop.clone(), target.clone());
        std::thread::Builder::new()
            .name("hstle-grab".into())
            .spawn(move || capture_loop(&target, p.fps, &stop, &latest))
    };
    let mut pipe = Pipeline::new(p.fps as f32, p.max_bps, p.usage);
    let mut scaled = Vec::new();
    // l'ultimo fotogramma inviato, per rimandarlo a chi chiede un keyframe se lo schermo è fermo
    let mut last: Option<(u32, u32, Vec<u8>)> = None;
    while !ctx.stop.load(Ordering::Relaxed) {
        match latest.take(Duration::from_millis(250)) {
            Some((w, h, rgba)) => {
                let (img, sw, sh) = pipe.scaler.fit(&rgba, w, h, p.max_w, p.max_h, &mut scaled);
                pipe.push(&ctx, img, sw, sh);
                let keep = img.to_vec();
                last = Some((sw, sh, keep));
            }
            None => {
                // Con la cattura DXGI arrivano fotogrammi solo quando lo schermo cambia.
                if ctx.shared.key_screen.load(Ordering::Relaxed) {
                    if let Some((w, h, img)) = &last {
                        pipe.push(&ctx, img, *w, *h);
                    }
                }
            }
        }
    }
    if let Ok(t) = capture {
        let _ = t.join();
    }
}

/// Cattura continua. Su Windows e macOS, per gli schermi interi, usa la cattura video del
/// sistema (DXGI / ScreenCaptureKit): molto più leggera che fare uno screenshot ogni volta.
fn capture_loop(target: &Target, fps: u32, stop: &AtomicBool, latest: &Latest) {
    // Windows: DXGI. Linux Wayland: ScreenCast via PipeWire (uno screenshot dal portale a ogni
    // fotogramma costerebbe centinaia di millisecondi: la stream andrebbe a scatti).
    if let Target::Monitor(id) = target {
        if cfg!(any(windows, target_os = "macos")) || is_wayland() {
            match record_monitor(*id, fps, stop, latest) {
                Ok(()) => return,
                Err(e) => eprintln!("cattura video del sistema non disponibile ({e}): uso gli screenshot"),
            }
        }
    }
    let period = Duration::from_secs_f64(1.0 / fps as f64);
    let mut errors = 0;
    while !stop.load(Ordering::Relaxed) {
        let t0 = Instant::now();
        match grab(target) {
            Ok(img) => {
                errors = 0;
                let (w, h) = img.dimensions();
                latest.put(w, h, img.into_raw());
            }
            Err(e) => {
                errors += 1;
                if errors == 30 {
                    eprintln!("cattura dello schermo: {e}");
                }
            }
        }
        if let Some(rest) = period.checked_sub(t0.elapsed()) {
            std::thread::sleep(rest);
        }
    }
}

fn record_monitor(id: u32, fps: u32, stop: &AtomicBool, latest: &Latest) -> Result<(), String> {
    use std::sync::mpsc::RecvTimeoutError;
    let monitor = find_monitor(id)?;
    #[cfg(any(windows, target_os = "macos"))]
    let (recorder, frames) = {
        let opts = xcap::VideoRecorderOptions::default().fps(fps).excludes_own_windows(false);
        monitor.video_recorder_with_options(opts).map_err(|e| e.to_string())?
    };
    // su Linux il ritmo lo decide il compositore; qui si tiene solo l'ultimo fotogramma
    #[cfg(not(any(windows, target_os = "macos")))]
    let (recorder, frames) = {
        let _ = fps;
        monitor.video_recorder().map_err(|e| e.to_string())?
    };
    recorder.start().map_err(|e| e.to_string())?;
    let mut got_any = false;
    let mut warned = false;
    let started = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        match frames.recv_timeout(Duration::from_millis(200)) {
            Ok(f) => {
                if !got_any && std::env::var_os("HSTLE_DEBUG").is_some() {
                    eprintln!("cattura video del sistema: primo fotogramma {}x{} dopo {} ms", f.width, f.height, started.elapsed().as_millis());
                }
                got_any = true;
                latest.put(f.width, f.height, f.raw);
            }
            Err(RecvTimeoutError::Timeout) => {
                // Il portale di Wayland manda fotogrammi solo quando lo schermo cambia: se è fermo
                // si aspetta (tornare agli screenshot dal portale renderebbe tutto lentissimo).
                // DXGI invece il primo lo manda subito: se non arriva, meglio gli screenshot.
                if !got_any && started.elapsed() > Duration::from_secs(3) {
                    if !is_wayland() {
                        let _ = recorder.stop();
                        return Err("nessun fotogramma".into());
                    }
                    if !warned {
                        warned = true;
                        eprintln!("cattura video del sistema: ancora nessun fotogramma dal portale (schermo fermo?), aspetto");
                    }
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                let _ = recorder.stop();
                return if got_any { Ok(()) } else { Err("cattura interrotta".into()) };
            }
        }
    }
    let _ = recorder.stop();
    Ok(())
}

fn camera_loop(ctx: Ctx, ready: std::sync::mpsc::Sender<Result<(), String>>) {
    use nokhwa::pixel_format::RgbAFormat;
    use nokhwa::utils::{CameraFormat, CameraIndex, FrameFormat, RequestedFormat, RequestedFormatType, Resolution};

    // Su macOS serve il permesso del sistema prima di aprire la camera.
    #[cfg(target_os = "macos")]
    {
        let (tx, rx) = std::sync::mpsc::channel();
        nokhwa::nokhwa_initialize(move |ok| {
            let _ = tx.send(ok);
        });
        if !rx.recv_timeout(Duration::from_secs(60)).unwrap_or(false) {
            let _ = ready.send(Err("permesso per la webcam negato (Impostazioni di sistema → Privacy → Fotocamera)".into()));
            return;
        }
    }
    let want = CameraFormat::new(Resolution::new(1280, 720), FrameFormat::MJPEG, 30);
    let format = RequestedFormat::new::<RgbAFormat>(RequestedFormatType::Closest(want));
    let mut cam = match nokhwa::Camera::new(CameraIndex::Index(0), format) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("webcam: {e}");
            let _ = ready.send(Err("nessuna webcam trovata (o la sta usando un altro programma)".into()));
            return;
        }
    };
    if let Err(e) = cam.open_stream() {
        eprintln!("webcam: {e}");
        let _ = ready.send(Err("impossibile aprire la webcam (forse la sta usando un altro programma)".into()));
        return;
    }
    let _ = ready.send(Ok(()));
    let mut p = Pipeline::new(30.0, 900_000, UsageType::CameraVideoRealTime);
    let mut scaled = Vec::new();
    while !ctx.stop.load(Ordering::Relaxed) {
        let frame = match cam.frame() {
            Ok(f) => f,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
        };
        let Ok(img) = frame.decode_image::<RgbAFormat>() else { continue };
        let (w, h) = img.dimensions();
        let raw = img.into_raw();
        let (rgba, sw, sh) = p.scaler.fit(&raw, w, h, 1280, 720, &mut scaled);
        // il codificatore vuole lati pari anche quando non si ridimensiona
        if sw % 2 == 1 || sh % 2 == 1 {
            continue;
        }
        let rgba = rgba.to_vec();
        p.push(&ctx, &rgba, sw, sh);
    }
    let _ = cam.stop_stream();
}

#[cfg(test)]
mod bench {
    use super::*;

    #[test]
    fn scaler_fits_and_keeps_even_sides() {
        let mut sc = Scaler::new();
        let src = vec![128u8; 2560 * 1440 * 4];
        let mut dst = Vec::new();
        let (img, w, h) = sc.fit(&src, 2560, 1440, 1920, 1080, &mut dst);
        assert_eq!((w, h), (1920, 1080));
        assert_eq!(img.len(), 1920 * 1080 * 4);
        let (_, w, h) = sc.fit(&src[..1365 * 767 * 4], 1365, 767, 1920, 1080, &mut dst);
        assert!(w % 2 == 0 && h % 2 == 0);
    }

    #[test]
    #[ignore = "misura i tempi"]
    fn pipeline_times() {
        let n = 30;
        let img = image::RgbaImage::from_fn(2560, 1440, |x, y| image::Rgba([(x ^ y) as u8, (x / 3) as u8, (y / 5) as u8, 255]));
        for mode in [ShareMode::Fluid, ShareMode::Balanced, ShareMode::Sharp] {
            let p = mode.params();
            let mut pipe = Pipeline::new(p.fps as f32, p.max_bps, p.usage);
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let ctx = Ctx {
                screen: true,
                me: 1,
                out: tx,
                shared: Shared::new(false),
                preview: Arc::new(|_, _, _| {}),
                stop: Arc::new(AtomicBool::new(false)),
            };
            ctx.shared.screen_watchers.store(1, Ordering::Relaxed);
            let mut scaled = Vec::new();
            let t0 = Instant::now();
            for _ in 0..n {
                let (s, w, h) = pipe.scaler.fit(img.as_raw(), 2560, 1440, p.max_w, p.max_h, &mut scaled);
                let s = s.to_vec();
                pipe.push(&ctx, &s, w, h);
            }
            let ms = t0.elapsed().as_secs_f64() * 1000.0 / n as f64;
            eprintln!("{mode:?}: {ms:.1} ms a fotogramma da 1440p (max {:.0} fps)", 1000.0 / ms);
        }
    }
}

#[cfg(test)]
mod bitrate {
    use super::*;

    /// Quanti bit escono davvero per 3 s di video "difficile" a 1080p30, chiedendo 6 Mbit/s.
    #[test]
    #[ignore = "misura la banda"]
    fn real_bitrate() {
        for skip in [false, true] {
            let cfg = EncoderConfig::new()
                .bitrate(BitRate::from_bps(6_000_000))
                .max_frame_rate(FrameRate::from_hz(30.0))
                .usage_type(UsageType::CameraVideoRealTime)
                .rate_control_mode(RateControlMode::Bitrate)
                .skip_frames(skip);
            let mut enc = Encoder::with_api_config(OpenH264API::from_source(), cfg).unwrap();
            let (mut bytes, mut frames) = (0usize, 0);
            for t in 0..90u32 {
                // immagine che cambia molto a ogni fotogramma (come un gioco veloce)
                // scena "da gioco": sfondo sfumato con dettagli che scorre di 12 px a fotogramma
                let img = image::RgbaImage::from_fn(1920, 1080, |x, y| {
                    let xs = x + t * 12;
                    let f = ((xs as f32 * 0.02).sin() * (y as f32 * 0.03).cos() * 60.0) as i32;
                    let tex = (((xs / 8) ^ (y / 8)) & 1) as i32 * 25;
                    let r = (90 + f + tex).clamp(0, 255) as u8;
                    image::Rgba([r, (xs / 9) as u8, (y / 5) as u8, 255])
                });
                let yuv = YUVBuffer::from_rgba8_source(RgbaSliceU8::new(img.as_raw(), (1920, 1080)));
                let n = enc.encode(&yuv).unwrap().to_vec().len();
                if n > 0 {
                    frames += 1;
                }
                bytes += n;
            }
            eprintln!("skip_frames({skip}): {:.1} Mbit/s, fotogrammi inviati {frames}/90", bytes as f64 * 8.0 / 3.0 / 1e6);
        }
    }
}
