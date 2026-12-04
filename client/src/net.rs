//! Connessione al server (WebSocket), stato della chat e della voce, aggiornamento dell'interfaccia.
//! Tutto gira in un solo task: niente lock sullo stato.

use crate::api;
use crate::audio::{self, Shared};
use crate::config::{self, Config};
use crate::media;
use crate::sounds::{self, Sound};
use crate::sysaudio;
use crate::update;
use crate::video;
use crate::voice::{self, VCmd, VEvent};
use crate::{AppWindow, ChanItem, MemberItem, MsgItem, VChanItem, VMemberItem};
use chrono::{Datelike, Local, TimeZone};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use slint::{Color, ComponentHandle, ModelRc, SharedString, VecModel, Weak};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio_tungstenite::tungstenite::Message;

const P_SEND: i64 = 1 << 0;
const P_VOICE: i64 = 1 << 1;
const P_MANAGE_MESSAGES: i64 = 1 << 2;
const P_INVITES: i64 = 1 << 5;
const P_ADMIN: i64 = 1 << 6;

/// Azioni dall'interfaccia.
pub enum Cmd {
    Login {
        server: String,
        username: String,
        password: String,
        invite: String,
        register: bool,
    },
    Logout,
    SelectChannel(i64),
    Send(String),
    Edit(i64, String),
    Delete(i64),
    VoiceJoin(i64),
    VoiceLeave,
    ToggleMute,
    ToggleDeaf,
    ToggleNoise,
    /// Volume (0-200) della voce di una persona, o dell'audio della sua stream.
    PeerVolume(i64, i32, bool),
    /// Tasto destro su un riquadro video: apre il menu di quella persona.
    TileMenu(i64, f32, f32),
    /// Il menu di una persona è stato aperto.
    MenuOpened(i64),
    ToggleSounds,
    ToggleShareAudio,
    /// Qualità della condivisione schermo (0 fluidità, 1 bilanciata, 2 nitidezza).
    SetShareMode(i32),
    ToggleAutoUpdate,
    /// Apre nel browser la pagina della versione nuova (quando non si è installata da sola).
    OpenUpdatePage,
    /// Lo zoom è cambiato (lo applica l'interfaccia): va solo salvato.
    SaveZoom(f32),
    /// Elenco dei microfoni (true) o delle uscite (false) da mostrare nel menu.
    ListDevices(bool),
    /// Scelta dal menu: posizione nell'elenco mostrato (0 = predefinito di sistema).
    PickDevice(bool, i32),
    /// Impostazioni aperte o chiuse (per la prova del microfono).
    SettingsOpen(bool),
    CreateInvite,
    /// Guardare (o smettere di guardare) lo schermo condiviso da una persona.
    Watch(i64, bool),
    ToggleCam,
    /// Apre la scelta dello schermo, o smette di condividere.
    ToggleScreen,
    ShareSource(usize),
    OpenSettings,
    SaveProfile { name: String, bio: String, accent: String },
    SetAvatar(std::path::PathBuf),
    ClearAvatar,
}

/// Eventi interni (risposte di task in parallelo).
enum Ev {
    WsText(u64, String),
    WsClosed(u64),
    Auth(Result<api::AuthResponse, String>, String, String),
    VoiceStarted(u64, Result<voice::Session, String>),
    Voice(VEvent),
    Invite(Result<String, String>),
    Devices(bool, Vec<String>),
    /// Microfono e altoparlanti riaperti in chiamata dopo un cambio di dispositivo.
    AudioRestarted(u64, Result<audio::Audio, String>),
    /// Prova del microfono avviata (numero della richiesta, per scartare quelle vecchie).
    Meter(u64, Result<audio::Meter, String>),
    /// Immagine del profilo scaricata (None = da togliere).
    Avatar(i64, i64, Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>>),
    Sources(Vec<media::SourceInfo>),
    CamStarted(u64, Result<media::Capture, String>),
    /// Schermo avviato, con l'audio del computer se richiesto (Err = non partito).
    ScreenStarted(u64, Result<media::Capture, String>, Option<Result<sysaudio::SysAudio, String>>),
    /// Audio del computer acceso durante una condivisione già in corso.
    ScreenAudio(u64, Result<sysaudio::SysAudio, String>),
    ProfileNote(String),
    Update(Result<update::Found, String>),
}

// ---------- dati dal server ----------

#[derive(Deserialize, Clone)]
struct Chan {
    id: i64,
    name: String,
}

#[derive(Deserialize, Clone)]
struct UserRef {
    id: i64,
    username: String,
}

#[derive(Deserialize, Clone)]
struct FileRef {
    name: String,
    size: i64,
}

#[derive(Deserialize, Clone)]
struct Msg {
    id: i64,
    channel: i64,
    user: UserRef,
    text: String,
    ts: i64,
    edited: Option<i64>,
    file: Option<FileRef>,
}

#[derive(Deserialize, Clone)]
struct Role {
    id: i64,
    color: String,
    position: i64,
}

#[derive(Deserialize, Clone)]
struct Member {
    id: i64,
    username: String,
    #[serde(default)]
    roles: Vec<i64>,
    #[serde(default)]
    perms: i64,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    bio: String,
    #[serde(default)]
    accent: String,
    /// Versione dell'immagine del profilo (0 = nessuna).
    #[serde(default)]
    avatar: i64,
}

#[derive(Deserialize, Clone)]
struct VMember {
    id: i64,
    username: String,
    channel: i64,
    muted: bool,
    #[serde(default)]
    deaf: bool,
    cam: bool,
    screen: bool,
}

#[derive(Default)]
struct State {
    me: Option<api::User>,
    channels: Vec<Chan>,
    current: Option<i64>,
    messages: HashMap<i64, Vec<Msg>>,
    unread: HashSet<i64>,
    roles: Vec<Role>,
    members: Vec<Member>,
    online: HashSet<i64>,
    vchannels: Vec<Chan>,
    vmembers: Vec<VMember>,
    vstate_v: u64,
    /// Chi era nel nostro canale vocale all'ultimo aggiornamento (per capire chi è uscito).
    prev_voice: HashSet<i64>,
    ice: Vec<voice::IceServer>,
}

struct Client {
    ui: Weak<AppWindow>,
    cfg: Config,
    ev: UnboundedSender<Ev>,
    gen: u64,
    ws_out: Option<UnboundedSender<String>>,
    ready: bool,
    retry: u32,
    reconnect_at: Option<tokio::time::Instant>,
    st: State,
    shared: Arc<Shared>,
    voice: Option<voice::Session>,
    voice_gen: u64,
    /// Canale vocale in cui stiamo entrando o siamo.
    voice_channel: Option<i64>,
    voice_joined: bool,
    speaking: HashSet<i64>,
    /// Persone di cui guardiamo la condivisione dello schermo.
    watching: HashSet<i64>,
    /// Versione dell'immagine del profilo già scaricata (o in download) per ogni utente.
    avatar_ver: HashMap<i64, i64>,
    cam: Option<media::Capture>,
    screen: Option<media::Capture>,
    /// Audio del computer mandato insieme allo schermo.
    screen_audio: Option<sysaudio::SysAudio>,
    sources: Vec<media::SourceInfo>,
    /// Impostazioni cambiate ma non ancora scritte su disco (i cursori del volume ne mandano tante).
    cfg_dirty: bool,
    /// Persona dell'ultimo menu aperto col tasto destro (per tenerlo aggiornato).
    menu_id: Option<i64>,
    /// Controllo aggiornamenti in corso, o versione nuova già installata (non si ricontrolla).
    update_busy: bool,
    update_done: bool,
    /// Pagina da cui scaricare a mano la versione nuova.
    update_page: String,
    /// Dispositivi mostrati nel menu ("" = predefinito di sistema), per sapere cosa si è scelto.
    dev_options: Vec<String>,
    settings_open: bool,
    /// Prova del microfono (impostazioni aperte, fuori dalla chiamata).
    meter: Option<audio::Meter>,
    meter_gen: u64,
}

