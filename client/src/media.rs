//! Video in uscita: webcam e condivisione dello schermo.
//!
//! Un thread cattura (nokhwa per la webcam, xcap per schermi e finestre), riduce
//! l'immagine se serve, la codifica in H.264 con openh264 e manda i pacchetti al
//! motore WebRTC. Ogni tanto manda anche una copia piccola all'interfaccia, per
//! l'anteprima.

use crate::audio::Shared;
use crate::video::FrameSink;
use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, RateControlMode, UsageType};
use openh264::formats::{RgbSliceU8, YUVBuffer};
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

/// Avvia la condivisione di uno schermo o di una finestra.
pub fn start_screen(
    me: i64,
    target: Target,
    shared: Arc<Shared>,
    out: UnboundedSender<VideoOut>,
    preview: FrameSink,
) -> Result<Capture, String> {
    // Prima prova: se la cattura non funziona lo diciamo subito.
    grab(&target).map_err(|e| format!("impossibile catturare lo schermo: {e}"))?;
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
        .spawn(move || screen_loop(ctx, target))
        .map_err(|e| e.to_string())?;
    Ok(Capture { stop, thread: Some(thread) })
}

fn grab(target: &Target) -> Result<image::RgbaImage, String> {
    let img = match target {
        Target::Monitor(id) => xcap::Monitor::all()
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|m| m.id().ok() == Some(*id))
            .ok_or("schermo non trovato")?
            .capture_image(),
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

/// Codifica e invio, uguali per webcam e schermo.
struct Pipeline {
    enc: Option<Encoder>,
    bitrate: u32,
    fps: f32,
    usage: UsageType,
    start: Instant,
    last_preview: Instant,
}

impl Pipeline {
    fn new(screen: bool, fps: f32) -> Self {
        Self {
            enc: None,
            bitrate: 0,
            fps,
            usage: if screen { UsageType::ScreenContentRealTime } else { UsageType::CameraVideoRealTime },
            start: Instant::now(),
            last_preview: Instant::now() - Duration::from_secs(1),
        }
    }

    /// Banda: la webcam ha un tetto fisso; lo schermo divide un budget tra chi guarda,
    /// come il client web (ognuno riceve una sua copia).
    fn target_bitrate(ctx: &Ctx) -> u32 {
        if !ctx.screen {
            return 700_000;
        }
        let n = ctx.shared.screen_watchers.load(Ordering::Relaxed).max(1);
        (8_000_000 / n).clamp(1_200_000, 2_500_000)
    }

    /// `rgb`: pixel RGB già ridotti alla dimensione da inviare (lati pari).
    fn push(&mut self, ctx: &Ctx, rgb: &[u8], w: u32, h: u32) {
        let send = !ctx.screen || ctx.shared.screen_watchers.load(Ordering::Relaxed) > 0;
        let br = Self::target_bitrate(ctx);
        if send {
            if self.enc.is_none() || br != self.bitrate {
                let cfg = EncoderConfig::new()
                    .bitrate(BitRate::from_bps(br))
                    .max_frame_rate(FrameRate::from_hz(self.fps))
                    .usage_type(self.usage)
                    .rate_control_mode(RateControlMode::Bitrate)
                    .skip_frames(true);
                self.enc = Encoder::with_api_config(OpenH264API::from_source(), cfg).ok();
                self.bitrate = br;
            }
            let flag = if ctx.screen { &ctx.shared.key_screen } else { &ctx.shared.key_cam };
            if let Some(enc) = self.enc.as_mut() {
                if flag.swap(false, Ordering::Relaxed) {
                    enc.force_intra_frame();
                }
                let yuv = YUVBuffer::from_rgb8_source(RgbSliceU8::new(rgb, (w as usize, h as usize)));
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
            let (pw, ph) = fit(w, h, 480, 270);
            let small = image::imageops::thumbnail(
                &image::RgbImage::from_raw(w, h, rgb.to_vec()).unwrap_or_default(),
                pw,
                ph,
            );
            let buf = SharedPixelBuffer::<Rgb8Pixel>::clone_from_slice(small.as_raw(), pw, ph);
            (ctx.preview)(ctx.me, ctx.screen, buf);
        }
    }
}

/// Dimensioni che stanno in (max_w, max_h) mantenendo le proporzioni, con lati pari.
fn fit(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let s = (max_w as f64 / w as f64).min(max_h as f64 / h as f64).min(1.0);
    let even = |v: f64| ((v as u32) & !1).max(2);
    (even(w as f64 * s), even(h as f64 * s))
}

fn to_rgb_resized(img: image::RgbaImage, max_w: u32, max_h: u32) -> (Vec<u8>, u32, u32) {
    let (w, h) = fit(img.width(), img.height(), max_w, max_h);
    let img = if (w, h) != img.dimensions() {
        image::imageops::thumbnail(&img, w, h)
    } else {
        img
    };
    let rgb = image::DynamicImage::ImageRgba8(img).into_rgb8();
    (rgb.into_raw(), w, h)
}

fn screen_loop(ctx: Ctx, target: Target) {
    // Nitidezza prima della fluidità: testo leggibile, 15 fotogrammi al secondo.
    const FPS: f32 = 15.0;
    let mut p = Pipeline::new(true, FPS);
    let period = Duration::from_secs_f32(1.0 / FPS);
    let mut errors = 0;
    while !ctx.stop.load(Ordering::Relaxed) {
        let t0 = Instant::now();
        match grab(&target) {
            Ok(img) => {
                errors = 0;
                let (rgb, w, h) = to_rgb_resized(img, 1920, 1080);
                p.push(&ctx, &rgb, w, h);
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

fn camera_loop(ctx: Ctx, ready: std::sync::mpsc::Sender<Result<(), String>>) {
    use nokhwa::pixel_format::RgbFormat;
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
    let format = RequestedFormat::new::<RgbFormat>(RequestedFormatType::Closest(want));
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
    let mut p = Pipeline::new(false, 30.0);
    while !ctx.stop.load(Ordering::Relaxed) {
        let frame = match cam.frame() {
            Ok(f) => f,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
        };
        let Ok(img) = frame.decode_image::<RgbFormat>() else { continue };
        let rgba = image::DynamicImage::ImageRgb8(img).into_rgba8();
        let (rgb, w, h) = to_rgb_resized(rgba, 1280, 720);
        p.push(&ctx, &rgb, w, h);
    }
    let _ = cam.stop_stream();
}
