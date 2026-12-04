//! Video ricevuto: webcam e condivisioni schermo degli altri.
//!
//! Ogni flusso ha il suo thread di decodifica (H.264 con openh264). I fotogrammi
//! diventano immagini RGB per l'interfaccia; se questa non ha ancora mostrato il
//! precedente, il nuovo si salta (niente code che crescono).

use crate::{AppWindow, Tile};
use openh264::formats::YUVSource;
use slint::{ComponentHandle, Image, Model, Rgb8Pixel, SharedPixelBuffer, VecModel, Weak};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

/// Dove vanno i fotogrammi decodificati: (persona, è lo schermo?, immagine).
pub type FrameSink = Arc<dyn Fn(i64, bool, SharedPixelBuffer<Rgb8Pixel>) + Send + Sync>;

/// Un flusso video in decodifica.
pub struct Decoder {
    tx: mpsc::SyncSender<Vec<u8>>,
    /// Il decoder ha perso il filo: va chiesto un fotogramma completo (keyframe) a chi trasmette.
    pub need_key: Arc<AtomicBool>,
}

impl Decoder {
    pub fn start(id: i64, screen: bool, sink: FrameSink) -> Option<Self> {
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(60);
        let need_key = Arc::new(AtomicBool::new(true));
        let nk = need_key.clone();
        std::thread::Builder::new()
            .name("hstle-video".into())
            .spawn(move || decode_loop(rx, id, screen, sink, nk))
            .ok()?;
        Some(Self { tx, need_key })
    }

    pub fn push(&self, data: &[u8]) {
        if self.tx.try_send(data.to_vec()).is_err() {
            // decoder troppo indietro: si ricomincia dal prossimo keyframe
            self.need_key.store(true, Ordering::Relaxed);
        }
    }
}

fn decode_loop(
    rx: mpsc::Receiver<Vec<u8>>,
    id: i64,
    screen: bool,
    sink: FrameSink,
    need_key: Arc<AtomicBool>,
) {
    let Ok(mut dec) = openh264::decoder::Decoder::new() else {
        eprintln!("impossibile avviare il decoder H.264");
        return;
    };
    // Con HSTLE_DEBUG=1 scrive ogni 5 secondi quanti fotogrammi al secondo arrivano.
    let debug = std::env::var_os("HSTLE_DEBUG").is_some();
    let (mut frames, mut since) = (0u32, std::time::Instant::now());
    while let Ok(data) = rx.recv() {
        match dec.decode(&data) {
            Ok(Some(yuv)) => {
                let (w, h) = yuv.dimensions();
                if w == 0 || h == 0 {
                    continue;
                }
                if debug {
                    frames += 1;
                    if since.elapsed().as_secs() >= 5 {
                        let what = if screen { "schermo" } else { "webcam" };
                        eprintln!("video da {id} ({what}): {w}x{h}, {:.1} fps", frames as f64 / since.elapsed().as_secs_f64());
                        (frames, since) = (0, std::time::Instant::now());
                    }
                }
                let mut buf = SharedPixelBuffer::<Rgb8Pixel>::new(w as u32, h as u32);
                yuv.write_rgb8(buf.make_mut_bytes());
                sink(id, screen, buf);
            }
            Ok(None) => {}
            Err(_) => need_key.store(true, Ordering::Relaxed),
        }
    }
}

// ---------------------------------------------------------------- interfaccia (thread della UI)

struct Stream {
    key: String,
    uid: i64,
    name: String,
    screen: bool,
    img: Option<Image>,
}

struct VideoUi {
    ui: Weak<AppWindow>,
    streams: Vec<Stream>,
    focus: Option<String>,
    strip: Rc<VecModel<Tile>>,
}

thread_local! {
    static V: RefCell<Option<VideoUi>> = const { RefCell::new(None) };
}

pub fn key(id: i64, screen: bool) -> String {
    format!("{}:{id}", if screen { "scr" } else { "cam" })
}

fn tile_of(s: &Stream) -> Tile {
    Tile {
        key: s.key.clone().into(),
        uid: s.uid as i32,
        name: s.name.clone().into(),
        screen: s.screen,
        frame: s.img.clone().unwrap_or_default(),
        live: s.img.is_some(),
    }
}

/// Da chiamare una volta, sul thread dell'interfaccia.
pub fn init(ui: &AppWindow) {
    let strip = Rc::new(VecModel::<Tile>::default());
    ui.set_tiles(strip.clone().into());
    V.with(|v| {
        *v.borrow_mut() = Some(VideoUi {
            ui: ui.as_weak(),
            streams: Vec::new(),
            focus: None,
            strip,
        })
    });
}