pub async fn run(ui: Weak<AppWindow>, mut cmds: UnboundedReceiver<Cmd>) {
    let cfg = Config::load();
    let (ev_tx, mut ev_rx) = unbounded_channel();
    let shared = Shared::new(cfg.noise());
    let mut c = Client {
        ui,
        cfg,
        ev: ev_tx,
        gen: 0,
        ws_out: None,
        ready: false,
        retry: 0,
        reconnect_at: None,
        st: State::default(),
        shared,
        voice: None,
        voice_gen: 0,
        voice_channel: None,
        voice_joined: false,
        speaking: HashSet::new(),
        watching: HashSet::new(),
        avatar_ver: HashMap::new(),
        cam: None,
        screen: None,
        screen_audio: None,
        sources: Vec::new(),
        cfg_dirty: false,
        menu_id: None,
        update_busy: false,
        update_done: false,
        update_page: String::new(),
        dev_options: Vec::new(),
        settings_open: false,
        meter: None,
        meter_gen: 0,
    };
    c.init_ui();
    if !c.cfg.token.is_empty() {
        c.connect();
    }
    let mut tick = tokio::time::interval(Duration::from_millis(150));
    // Aggiornamenti: il primo controllo poco dopo l'avvio, poi ogni 6 ore.
    let mut updates = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(8),
        Duration::from_secs(6 * 3600),
    );
    let mut n: u32 = 0;
    loop {
        let reconnect = c.reconnect_at;
        tokio::select! {
            cmd = cmds.recv() => match cmd {
                Some(cmd) => c.on_cmd(cmd),
                None => {
                if c.cfg_dirty { c.cfg.save(); }
                break;
            }
            },
            Some(ev) = ev_rx.recv() => c.on_ev(ev),
            _ = updates.tick() => c.check_update(),
            _ = tick.tick() => {
                n = n.wrapping_add(1);
                c.update_mic_level();
                c.update_speaking();
                // con HSTLE_DEBUG=1, ogni 10 s: come arriva la voce di ognuno
                if n.is_multiple_of(67) && std::env::var_os("HSTLE_DEBUG").is_some() {
                    c.log_audio_stats();
                }
                if n.is_multiple_of(13) {
                    c.update_memory();
                    if c.cfg_dirty {
                        c.cfg_dirty = false;
                        c.cfg.save();
                    }
                }
            }
            _ = async { tokio::time::sleep_until(reconnect.unwrap()).await }, if reconnect.is_some() => {
                c.reconnect_at = None;
                c.connect();
            }
        }
    }
}

fn hex_color(s: &str) -> Option<Color> {
    let h = s.strip_prefix('#')?;
    if h.len() != 6 {
        return None;
    }
    let v = u32::from_str_radix(h, 16).ok()?;
    Some(Color::from_rgb_u8((v >> 16) as u8, (v >> 8) as u8, v as u8))
}

/// Prima lettera del nome, maiuscola (per l'avatar).
fn letter(name: &str) -> SharedString {
    name.chars().next().map(|c| c.to_uppercase().collect::<String>()).unwrap_or_default().into()
}

const DEFAULT_NAME: Color = Color::from_rgb_u8(0xd9, 0xa1, 0x8f);

fn fmt_size(n: i64) -> String {
    if n >= 1 << 20 {
        format!("{:.1} MB", n as f64 / (1 << 20) as f64)
    } else {
        format!("{} KB", (n + 1023) / 1024)
    }
}

fn fmt_day(ts: i64) -> String {
    const DAYS: [&str; 7] = ["lunedì", "martedì", "mercoledì", "giovedì", "venerdì", "sabato", "domenica"];
    const MONTHS: [&str; 12] = [
        "gennaio", "febbraio", "marzo", "aprile", "maggio", "giugno", "luglio", "agosto",
        "settembre", "ottobre", "novembre", "dicembre",
    ];
    match Local.timestamp_opt(ts, 0).single() {
        Some(d) => format!(
            "{} {} {}",
            DAYS[d.weekday().num_days_from_monday() as usize],
            d.day(),
            MONTHS[d.month0() as usize]
        ),
        None => String::new(),
    }
}

impl Client {
    // ---------- interfaccia ----------

    fn with_ui(&self, f: impl FnOnce(&AppWindow) + Send + 'static) {
        let _ = self.ui.upgrade_in_event_loop(move |ui| f(&ui));
    }

    fn init_ui(&self) {
        let server = self.cfg.server.clone();
        let user = self.cfg.username.clone();
        let noise = self.cfg.noise();
        let inp = dev_label(&self.cfg.input_device);
        let out = dev_label(&self.cfg.output_device);
        let sounds = self.cfg.sounds();
        let auto_update = self.cfg.auto_update();
        let version = update::VERSION.unwrap_or("").to_string();
        let share_audio = self.cfg.share_audio();
        let share_mode = self.cfg.share_mode().index();
        self.with_ui(move |ui| {
            ui.set_share_mode(share_mode);
            ui.set_auto_update(auto_update);
            ui.set_version(version.into());
            ui.set_sounds(sounds);
            ui.set_share_audio(share_audio);
            ui.set_share_audio_supported(sysaudio::supported());
            ui.set_share_audio_note(
                if sysaudio::excludes_call() {
                    "quello che senti tu, tranne le voci della chiamata"
                } else {
                    "tutto quello che esce dalle casse, comprese le voci della chiamata (per escluderle serve PipeWire)"
                }
                .into(),
            );
            ui.set_host(server.trim_start_matches("https://").trim_start_matches("http://").into());
            ui.set_server(server.into());
            ui.set_username(user.into());
            ui.set_noise(noise);
            ui.set_input_device(inp.into());
            ui.set_output_device(out.into());
        });
    }

    fn status(&self, text: impl Into<String>, bad: bool) {
        let text: SharedString = text.into().into();
        self.with_ui(move |ui| {
            ui.set_status(text);
            ui.set_status_bad(bad);
        });
    }

    fn me_id(&self) -> i64 {
        self.st.me.as_ref().map(|u| u.id).unwrap_or(-1)
    }

    fn can(&self, bit: i64) -> bool {
        let Some(me) = &self.st.me else { return false };
        if me.is_admin {
            return true;
        }
        let perms = self
            .st
            .members
            .iter()
            .find(|m| m.id == me.id)
            .map(|m| m.perms)
            .unwrap_or(0);
        perms & (bit | P_ADMIN) != 0
    }

    fn member(&self, id: i64) -> Option<&Member> {
        self.st.members.iter().find(|m| m.id == id)
    }

    fn display_name(&self, id: i64, fallback: &str) -> String {
        match self.member(id) {
            Some(m) if !m.display_name.is_empty() => m.display_name.clone(),
            Some(m) => m.username.clone(),
            None => fallback.to_string(),
        }
    }

    /// Colore del ruolo più alto che ne ha uno.
    fn name_color(&self, id: i64) -> Color {
        let Some(m) = self.member(id) else { return DEFAULT_NAME };
        self.st
            .roles
            .iter()
            .filter(|r| m.roles.contains(&r.id) && !r.color.is_empty())
            .max_by_key(|r| r.position)
            .and_then(|r| hex_color(&r.color))
            .unwrap_or(DEFAULT_NAME)
    }

    fn push_channels(&self) {
        let items: Vec<ChanItem> = self
            .st
            .channels
            .iter()
            .map(|c| ChanItem {
                id: c.id as i32,
                name: c.name.clone().into(),
                active: Some(c.id) == self.st.current,
                unread: self.st.unread.contains(&c.id),
            })
            .collect();
        let title = self
            .st
            .channels
            .iter()
            .find(|c| Some(c.id) == self.st.current)
            .map(|c| c.name.clone())
            .unwrap_or_default();
        let can_send = self.can(P_SEND);
        self.with_ui(move |ui| {
            ui.set_channels(ModelRc::new(VecModel::from(items)));
            ui.set_chan_name(title.into());
            ui.set_can_send(can_send);
        });
    }

    fn push_messages(&self, scroll: bool) {
        let me = self.me_id();
        let can_manage = self.can(P_MANAGE_MESSAGES);
        let mut last_day = String::new();
        let mut prev: Option<(i64, i64)> = None; // (autore, ora) del messaggio precedente
        let items: Vec<MsgItem> = self
            .st
            .current
            .and_then(|c| self.st.messages.get(&c))
            .map(|list| {
                list.iter()
                    .map(|m| {
                        let day = fmt_day(m.ts);
                        let show_day = if day != last_day { day.clone() } else { String::new() };
                        last_day = day;
                        let cont = show_day.is_empty()
                            && prev.is_some_and(|(u, t)| u == m.user.id && m.ts - t < 300);
                        prev = Some((m.user.id, m.ts));
                        let author = self.display_name(m.user.id, &m.user.username);
                        MsgItem {
                            id: m.id as i32,
                            uid: m.user.id as i32,
                            letter: letter(&author),
                            author: author.into(),
                            cont,
                            color: self.name_color(m.user.id),
                            time: Local
                                .timestamp_opt(m.ts, 0)
                                .single()
                                .map(|d| d.format("%H:%M").to_string())
                                .unwrap_or_default()
                                .into(),
                            text: m.text.clone().into(),
                            file: m
                                .file
                                .as_ref()
                                .map(|f| format!("{} ({})", f.name, fmt_size(f.size)))
                                .unwrap_or_default()
                                .into(),
                            mine: m.user.id == me,
                            can_delete: can_manage,
                            edited: m.edited.is_some(),
                            day: show_day.into(),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.with_ui(move |ui| {
            ui.set_messages(ModelRc::new(VecModel::from(items)));
            if scroll {
                let w = ui.as_weak();
                // Il layout dell'elenco si aggiorna al prossimo giro: si scorre subito dopo.
                slint::Timer::single_shot(Duration::from_millis(30), move || {
                    if let Some(ui) = w.upgrade() {
                        ui.invoke_scroll_bottom();
                    }
                });
            }
        });
    }

    fn push_members(&self) {
        let mut list: Vec<&Member> = self.st.members.iter().collect();
        list.sort_by_key(|m| (!self.st.online.contains(&m.id), m.username.to_lowercase()));
        let items: Vec<MemberItem> = list
            .into_iter()
            .map(|m| MemberItem {
                id: m.id as i32,
                letter: letter(&self.display_name(m.id, &m.username)),
                name: self.display_name(m.id, &m.username).into(),
                color: self.name_color(m.id),
                online: self.st.online.contains(&m.id),
                bio: m.bio.clone().into(),
            })
            .collect();
        let can_voice = self.can(P_VOICE);
        let can_invite = self.can(P_INVITES);
        let online = self.st.members.iter().filter(|m| self.st.online.contains(&m.id)).count() as i32;
        let me = self.me_id();
        let me_name = self.st.me.as_ref().map(|u| self.display_name(me, &u.username));
        self.with_ui(move |ui| {
            if let Some(n) = me_name {
                ui.set_me_letter(letter(&n));
                ui.set_me_name(n.into());
            }
            ui.set_online_count(online);
            ui.set_members(ModelRc::new(VecModel::from(items)));
            ui.set_can_voice(can_voice);
            ui.set_can_invite(can_invite);
        });
    }

    fn vmember_item(&self, m: &VMember) -> VMemberItem {
        let name = self.display_name(m.id, &m.username);
        VMemberItem {
            id: m.id as i32,
            letter: letter(&name),
            color: self.name_color(m.id),
            name: name.into(),
            me: m.id == self.me_id(),
            muted: m.muted,
            deaf: m.deaf,
            speaking: self.speaking.contains(&m.id),
            cam: m.cam,
            screen: m.screen,
            watching: self.watching.contains(&m.id),
            volume: self.cfg.volumes.get(&m.id).copied().unwrap_or(100),
            stream_volume: self.cfg.stream_volumes.get(&m.id).copied().unwrap_or(100),
            together: self.voice_joined && self.voice_channel == Some(m.channel),
        }
    }

    /// Suono di entrata/uscita: nella chiamata passa dal mixer, fuori apre l'uscita apposta.
    fn play(&self, sound: Sound) {
        if !self.cfg.sounds() {
            return;
        }
        let pcm = sounds::pcm(sound);
        if self.voice.is_some() {
            self.shared.mixer().play_effect(&pcm);
        } else {
            audio::play_standalone(pcm, self.cfg.output_device.clone());
        }
    }

    fn log_audio_stats(&self) {
        for (id, st, target, now) in self.shared.mixer().stats() {
            let (who, what) = if id >= audio::SCREEN_AUDIO {
                (id - audio::SCREEN_AUDIO, "audio della stream")
            } else {
                (id, "voce")
            };
            let name = self.member(who).map(|m| m.username.clone()).unwrap_or_else(|| who.to_string());
            eprintln!(
                "{what} di {name}: buffer {now} ms (obiettivo {target}), pacchetti persi {}, buchi {}, ritardo recuperato {} in silenzio / {} parlando",
                st.lost, st.underruns, st.dropped_quiet, st.dropped_voice
            );
        }
    }

    /// Barra del livello del microfono nelle impostazioni.
    fn update_mic_level(&self) {
        if !self.settings_open {
            return;
        }
        let (level, note) = if let (Some(v), true) = (&self.voice, self.voice_joined) {
            let note = match &v.mic_error {
                Some(e) => format!("il microfono non si è aperto: {e}"),
                None if self.shared.muted.load(Ordering::Relaxed) || self.shared.deaf.load(Ordering::Relaxed) => {
                    "sei muto: riattiva il microfono per vedere il livello".to_string()
                }
                None => "parla: la barra deve muoversi".to_string(),
            };
            (self.shared.my_level(), note)
        } else if let Some(m) = &self.meter {
            let note = match &m.mic_error {
                Some(e) => format!("il microfono non si è aperto: {e}"),
                None => "parla: la barra deve muoversi".to_string(),
            };
            (m.shared.my_level(), note)
        } else {
            (0.0, "apro il microfono...".to_string())
        };
        let bar = audio::level_bar(level);
        self.with_ui(move |ui| {
            ui.set_mic_level(bar);
            ui.set_mic_note(note.into());
        });
    }

    /// Apre (o riapre) la prova del microfono, se servono: impostazioni aperte e fuori chiamata.
    fn restart_meter(&mut self) {
        self.meter = None;
        self.meter_gen += 1;
        if !self.settings_open || self.voice.is_some() {
            return;
        }
        let (gen, ev) = (self.meter_gen, self.ev.clone());
        let (input, output, noise) = (self.cfg.input_device.clone(), self.cfg.output_device.clone(), self.cfg.noise());
        tokio::task::spawn_blocking(move || {
            let _ = ev.send(Ev::Meter(gen, audio::start_meter(input, output, noise)));
        });
    }

    /// Dispositivo cambiato durante la chiamata: si riaprono microfono e altoparlanti subito.
    fn restart_call_audio(&mut self) {
        let Some(session) = self.voice.as_mut() else { return };
        let old = session.take_audio();
        let packets = session.packets();
        let (shared, gen, ev) = (self.shared.clone(), self.voice_gen, self.ev.clone());
        let (input, output) = (self.cfg.input_device.clone(), self.cfg.output_device.clone());
        tokio::task::spawn_blocking(move || {
            drop(old); // prima si chiude il dispositivo vecchio
            let _ = ev.send(Ev::AudioRestarted(gen, audio::start(shared, input, output, packets)));
        });
    }

    fn check_update(&mut self) {
        if !self.cfg.auto_update() || self.update_busy || self.update_done || update::VERSION.is_none() {
            return;
        }
        self.update_busy = true;
        let ev = self.ev.clone();
        tokio::task::spawn_blocking(move || {
            let _ = ev.send(Ev::Update(update::check_and_install()));
        });
    }

    fn push_voice(&self) {
        let me = self.me_id();
        let chans: Vec<(i32, String, bool, Vec<VMemberItem>)> = self
            .st
            .vchannels
            .iter()
            .map(|vc| {
                let members = self
                    .st
                    .vmembers
                    .iter()
                    .filter(|m| m.channel == vc.id)
                    .map(|m| self.vmember_item(m))
                    .collect();
                let joined = self.voice_joined && self.voice_channel == Some(vc.id);
                (vc.id as i32, vc.name.clone(), joined, members)
            })
            .collect();
        let in_voice = self.voice_channel.is_some();
        let muted = self.shared.muted.load(Ordering::Relaxed);
        let deaf = self.shared.deaf.load(Ordering::Relaxed);
        let name = self
            .voice_channel
            .and_then(|id| self.st.vchannels.iter().find(|c| c.id == id))
            .map(|c| c.name.clone())
            .unwrap_or_default();
        let note = if let Some(e) = self.voice.as_ref().and_then(|v| v.mic_error.clone()) {
            format!("senza microfono: {e}")
        } else {
            String::new()
        };
        let ready = self.voice_joined;
        let me_speaking = self.speaking.contains(&me);
        // Riquadri video: webcam di chi l'ha accesa, schermi che stiamo guardando.
        let mut streams = Vec::new();
        if self.voice_joined {
            if self.screen.is_some() {
                streams.push((me, "tu".to_string(), true));
            }
            if self.cam.is_some() {
                streams.push((me, "tu".to_string(), false));
            }
        }
        let (cam_on, screen_on) = (self.cam.is_some(), self.screen.is_some());
        let menu_item = self
            .menu_id
            .and_then(|id| self.st.vmembers.iter().find(|m| m.id == id))
            .map(|m| self.vmember_item(m));
        if let (true, Some(ch)) = (self.voice_joined, self.voice_channel) {
            for m in self.st.vmembers.iter().filter(|m| m.channel == ch && m.id != me) {
                let name = self.display_name(m.id, &m.username);
                if m.screen && self.watching.contains(&m.id) {
                    streams.push((m.id, name.clone(), true));
                }
                if m.cam {
                    streams.push((m.id, name, false));
                }
            }
        }
        self.with_ui(move |ui| {
            let items: Vec<VChanItem> = chans
                .into_iter()
                .map(|(id, name, joined, members)| VChanItem {
                    id,
                    name: name.into(),
                    joined,
                    members: ModelRc::new(VecModel::from(members)),
                })
                .collect();
            ui.set_vchannels(ModelRc::new(VecModel::from(items)));
            ui.set_in_voice(in_voice);
            ui.set_muted(muted);
            ui.set_deaf(deaf);
            ui.set_voice_ready(ready);
            ui.set_voice_name(name.into());
            ui.set_voice_note(note.into());
            ui.set_me_speaking(me_speaking);
            ui.set_cam_on(cam_on);
            ui.set_screen_on(screen_on);
            video::set_streams(streams);
            if let Some(item) = menu_item {
                if ui.get_menu_member().id == item.id {
                    ui.set_menu_member(item);
                }
            }
        });
    }

    fn push_all(&self) {
        self.push_channels();
        self.push_messages(true);
        self.push_members();
        self.push_voice();
    }

    fn update_speaking(&mut self) {
        if !self.voice_joined {
            if !self.speaking.is_empty() {
                self.speaking.clear();
                self.push_voice();
            }
            return;
        }
        const THRESHOLD: f32 = 0.02;
        let mut now: HashSet<i64> = self
            .shared
            .mixer()
            .levels()
            .into_iter()
            // solo le voci: l'audio delle stream cambia di continuo e non è "parlare"
            .filter(|(id, l)| *id >= 0 && *id < audio::SCREEN_AUDIO && *l > THRESHOLD)
            .map(|(id, _)| id)
            .collect();
        if self.shared.my_level() > THRESHOLD {
            now.insert(self.me_id());
        }
        if now != self.speaking {
            self.speaking = now;
            self.push_voice();
        }
    }

    fn update_memory(&self) {
        let text = match memory_stats::memory_stats() {
            Some(m) => format!("memoria usata adesso: {} MB", m.physical_mem / (1024 * 1024)),
            None => String::new(),
        };
        self.with_ui(move |ui| ui.set_memory(text.into()));
    }

    // ---------- WebSocket ----------

    fn send_ws(&self, v: Value) -> bool {
        match &self.ws_out {
            Some(tx) if self.ready => tx.send(v.to_string()).is_ok(),
            _ => false,
        }
    }

    fn connect(&mut self) {
        self.gen += 1;
        self.ready = false;
        let (tx, rx) = unbounded_channel();
        self.ws_out = Some(tx);
        let url = config::ws_url(&self.cfg.server);
        let token = self.cfg.token.clone();
        let gen = self.gen;
        let ev = self.ev.clone();
        let host = self.cfg.server.clone();
        self.status(format!("connessione a {host}..."), false);
        tokio::spawn(ws_task(url, token, gen, ev, rx));
    }

    fn schedule_reconnect(&mut self) {
        self.retry = (self.retry + 1).min(6);
        let secs = 1u64 << self.retry.min(5);
        self.reconnect_at = Some(tokio::time::Instant::now() + Duration::from_secs(secs));
        self.status(format!("disconnesso, riprovo tra {secs} s"), true);
    }

    fn logged_out(&mut self, error: &str) {
        self.stop_voice(false);
        self.gen += 1;
        self.ws_out = None;
        self.ready = false;
        self.reconnect_at = None;
        self.cfg.token.clear();
        self.cfg.save();
        self.st = State::default();
        let error = error.to_string();
        self.with_ui(move |ui| {
            ui.set_busy(false);
            ui.set_error(error.into());
            ui.set_password("".into());
            ui.set_page("login".into());
            ui.set_connected(false);
        });
        self.status("", false);
    }

    fn on_ws(&mut self, text: &str) {
        let Ok(m) = serde_json::from_str::<Value>(text) else { return };
        let t = m.get("t").and_then(|t| t.as_str()).unwrap_or("");
        let parse = |key: &str| m.get(key).cloned().unwrap_or(Value::Null);
        match t {
            "error" => {
                let e = m.get("error").and_then(|e| e.as_str()).unwrap_or("errore");
                if e == "non autenticato" {
                    self.logged_out("Sessione scaduta: accedi di nuovo.");
                }
            }
            "ready" => {
                self.ready = true;
                self.retry = 0;
                self.st.me = serde_json::from_value(parse("user")).ok();
                self.st.ice = ice_servers(&parse("ice"));
                let server = self.cfg.server.clone();
                let who = self.st.me.as_ref().map(|u| u.username.clone()).unwrap_or_default();
                let me_id = self.me_id();
                let account = format!("Connesso come {who} su {server}");
                let host = server
                    .trim_start_matches("https://")
                    .trim_start_matches("http://")
                    .to_string();
                self.with_ui(move |ui| {
                    ui.set_busy(false);
                    ui.set_error("".into());
                    ui.set_password("".into());
                    ui.set_account(account.into());
                    ui.set_host(host.into());
                    ui.set_connected(true);
                    ui.set_me_letter(letter(&who));
                    ui.set_me_id(me_id as i32);
                    ui.set_me_name(who.into());
                    if ui.get_page() == "login" {
                        ui.set_page("chat".into());
                    }
                });
                self.status("connesso", false);
                // Dopo una riconnessione la cronologia potrebbe essere cambiata.
                self.st.messages.clear();
                if let Some(c) = self.st.current {
                    self.send_ws(json!({ "t": "load_history", "channel": c }));
                }
            }
            "channels" => {
                self.st.channels = serde_json::from_value(parse("channels")).unwrap_or_default();
                let exists = self
                    .st
                    .current
                    .is_some_and(|c| self.st.channels.iter().any(|ch| ch.id == c));
                if !exists {
                    self.st.current = None;
                    if let Some(first) = self.st.channels.first().map(|c| c.id) {
                        self.select(first);
                    }
                }
                self.push_channels();
                self.push_messages(false);
            }
            "directory" => {
                self.st.roles = serde_json::from_value(parse("roles")).unwrap_or_default();
                self.st.members = serde_json::from_value(parse("members")).unwrap_or_default();
                self.fetch_avatars();
                self.push_all();
            }
            "presence" => {
                self.st.online = serde_json::from_value::<Vec<i64>>(parse("online"))
                    .unwrap_or_default()
                    .into_iter()
                    .collect();
                self.push_members();
            }
            "history" => {
                let channel = m.get("channel").and_then(|c| c.as_i64()).unwrap_or(-1);
                let list: Vec<Msg> = serde_json::from_value(parse("messages")).unwrap_or_default();
                self.st.messages.insert(channel, list);
                if Some(channel) == self.st.current {
                    self.push_messages(true);
                }
            }
            "message" => {
                let Ok(msg) = serde_json::from_value::<Msg>(parse("message")) else { return };
                let ch = msg.channel;
                let mine = msg.user.id == self.me_id();
                if let Some(list) = self.st.messages.get_mut(&ch) {
                    if !list.iter().any(|x| x.id == msg.id) {
                        list.push(msg);
                    }
                }
                if Some(ch) == self.st.current {
                    self.push_messages(true);
                } else if !mine {
                    self.st.unread.insert(ch);
                    self.push_channels();
                }
            }
            "message_edited" => {
                let Ok(msg) = serde_json::from_value::<Msg>(parse("message")) else { return };
                let ch = msg.channel;
                if let Some(x) = self
                    .st
                    .messages
                    .get_mut(&ch)
                    .and_then(|l| l.iter_mut().find(|x| x.id == msg.id))
                {
                    *x = msg;
                }
                if Some(ch) == self.st.current {
                    self.push_messages(false);
                }
            }
            "message_deleted" => {
                let ch = m.get("channel").and_then(|c| c.as_i64()).unwrap_or(-1);
                let id = m.get("id").and_then(|c| c.as_i64()).unwrap_or(-1);
                if let Some(l) = self.st.messages.get_mut(&ch) {
                    l.retain(|x| x.id != id);
                }
                if Some(ch) == self.st.current {
                    self.push_messages(false);
                }
            }
            "notice" => {
                let e = m.get("error").and_then(|e| e.as_str()).unwrap_or("").to_string();
                self.status(e, true);
            }
            "voice_channels" => {
                self.st.vchannels = serde_json::from_value(parse("channels")).unwrap_or_default();
                self.push_voice();
            }
            "voice_state" => {
                let v = m.get("v").and_then(|v| v.as_u64()).unwrap_or(0);
                if v < self.st.vstate_v {
                    return;
                }
                self.st.vstate_v = v;
                self.st.vmembers = serde_json::from_value(parse("members")).unwrap_or_default();
                // Chi è uscito dal nostro canale: si chiude la sua connessione.
                if let (Some(ch), Some(session)) = (self.voice_channel, &self.voice) {
                    if self.voice_joined {
                        let here: HashSet<i64> = self
                            .st
                            .vmembers
                            .iter()
                            .filter(|m| m.channel == ch)
                            .map(|m| m.id)
                            .collect();
                        for id in self.st.prev_voice.difference(&here) {
                            session.send(VCmd::Remove(*id));
                        }
                        let me = self.me_id();
                        let left = self.st.prev_voice.difference(&here).any(|id| *id != me);
                        let came = here.difference(&self.st.prev_voice).any(|id| *id != me);
                        if came {
                            self.play(Sound::Join);
                        } else if left {
                            self.play(Sound::Leave);
                        }
                    }
                }
                let sharing: HashSet<i64> = self.st.vmembers.iter().filter(|m| m.screen).map(|m| m.id).collect();
                self.watching.retain(|id| sharing.contains(id));
                self.st.remember_voice(self.voice_channel);
                self.push_voice();
            }
            "voice_joined" => {
                self.voice_joined = true;
                self.st.vstate_v = self.st.vstate_v.max(m.get("v").and_then(|v| v.as_u64()).unwrap_or(0));
                if let Some(session) = &self.voice {
                    if let Some(peers) = m.get("peers").and_then(|p| p.as_array()) {
                        for p in peers {
                            if let Some(id) = p.get("id").and_then(|i| i.as_i64()) {
                                session.send(VCmd::Connect(id));
                            }
                        }
                    }
                }
                self.st.remember_voice(self.voice_channel);
                self.send_meta();
                self.play(Sound::Join);
                let note = match &self.voice {
                    Some(v) if v.relayed => "in chiamata (relè TURN disponibile)",
                    _ => "in chiamata",
                };
                self.status(note, false);
                self.push_voice();
            }
            "voice_error" | "voice_kicked" => {
                let e = m
                    .get("error")
                    .or_else(|| m.get("reason"))
                    .and_then(|e| e.as_str())
                    .unwrap_or("uscito dal canale vocale")
                    .to_string();
                self.stop_voice(false);
                self.status(e, true);
            }
            "signal" => {
                let from = m.get("from").and_then(|f| f.as_i64()).unwrap_or(-1);
                if let (Some(session), true) = (&self.voice, self.voice_joined) {
                    session.send(VCmd::Signal { from, data: parse("data") });
                }
            }
            _ => {} // messaggi privati: non ancora nel client nativo
        }
    }

    fn select(&mut self, id: i64) {
        self.st.current = Some(id);
        self.st.unread.remove(&id);
        if !self.st.messages.contains_key(&id) {
            self.send_ws(json!({ "t": "load_history", "channel": id }));
        }
    }

    // ---------- voce ----------

    fn send_meta(&self) {
        let muted = self.shared.muted.load(Ordering::Relaxed);
        let deaf = self.shared.deaf.load(Ordering::Relaxed);
        let (cam, screen) = (self.cam.is_some(), self.screen.is_some());
        self.send_ws(json!({ "t": "voice_meta", "muted": muted || deaf, "deaf": deaf, "cam": cam, "screen": screen }));
    }

    fn stop_voice(&mut self, tell_server: bool) {
        let was_in = self.voice_joined;
        if tell_server && self.voice_joined {
            self.send_ws(json!({ "t": "voice_leave" }));
        }
        self.voice_gen += 1;
        self.cam = None;
        self.screen_audio = None;
        self.screen = None;
        self.voice = None;
        self.voice_channel = None;
        self.voice_joined = false;
        self.speaking.clear();
        self.watching.clear();
        self.shared.mixer().clear();
        self.with_ui(|ui| ui.set_call_view(false));
        if self.settings_open && self.meter.is_none() {
            self.restart_meter();
        }
        if was_in {
            self.play(Sound::Leave);
        }
        self.push_voice();
    }

    fn join_voice(&mut self, channel: i64) {
        if !self.ready || !self.can(P_VOICE) {
            return;
        }
        if self.voice_channel == Some(channel) {
            return;
        }
        self.stop_voice(true);
        // in chiamata il livello del microfono arriva dalla chiamata stessa
        self.meter = None;
        self.meter_gen += 1;
        self.voice_channel = Some(channel);
        self.voice_gen += 1;
        let gen = self.voice_gen;
        let ev = self.ev.clone();
        let (vtx, mut vrx) = unbounded_channel::<VEvent>();
        let ev2 = self.ev.clone();
        tokio::spawn(async move {
            while let Some(e) = vrx.recv().await {
                if ev2.send(Ev::Voice(e)).is_err() {
                    break;
                }
            }
        });
        let ice = self.st.ice.clone();
        let shared = self.shared.clone();
        let input = self.cfg.input_device.clone();
        let output = self.cfg.output_device.clone();
        for (id, vol) in &self.cfg.volumes {
            shared.mixer().set_gain(*id, *vol as f32 / 100.0);
        }
        for (id, vol) in &self.cfg.stream_volumes {
            shared.mixer().set_gain(*id + audio::SCREEN_AUDIO, *vol as f32 / 100.0);
        }
        tokio::spawn(async move {
            let r = voice::start(ice, shared, input, output, vtx, video::sink()).await;
            let _ = ev.send(Ev::VoiceStarted(gen, r));
        });
        self.push_voice();
    }

    /// Scarica le immagini del profilo nuove o cambiate.
    fn fetch_avatars(&mut self) {
        for m in &self.st.members {
            let have = self.avatar_ver.get(&m.id).copied().unwrap_or(0);
            if m.avatar == have {
                continue;
            }
            self.avatar_ver.insert(m.id, m.avatar);
            let (id, ver) = (m.id, m.avatar);
            let ev = self.ev.clone();
            if ver == 0 {
                let _ = ev.send(Ev::Avatar(id, 0, None));
                continue;
            }
            let (server, token) = (self.cfg.server.clone(), self.cfg.token.clone());
            tokio::task::spawn_blocking(move || {
                let buf = api::get_avatar(&server, &token, id, ver)
                    .ok()
                    .and_then(|b| crate::avatars::decode_thumb(&b));
                let _ = ev.send(Ev::Avatar(id, ver, buf));
            });
        }
    }

    /// Mette nei campi del profilo i valori attuali (all'apertura delle impostazioni).
    fn fill_profile(&self) {
        let me = self.me_id();
        let Some(m) = self.member(me) else { return };
        let (name, bio, accent) = (m.display_name.clone(), m.bio.clone(), m.accent.clone());
        self.with_ui(move |ui| {
            ui.set_profile_name(name.into());
            ui.set_profile_bio(bio.into());
            ui.set_profile_accent(accent.into());
            ui.set_profile_note("".into());
        });
    }

    fn toggle_cam(&mut self) {
        if self.cam.take().is_some() {
            self.send_meta();
            self.push_voice();
            return;
        }
        let Some(session) = self.voice.as_ref().filter(|_| self.voice_joined) else {
            self.status("entra in un canale vocale per accendere la webcam", true);
            return;
        };
        let (tx, shared, me, ev, gen) =
            (session.video_tx.clone(), self.shared.clone(), self.me_id(), self.ev.clone(), self.voice_gen);
        self.status("accendo la webcam...", false);
        tokio::task::spawn_blocking(move || {
            let r = media::start_camera(me, shared, tx, video::sink());
            let _ = ev.send(Ev::CamStarted(gen, r));
        });
    }

    fn toggle_screen(&mut self) {
        self.screen_audio = None;
        if self.screen.take().is_some() {
            self.shared.screen_watchers.store(0, Ordering::Relaxed);
            self.send_meta();
            self.push_voice();
            return;
        }
        if !self.voice_joined {
            self.status("entra in un canale vocale per condividere lo schermo", true);
            return;
        }
        self.sources.clear();
        self.with_ui(|ui| {
            ui.set_share_sources(ModelRc::default());
            ui.set_picker_open(true);
        });
        let ev = self.ev.clone();
        tokio::task::spawn_blocking(move || {
            let _ = ev.send(Ev::Sources(media::list_sources()));
        });
    }

    fn share_source(&mut self, i: usize) {
        let Some(src) = self.sources.get(i) else { return };
        let Some(session) = self.voice.as_ref().filter(|_| self.voice_joined) else { return };
        let (tx, shared, me, ev, gen, target) = (
            session.video_tx.clone(),
            self.shared.clone(),
            self.me_id(),
            self.ev.clone(),
            self.voice_gen,
            src.target.clone(),
        );
        let sa_tx = session.screen_audio_tx.clone();
        let with_audio = self.cfg.share_audio() && sysaudio::supported();
        let mode = self.cfg.share_mode();
        self.status("avvio la condivisione...", false);
        tokio::task::spawn_blocking(move || {
            let r = media::start_screen(me, target, mode, shared.clone(), tx, video::sink());
            let a = (with_audio && r.is_ok()).then(|| sysaudio::start(shared, sa_tx));
            let _ = ev.send(Ev::ScreenStarted(gen, r, a));
        });
    }

    /// Il browser manda lo schermo solo a chi lo sta guardando: glielo diciamo noi.
    fn set_watch(&mut self, id: i64, on: bool) {
        if !self.voice_joined {
            return;
        }
        if on {
            self.watching.insert(id);
        } else {
            self.watching.remove(&id);
        }
        self.send_ws(json!({ "t": "signal", "to": id, "data": { "watch": on } }));
        self.push_voice();
    }

    // ---------- azioni ----------

    fn on_cmd(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Login {
                server,
                username,
                password,
                invite,
                register,
            } => {
                let server = config::normalize_server(&server);
                if server.len() < 10 || username.trim().is_empty() || password.is_empty() {
                    self.with_ui(|ui| ui.set_error("Compila server, nome utente e password.".into()));
                    return;
                }
                self.with_ui(|ui| {
                    ui.set_busy(true);
                    ui.set_error("".into());
                });
                let ev = self.ev.clone();
                let user = username.trim().to_string();
                tokio::task::spawn_blocking(move || {
                    let invite = invite.trim();
                    let invite = (!invite.is_empty()).then_some(invite);
                    let r = api::auth(&server, &user, &password, invite, register);
                    let _ = ev.send(Ev::Auth(r, server, user));
                });
            }
            Cmd::Logout => {
                let (server, token) = (self.cfg.server.clone(), self.cfg.token.clone());
                tokio::task::spawn_blocking(move || api::logout(&server, &token));
                self.logged_out("");
            }
            Cmd::SelectChannel(id) => {
                self.select(id);
                self.push_channels();
                self.push_messages(true);
            }
            Cmd::Send(text) => {
                let text = text.trim().to_string();
                if let (false, Some(ch)) = (text.is_empty(), self.st.current) {
                    if !self.send_ws(json!({ "t": "send", "channel": ch, "text": text })) {
                        self.status("non connesso: messaggio non inviato", true);
                    }
                }
            }
            Cmd::Edit(id, text) => {
                let text = text.trim().to_string();
                if !text.is_empty() {
                    self.send_ws(json!({ "t": "edit", "id": id, "text": text }));
                }
            }
            Cmd::Delete(id) => {
                self.send_ws(json!({ "t": "delete", "id": id }));
            }
            Cmd::VoiceJoin(id) => self.join_voice(id),
            Cmd::VoiceLeave => {
                self.stop_voice(true);
                self.status("uscito dalla chiamata", false);
            }
            Cmd::ToggleMute => {
                let deaf = self.shared.deaf.load(Ordering::Relaxed);
                if deaf {
                    // Come su Discord: riattivare il microfono riattiva anche le cuffie.
                    self.shared.deaf.store(false, Ordering::Relaxed);
                    self.shared.muted.store(false, Ordering::Relaxed);
                } else {
                    self.shared.muted.fetch_xor(true, Ordering::Relaxed);
                }
                self.send_meta();
                self.push_voice();
            }
            Cmd::ToggleDeaf => {
                self.shared.deaf.fetch_xor(true, Ordering::Relaxed);
                self.send_meta();
                self.push_voice();
            }
            Cmd::ToggleNoise => {
                let on = !self.shared.noise.fetch_xor(true, Ordering::Relaxed);
                self.cfg.noise = Some(on);
                self.cfg.save();
                self.with_ui(move |ui| ui.set_noise(on));
            }
            Cmd::PeerVolume(id, v, stream) => {
                let v = v.clamp(0, 200);
                let map = if stream { &mut self.cfg.stream_volumes } else { &mut self.cfg.volumes };
                if map.get(&id).copied().unwrap_or(100) == v {
                    return;
                }
                if v == 100 {
                    map.remove(&id);
                } else {
                    map.insert(id, v);
                }
                self.cfg_dirty = true;
                let key = if stream { id + audio::SCREEN_AUDIO } else { id };
                self.shared.mixer().set_gain(key, v as f32 / 100.0);
                self.push_voice();
            }
            Cmd::MenuOpened(id) => self.menu_id = Some(id),
            Cmd::TileMenu(id, x, y) => {
                let Some(m) = self.st.vmembers.iter().find(|m| m.id == id && id != self.me_id()) else { return };
                let item = self.vmember_item(m);
                self.with_ui(move |ui| ui.invoke_open_member_menu(item, x, y));
            }
            Cmd::ToggleSounds => {
                let on = !self.cfg.sounds();
                self.cfg.sounds = Some(on);
                self.cfg.save();
                self.with_ui(move |ui| ui.set_sounds(on));
            }
            Cmd::ToggleShareAudio => {
                let on = !self.cfg.share_audio();
                self.cfg.share_audio = Some(on);
                self.cfg.save();
                self.with_ui(move |ui| ui.set_share_audio(on));
                // anche a condivisione già partita
                if self.screen.is_some() {
                    self.screen_audio = None;
                    if on {
                        if let Some(session) = self.voice.as_ref() {
                            let (shared, tx, ev, gen) =
                                (self.shared.clone(), session.screen_audio_tx.clone(), self.ev.clone(), self.voice_gen);
                            tokio::task::spawn_blocking(move || {
                                let _ = ev.send(Ev::ScreenAudio(gen, sysaudio::start(shared, tx)));
                            });
                        }
                    }
                }
            }
            Cmd::SetShareMode(i) => {
                self.cfg.share_mode = Some(i.clamp(0, 2));
                self.cfg.save();
                self.with_ui(move |ui| ui.set_share_mode(i.clamp(0, 2)));
            }
            Cmd::ToggleAutoUpdate => {
                let on = !self.cfg.auto_update();
                self.cfg.auto_update = Some(on);
                self.cfg.save();
                self.with_ui(move |ui| ui.set_auto_update(on));
                self.check_update();
            }
            Cmd::OpenUpdatePage => open_url(&self.update_page),
            Cmd::SaveZoom(z) => {
                self.cfg.zoom = Some(z);
                self.cfg_dirty = true;
            }
            Cmd::ListDevices(input) => {
                self.dev_options.clear();
                self.with_ui(|ui| {
                    ui.set_device_options(ModelRc::default());
                    ui.set_device_current(-1);
                });
                let ev = self.ev.clone();
                tokio::task::spawn_blocking(move || {
                    let list = if input { audio::list_inputs() } else { audio::list_outputs() };
                    let _ = ev.send(Ev::Devices(input, list));
                });
            }
            Cmd::PickDevice(input, i) => {
                let Some(name) = self.dev_options.get(i.max(0) as usize).cloned() else { return };
                let label = dev_label(&name);
                if input {
                    self.cfg.input_device = name;
                    self.with_ui(move |ui| ui.set_input_device(label.into()));
                } else {
                    self.cfg.output_device = name;
                    self.with_ui(move |ui| ui.set_output_device(label.into()));
                }
                self.cfg.save();
                if self.voice.is_some() {
                    self.restart_call_audio();
                } else {
                    self.restart_meter();
                }
            }
            Cmd::SettingsOpen(open) => {
                self.settings_open = open;
                self.restart_meter();
            }
            Cmd::Watch(id, on) => self.set_watch(id, on),
            Cmd::ToggleCam => self.toggle_cam(),
            Cmd::ToggleScreen => self.toggle_screen(),
            Cmd::ShareSource(i) => self.share_source(i),
            Cmd::OpenSettings => self.fill_profile(),
            Cmd::SaveProfile { name, bio, accent } => {
                let ok = self.send_ws(json!({
                    "t": "profile_update",
                    "display_name": name.trim(),
                    "bio": bio.trim(),
                    "accent": accent,
                }));
                let note = if ok { "salvato" } else { "non connesso: riprova" };
                self.with_ui(move |ui| ui.set_profile_note(note.into()));
            }
            Cmd::SetAvatar(path) => {
                let (server, token) = (self.cfg.server.clone(), self.cfg.token.clone());
                let ev = self.ev.clone();
                self.with_ui(|ui| ui.set_profile_note("carico l'immagine...".into()));
                tokio::task::spawn_blocking(move || {
                    let r = crate::avatars::prepare_upload(&path)
                        .and_then(|jpeg| api::set_avatar(&server, &token, jpeg));
                    let note = match r {
                        Ok(()) => "immagine aggiornata".to_string(),
                        Err(e) => e,
                    };
                    let _ = ev.send(Ev::ProfileNote(note));
                });
            }
            Cmd::ClearAvatar => {
                let (server, token) = (self.cfg.server.clone(), self.cfg.token.clone());
                let ev = self.ev.clone();
                tokio::task::spawn_blocking(move || {
                    let note = match api::clear_avatar(&server, &token) {
                        Ok(()) => "immagine tolta".to_string(),
                        Err(e) => e,
                    };
                    let _ = ev.send(Ev::ProfileNote(note));
                });
            }
            Cmd::CreateInvite => {
                let (server, token) = (self.cfg.server.clone(), self.cfg.token.clone());
                let ev = self.ev.clone();
                tokio::task::spawn_blocking(move || {
                    let _ = ev.send(Ev::Invite(api::create_invite(&server, &token)));
                });
            }
        }
    }

    fn on_ev(&mut self, ev: Ev) {
        match ev {
            Ev::WsText(gen, text) if gen == self.gen => self.on_ws(&text),
            Ev::WsClosed(gen) if gen == self.gen => {
                let was_ready = self.ready;
                self.ready = false;
                self.ws_out = None;
                self.with_ui(|ui| ui.set_connected(false));
                // Il server ci toglie dalla chiamata quando cade la connessione.
                if self.voice_channel.is_some() {
                    self.stop_voice(false);
                }
                if self.cfg.token.is_empty() {
                    return;
                }
                if !was_ready && self.st.me.is_none() {
                    self.with_ui(|ui| ui.set_busy(false));
                }
                self.schedule_reconnect();
            }
            Ev::WsText(..) | Ev::WsClosed(_) => {}
            Ev::Auth(r, server, username) => match r {
                Ok(res) => {
                    self.cfg.server = server;
                    self.cfg.username = username;
                    self.cfg.token = res.token;
                    self.cfg.save();
                    self.retry = 0;
                    self.connect();
                }
                Err(e) => self.with_ui(move |ui| {
                    ui.set_busy(false);
                    ui.set_error(e.into());
                }),
            },
            Ev::VoiceStarted(gen, r) => {
                if gen != self.voice_gen {
                    return; // nel frattempo si è usciti o cambiato canale
                }
                match r {
                    Ok(session) => {
                        self.voice = Some(session);
                        let ch = self.voice_channel.unwrap_or(-1);
                        if !self.send_ws(json!({ "t": "voice_join", "channel": ch })) {
                            self.stop_voice(false);
                        }
                    }
                    Err(e) => {
                        self.voice_channel = None;
                        self.status(format!("audio non disponibile: {e}"), true);
                    }
                }
                self.push_voice();
            }
            Ev::Voice(VEvent::Signal { to, data }) => {
                self.send_ws(json!({ "t": "signal", "to": to, "data": data }));
            }
            Ev::Invite(r) => match r {
                Ok(code) => self.with_ui(move |ui| ui.set_invite_code(code.into())),
                Err(e) => self.status(e, true),
            },
            Ev::Avatar(id, ver, buf) => {
                if self.avatar_ver.get(&id).copied().unwrap_or(0) != ver {
                    return; // nel frattempo è cambiata di nuovo
                }
                self.with_ui(move |ui| {
                    match buf {
                        Some(b) => crate::avatars::put(id, b),
                        None => crate::avatars::remove(id),
                    }
                    let g = ui.global::<crate::Avatars>();
                    g.set_version(g.get_version() + 1);
                });
            }
            Ev::Sources(list) => {
                let items: Vec<crate::ShareSource> = list
                    .iter()
                    .enumerate()
                    .map(|(i, s)| crate::ShareSource {
                        index: i as i32,
                        name: s.name.clone().into(),
                        screen: matches!(s.target, media::Target::Monitor(_)),
                    })
                    .collect();
                self.sources = list;
                self.with_ui(move |ui| ui.set_share_sources(ModelRc::new(VecModel::from(items))));
            }
            Ev::CamStarted(gen, r) if gen != self.voice_gen => drop(r),
            Ev::ScreenStarted(gen, r, a) if gen != self.voice_gen => drop((r, a)),
            Ev::ScreenAudio(gen, a) => {
                if gen == self.voice_gen && self.screen.is_some() {
                    match a {
                        Ok(a) => self.screen_audio = Some(a),
                        Err(e) => self.status(e, true),
                    }
                }
            }
            Ev::CamStarted(_, r) => match r {
                Ok(c) => {
                    self.cam = Some(c);
                    self.status("webcam accesa", false);
                    self.send_meta();
                    self.push_voice();
                }
                Err(e) => self.status(e, true),
            },
            Ev::ScreenStarted(_, r, a) => match r {
                Ok(c) => {
                    self.screen = Some(c);
                    match a {
                        Some(Ok(a)) => {
                            self.screen_audio = Some(a);
                            self.status("stai condividendo schermo e audio", false);
                        }
                        Some(Err(e)) => self.status(format!("schermo condiviso, audio no: {e}"), true),
                        None => self.status("stai condividendo lo schermo", false),
                    }
                    self.send_meta();
                    self.push_voice();
                }
                Err(e) => self.status(e, true),
            },
            Ev::Update(r) => {
                self.update_busy = false;
                match r {
                    Ok(update::Found::UpToDate) => {}
                    Ok(update::Found::Installed(v)) => {
                        self.update_done = true;
                        self.with_ui(move |ui| ui.set_update_ready(v.into()));
                    }
                    Ok(update::Found::Manual { version, page }) => {
                        self.update_page = page;
                        self.with_ui(move |ui| ui.set_update_manual(version.into()));
                    }
                    Err(e) => eprintln!("{e}"),
                }
            }
            Ev::ProfileNote(note) => self.with_ui(move |ui| ui.set_profile_note(note.into())),
            Ev::AudioRestarted(gen, r) => {
                if gen != self.voice_gen {
                    return; // nel frattempo si è usciti dalla chiamata
                }
                match (r, self.voice.as_mut()) {
                    (Ok(a), Some(session)) => {
                        let msg = match &a.mic_error {
                            Some(e) => (format!("il microfono non si è aperto: {e}"), true),
                            None => ("dispositivi cambiati".to_string(), false),
                        };
                        session.set_audio(a);
                        self.status(msg.0, msg.1);
                    }
                    (Err(e), _) => self.status(format!("audio non disponibile: {e}"), true),
                    _ => {}
                }
                self.push_voice();
            }
            Ev::Meter(gen, r) => {
                if gen != self.meter_gen {
                    return;
                }
                match r {
                    Ok(m) => self.meter = Some(m),
                    Err(e) => {
                        let note = format!("audio non disponibile: {e}");
                        self.with_ui(move |ui| ui.set_mic_note(note.into()));
                    }
                }
            }
            Ev::Devices(input, list) => {
                let current = if input { self.cfg.input_device.clone() } else { self.cfg.output_device.clone() };
                // posizione 0 = predefinito di sistema
                let mut options = vec![String::new()];
                options.extend(list);
                // quello scelto in passato ma ora scollegato resta nell'elenco
                let missing = !options.contains(&current);
                if missing {
                    options.push(current.clone());
                }
                let pos = options.iter().position(|n| *n == current).unwrap_or(0) as i32;
                let labels: Vec<SharedString> = options
                    .iter()
                    .map(|n| {
                        let mut l = dev_label(n);
                        if missing && *n == current {
                            l.push_str(" (non collegato)");
                        }
                        l.into()
                    })
                    .collect();
                self.dev_options = options;
                self.with_ui(move |ui| {
                    ui.set_device_options(ModelRc::new(VecModel::from(labels)));
                    ui.set_device_current(pos);
                });
            }
        }
    }
}

impl State {
    fn remember_voice(&mut self, ch: Option<i64>) {
        self.prev_voice = match ch {
            Some(ch) => self.vmembers.iter().filter(|m| m.channel == ch).map(|m| m.id).collect(),
            None => HashSet::new(),
        };
    }
}

/// Apre un indirizzo nel browser predefinito.
fn open_url(url: &str) {
    if !url.starts_with("https://") {
        return;
    }
    #[cfg(windows)]
    let r = std::process::Command::new("explorer").arg(url).spawn();
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg(url).spawn();
    #[cfg(not(any(windows, target_os = "macos")))]
    let r = std::process::Command::new("xdg-open").arg(url).spawn();
    if let Err(e) = r {
        eprintln!("impossibile aprire il browser: {e}");
    }
}

fn dev_label(name: &str) -> String {
    if name.is_empty() {
        "predefinito di sistema".into()
    } else {
        name.into()
    }
}

/// Dal formato dei browser (`[{urls, username, credential}]`) ai server ICE del client.
fn ice_servers(v: &Value) -> Vec<voice::IceServer> {
    let mut out = Vec::new();
    for s in v.as_array().into_iter().flatten() {
        let urls: Vec<String> = match s.get("urls") {
            Some(Value::String(u)) => vec![u.clone()],
            Some(Value::Array(a)) => a.iter().filter_map(|u| u.as_str().map(str::to_string)).collect(),
            _ => continue,
        };
        let text = |k: &str| s.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
        out.push(voice::IceServer { urls, username: text("username"), credential: text("credential") });
    }
    if out.is_empty() {
        out.push(voice::IceServer { urls: vec!["stun:stun.l.google.com:19302".into()], ..Default::default() });
    }
    out
}

async fn ws_task(
    url: String,
    token: String,
    gen: u64,
    ev: UnboundedSender<Ev>,
    mut out: UnboundedReceiver<String>,
) {
    let stream = match tokio::time::timeout(
        Duration::from_secs(15),
        tokio_tungstenite::connect_async(url.as_str()),
    )
    .await
    {
        Ok(Ok((s, _))) => s,
        Ok(Err(e)) => {
            eprintln!("websocket: {e}");
            let _ = ev.send(Ev::WsClosed(gen));
            return;
        }
        Err(_) => {
            let _ = ev.send(Ev::WsClosed(gen));
            return;
        }
    };
    let (mut w, mut r) = stream.split();
    let auth = json!({ "t": "auth", "token": token }).to_string();
    if w.send(Message::Text(auth.into())).await.is_err() {
        let _ = ev.send(Ev::WsClosed(gen));
        return;
    }
    // Un ping ogni tanto tiene viva la connessione attraverso proxy e router.
    let mut ping = tokio::time::interval(Duration::from_secs(25));
    ping.tick().await;
    loop {
        tokio::select! {
            m = r.next() => match m {
                Some(Ok(Message::Text(t))) => {
                    if ev.send(Ev::WsText(gen, t.to_string())).is_err() { break; }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(_)) => {}
            },
            o = out.recv() => match o {
                Some(s) => if w.send(Message::Text(s.into())).await.is_err() { break; },
                None => { let _ = w.close().await; break; }
            },
            _ = ping.tick() => {
                if w.send(Message::Ping(Vec::new().into())).await.is_err() { break; }
            }
        }
    }
    let _ = ev.send(Ev::WsClosed(gen));
}