fn with<R>(f: impl FnOnce(&mut VideoUi) -> R) -> Option<R> {
    V.with(|v| v.borrow_mut().as_mut().map(f))
}

impl VideoUi {
    fn rebuild(&mut self) {
        let Some(ui) = self.ui.upgrade() else { return };
        if self.focus.as_ref().is_some_and(|f| !self.streams.iter().any(|s| &s.key == f)) {
            self.focus = None;
        }
        let tiles: Vec<Tile> = self
            .streams
            .iter()
            .filter(|s| Some(&s.key) != self.focus.as_ref())
            .map(tile_of)
            .collect();
        self.strip.set_vec(tiles);
        match self.focus.as_ref().and_then(|f| self.streams.iter().find(|s| &s.key == f)) {
            Some(s) => {
                ui.set_main_tile(tile_of(s));
                ui.set_has_main(true);
            }
            None => {
                ui.set_has_main(false);
                // la stream a schermo intero è finita: si esce
                if ui.get_video_fullscreen() {
                    ui.set_video_fullscreen(false);
                    ui.window().set_fullscreen(false);
                }
            }
        }
    }
}

/// Quali riquadri devono esserci: (persona, nome, è lo schermo?).
pub fn set_streams(list: Vec<(i64, String, bool)>) {
    with(|v| {
        let mut new: Vec<Stream> = Vec::with_capacity(list.len());
        for (uid, name, screen) in list {
            let key = key(uid, screen);
            let img = v
                .streams
                .iter_mut()
                .find(|s| s.key == key)
                .and_then(|s| s.img.take());
            // uno schermo che compare va in grande, se non c'è già qualcosa in grande
            if screen && img.is_none() && v.focus.is_none() && !v.streams.iter().any(|s| s.key == key) {
                v.focus = Some(key.clone());
            }
            new.push(Stream { key, uid, name, screen, img });
        }
        // Se non è cambiato niente non si tocca l'interfaccia (riquadri e menu restano come sono).
        let same = new.len() == v.streams.len()
            && new.iter().zip(&v.streams).all(|(a, b)| a.key == b.key && a.name == b.name);
        if same {
            v.streams = new;
            return;
        }
        v.streams = new;
        v.rebuild();
    });
}

/// Schermo intero per un riquadro (doppio clic o pulsante): diventa quello in grande e la
/// finestra va a schermo intero.
pub fn fullscreen(key: &str) {
    with(|v| {
        v.focus = Some(key.to_string());
        v.rebuild();
        if let Some(ui) = v.ui.upgrade() {
            ui.set_video_fullscreen(true);
            ui.window().set_fullscreen(true);
        }
    });
}

pub fn exit_fullscreen() {
    with(|v| {
        if let Some(ui) = v.ui.upgrade() {
            ui.set_video_fullscreen(false);
            ui.window().set_fullscreen(false);
        }
    });
}

/// Clic su un riquadro: in grande, o di nuovo nella fila.
pub fn clicked(key: &str) {
    with(|v| {
        v.focus = if v.focus.as_deref() == Some(key) { None } else { Some(key.to_string()) };
        v.rebuild();
    });
}

/// Sink da passare ai decoder: porta i fotogrammi sul thread dell'interfaccia.
pub fn sink() -> FrameSink {
    let pending: Arc<std::sync::Mutex<std::collections::HashMap<String, Arc<AtomicBool>>>> =
        Default::default();
    Arc::new(move |id, screen, buf| {
        let k = key(id, screen);
        let flag = pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(k.clone())
            .or_default()
            .clone();
        if flag.swap(true, Ordering::AcqRel) {
            return; // l'interfaccia non ha ancora mostrato il precedente
        }
        let _ = slint::invoke_from_event_loop(move || {
            flag.store(false, Ordering::Release);
            show_frame(&k, buf);
        });
    })
}

fn show_frame(key: &str, buf: SharedPixelBuffer<Rgb8Pixel>) {
    with(|v| {
        let Some(pos) = v.streams.iter().position(|s| s.key == key) else { return };
        let was_live = v.streams[pos].img.is_some();
        v.streams[pos].img = Some(Image::from_rgb8(buf));
        let tile = tile_of(&v.streams[pos]);
        let Some(ui) = v.ui.upgrade() else { return };
        if v.focus.as_deref() == Some(key) {
            ui.set_main_tile(tile);
        } else if let Some(i) = (0..v.strip.row_count())
            .find(|i| v.strip.row_data(*i).is_some_and(|t| t.key == key))
        {
            v.strip.set_row_data(i, tile);
        } else if !was_live {
            v.rebuild();
        }
    });
}
