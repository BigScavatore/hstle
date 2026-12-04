//! Chiamata vocale: una connessione WebRTC (str0m) per ogni persona del canale, tutte su
//! un'unica porta UDP. Parla lo stesso "dialetto" del client web di Hstle:
//!
//! - chi entra nel canale manda l'offerta a chi c'è già (`voice_joined.peers`);
//! - ogni connessione ha quattro corsie fisse, in quest'ordine: microfono, camera,
//!   schermo, audio dello schermo;
//! - i messaggi di segnalazione sono `{sdp, session}`, `{candidate}` e `{watch}`.
//!
//! Manda voce, webcam e schermo (lo schermo solo a chi lo guarda); riceve voce, webcam,
//! schermo e audio dello schermo. Il video è solo H.264 baseline.

use crate::audio::{self, Shared};
use crate::media::VideoOut;
use crate::video::{self, FrameSink};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::Ordering;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::time::{Duration, Instant};
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::format::Codec;
use str0m::media::{Direction, Frequency, KeyframeRequestKind, MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

pub enum VCmd {
    /// Offerta verso chi era già nel canale.
    Connect(i64),
    Signal { from: i64, data: Value },
    Remove(i64),
}

pub enum VEvent {
    Signal { to: i64, data: Value },
}

/// Un server ICE come arriva dal server di Hstle (`HSTLE_ICE`): STUN o TURN.
#[derive(Clone, Default, Debug)]
pub struct IceServer {
    pub urls: Vec<String>,
    pub username: String,
    pub credential: String,
}

pub struct Session {
    cmd: UnboundedSender<VCmd>,
    /// Fotogrammi codificati di webcam e schermo da mandare.
    pub video_tx: UnboundedSender<VideoOut>,
    /// Pacchetti Opus dell'audio del computer (condivisione schermo), solo per chi guarda.
    pub screen_audio_tx: UnboundedSender<Vec<u8>>,
    task: tokio::task::JoinHandle<()>,
    /// Microfono e altoparlanti: si possono riaprire (cambio di dispositivo durante la chiamata).
    audio: Option<audio::Audio>,
    /// Dove il microfono manda i pacchetti Opus (resta lo stesso quando si riapre l'audio).
    packets: UnboundedSender<Vec<u8>>,
    pub has_mic: bool,
    pub mic_error: Option<String>,
    /// C'è un relè TURN (per le connessioni che non riescono a passare direttamente).
    pub relayed: bool,
}

impl Session {
    pub fn send(&self, c: VCmd) {
        let _ = self.cmd.send(c);
    }

    /// Toglie microfono e altoparlanti attuali (per riaprirli con altri dispositivi).
    pub fn take_audio(&mut self) -> Option<audio::Audio> {
        self.audio.take()
    }

    pub fn packets(&self) -> UnboundedSender<Vec<u8>> {
        self.packets.clone()
    }

    pub fn set_audio(&mut self, a: audio::Audio) {
        self.has_mic = a.has_mic;
        self.mic_error = a.mic_error.clone();
        self.audio = Some(a);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Apre microfono, altoparlanti e porta UDP, poi avvia il ciclo WebRTC.
pub async fn start(
    ice: Vec<IceServer>,
    shared: Arc<Shared>,
    input: String,
    output: String,
    events: UnboundedSender<VEvent>,
    sink: FrameSink,
) -> Result<Session, String> {
    // STUN e TURN in parallelo: il relè può metterci un attimo.
    let stun_urls: Vec<String> = ice.iter().flat_map(|s| s.urls.iter().cloned()).collect();
    let gathering = tokio::task::spawn_blocking(move || gather(&stun_urls));
    let relay = tokio::time::timeout(Duration::from_secs(4), Relay::open(&ice))
        .await
        .ok()
        .flatten();
    let (sock, host, srflx) = gathering.await.map_err(|e| e.to_string())??;
    let (pkt_tx, pkt_rx) = unbounded_channel::<Vec<u8>>();
    let sh = shared.clone();
    let packets = pkt_tx.clone();
    let audio = tokio::task::spawn_blocking(move || audio::start(sh, input, output, pkt_tx))
        .await
        .map_err(|e| e.to_string())??;
    let has_mic = audio.has_mic;
    let mic_error = audio.mic_error.clone();
    let relayed = relay.is_some();
    let h = spawn_engine(sock, host, srflx, relay, false, shared, events, sink, pkt_rx)?;
    Ok(Session {
        cmd: h.cmd,
        video_tx: h.video,
        screen_audio_tx: h.screen_audio,
        task: h.task,
        audio: Some(audio),
        packets,
        has_mic,
        mic_error,
        relayed,
    })
}

struct EngineHandles {
    cmd: UnboundedSender<VCmd>,
    video: UnboundedSender<VideoOut>,
    screen_audio: UnboundedSender<Vec<u8>>,
    task: tokio::task::JoinHandle<()>,
}

/// Avvia il ciclo WebRTC su una porta UDP già aperta (separato dall'audio per i test).
#[allow(clippy::too_many_arguments)]
fn spawn_engine(
    sock: UdpSocket,
    host: SocketAddr,
    srflx: Option<SocketAddr>,
    relay: Option<Relay>,
    relay_only: bool,
    shared: Arc<Shared>,
    events: UnboundedSender<VEvent>,
    sink: FrameSink,
    pkt_rx: UnboundedReceiver<Vec<u8>>,
) -> Result<EngineHandles, String> {
    sock.set_nonblocking(true).map_err(|e| e.to_string())?;
    let sock = tokio::net::UdpSocket::from_std(sock).map_err(|e| e.to_string())?;
    let (cmd_tx, cmd_rx) = unbounded_channel();
    let (video_tx, video_rx) = unbounded_channel::<VideoOut>();
    let (sa_tx, sa_rx) = unbounded_channel::<Vec<u8>>();
    let (relay, relay_rx) = match relay {
        Some(mut r) => {
            let rx = r.incoming.take();
            (Some(r), rx)
        }
        None => (None, None),
    };
    let mut engine = Engine {
        net: Net { sock, relay },
        host,
        srflx,
        relay_only,
        shared,
        events,
        sink,
        peers: HashMap::new(),
        early_ice: HashMap::new(),
        rtp_time: 0,
        sa_time: 0,
    };
    let task = tokio::spawn(async move { engine.run(cmd_rx, pkt_rx, video_rx, sa_rx, relay_rx).await });
    Ok(EngineHandles {
        cmd: cmd_tx,
        video: video_tx,
        screen_audio: sa_tx,
        task,
    })
}

// ---------- raccolta degli indirizzi (ICE) ----------

/// Indirizzo IP locale usato per uscire su Internet (nessun pacchetto viene inviato).
fn local_ip() -> std::net::IpAddr {
    UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("8.8.8.8:80")?;
            s.local_addr()
        })
        .map(|a| a.ip())
        .unwrap_or([127, 0, 0, 1].into())
}

/// Apre la porta UDP e chiede ai server STUN come ci vede Internet (indirizzo pubblico).
fn gather(ice_urls: &[String]) -> Result<(UdpSocket, SocketAddr, Option<SocketAddr>), String> {
    let sock = UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("porta UDP: {e}"))?;
    let port = sock.local_addr().map_err(|e| e.to_string())?.port();
    let host = SocketAddr::new(local_ip(), port);
    let mut srflx = None;
    // Anche un server TURN risponde alle richieste STUN: se c'è solo quello, va bene lo stesso.
    let mut targets: Vec<&str> = ice_urls.iter().filter(|u| u.starts_with("stun:")).map(|u| u.as_str()).collect();
    targets.extend(ice_urls.iter().filter(|u| u.starts_with("turn:")).map(|u| u.as_str()));
    for url in targets.into_iter().take(4) {
        let Some((target, _)) = parse_ice_url(url) else { continue };
        let Some(addr) = target
            .to_socket_addrs()
            .ok()
            .and_then(|mut it| it.find(|a| a.is_ipv4()))
        else {
            continue;
        };
        if let Some(mapped) = stun_binding(&sock, addr) {
            srflx = Some(mapped);
            break;
        }
    }
    Ok((sock, host, srflx))
}

/// "stun:host:porta", "turn:host:porta?transport=udp" -> ("host:porta", udp?).
/// Le porte mancanti diventano 3478; "turns:" (TLS) e TURN su TCP non si usano.
fn parse_ice_url(url: &str) -> Option<(String, bool)> {
    let (scheme, rest) = url.split_once(':')?;
    if scheme != "stun" && scheme != "turn" {
        return None;
    }
    let (addr, query) = match rest.split_once('?') {
        Some((a, q)) => (a, q),
        None => (rest, ""),
    };
    let udp = !query.contains("transport=tcp");
    let addr = addr.trim_start_matches("//");
    if addr.is_empty() {
        return None;
    }
    let has_port = match addr.rfind(']') {
        Some(i) => addr[i..].contains(':'),
        None => addr.contains(':'),
    };
    Some((if has_port { addr.to_string() } else { format!("{addr}:3478") }, udp))
}

/// Richiesta STUN "binding" (RFC 5389): la risposta contiene il nostro indirizzo pubblico.
fn stun_binding(sock: &UdpSocket, server: SocketAddr) -> Option<SocketAddr> {
    let mut req = [0u8; 20];
    req[0..2].copy_from_slice(&0x0001u16.to_be_bytes());
    req[4..8].copy_from_slice(&0x2112A442u32.to_be_bytes());
    let tid: [u8; 12] = std::array::from_fn(|_| fastrand::u8(..));
    req[8..20].copy_from_slice(&tid);
    sock.set_read_timeout(Some(Duration::from_millis(700))).ok()?;
    for _ in 0..2 {
        sock.send_to(&req, server).ok()?;
        let mut buf = [0u8; 512];
        let deadline = Instant::now() + Duration::from_millis(700);
        while Instant::now() < deadline {
            let Ok((n, from)) = sock.recv_from(&mut buf) else { break };
            if from != server || n < 20 || buf[8..20] != tid {
                continue;
            }
            return parse_xor_mapped(&buf[..n]);
        }
    }
    None
}

fn parse_xor_mapped(msg: &[u8]) -> Option<SocketAddr> {
    let mut i = 20;
    while i + 4 <= msg.len() {
        let typ = u16::from_be_bytes([msg[i], msg[i + 1]]);
        let len = u16::from_be_bytes([msg[i + 2], msg[i + 3]]) as usize;
        let v = msg.get(i + 4..i + 4 + len)?;
        if typ == 0x0020 && len >= 8 && v[1] == 0x01 {
            let port = u16::from_be_bytes([v[2], v[3]]) ^ 0x2112;
            let ip = [v[4] ^ 0x21, v[5] ^ 0x12, v[6] ^ 0xA4, v[7] ^ 0x42];
            return Some(SocketAddr::from((ip, port)));
        }
        i += 4 + len.div_ceil(4) * 4;
    }
    None
}

// ---------- relè TURN ----------

/// Un indirizzo preso in prestito da un server TURN: chi non riesce a raggiungerci
/// direttamente manda lì, e il server ci inoltra i pacchetti (e viceversa).
/// È quello che fa il browser quando il server di Hstle ha un TURN in `HSTLE_ICE`.
struct Relay {
    /// Indirizzo del relè, da dare agli altri come candidato "relay".
    addr: SocketAddr,
    /// Pacchetti da spedire attraverso il relè: (dati, destinatario).
    out: UnboundedSender<(Vec<u8>, SocketAddr)>,
    /// Pacchetti arrivati dal relè: (dati, mittente). Lo prende il motore.
    incoming: Option<UnboundedReceiver<(Vec<u8>, SocketAddr)>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    client: Option<turn::client::Client>,
}

impl Relay {
    async fn open(ice: &[IceServer]) -> Option<Relay> {
        for server in ice {
            if server.username.is_empty() {
                continue;
            }
            for url in &server.urls {
                if !url.starts_with("turn:") {
                    continue;
                }
                let Some((addr, true)) = parse_ice_url(url) else { continue };
                match Self::open_one(&addr, server).await {
                    Ok(r) => return Some(r),
                    Err(e) => eprintln!("TURN {addr}: {e}"),
                }
            }
        }
        None
    }

    async fn open_one(addr: &str, server: &IceServer) -> Result<Relay, String> {
        use webrtc_util::Conn;
        let target = tokio::net::lookup_host(addr)
            .await
            .map_err(|e| e.to_string())?
            .find(|a| a.is_ipv4())
            .ok_or("indirizzo non trovato")?;
        let sock = tokio::net::UdpSocket::bind("0.0.0.0:0").await.map_err(|e| e.to_string())?;
        let cfg = turn::client::ClientConfig {
            stun_serv_addr: target.to_string(),
            turn_serv_addr: target.to_string(),
            username: server.username.clone(),
            password: server.credential.clone(),
            realm: String::new(),
            software: String::new(),
            rto_in_ms: 0,
            conn: Arc::new(sock),
            vnet: None,
        };
        let client = turn::client::Client::new(cfg).await.map_err(|e| e.to_string())?;
        client.listen().await.map_err(|e| e.to_string())?;
        let conn = match client.allocate().await {
            Ok(c) => Arc::new(c),
            Err(e) => {
                let _ = client.close().await;
                return Err(e.to_string());
            }
        };
        let relay_addr = conn.local_addr().map_err(|e| e.to_string())?;
        let (out_tx, mut out_rx) = unbounded_channel::<(Vec<u8>, SocketAddr)>();
        let (in_tx, in_rx) = unbounded_channel::<(Vec<u8>, SocketAddr)>();
        let c1 = conn.clone();
        let sender = tokio::spawn(async move {
            while let Some((data, to)) = out_rx.recv().await {
                let _ = c1.send_to(&data, to).await;
            }
        });
        let c2 = conn;
        let receiver = tokio::spawn(async move {
            let mut buf = vec![0u8; 2000];
            while let Ok((n, from)) = c2.recv_from(&mut buf).await {
                if in_tx.send((buf[..n].to_vec(), from)).is_err() {
                    break;
                }
            }
        });
        Ok(Relay {
            addr: relay_addr,
            out: out_tx,
            incoming: Some(in_rx),
            tasks: vec![sender, receiver],
            client: Some(client),
        })
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
        // Libera subito il relè sul server (altrimenti scade da solo dopo qualche minuto).
        if let (Some(client), Ok(rt)) = (self.client.take(), tokio::runtime::Handle::try_current()) {
            rt.spawn(async move {
                let _ = client.close().await;
            });
        }
    }
}

/// Dove escono i pacchetti: la porta UDP diretta o il relè TURN.
struct Net {
    sock: tokio::net::UdpSocket,
    relay: Option<Relay>,
}

impl Net {
    fn send(&self, source: SocketAddr, to: SocketAddr, data: &[u8]) {
        match &self.relay {
            Some(r) if source == r.addr => {
                let _ = r.out.send((data.to_vec(), to));
            }
            _ => {
                let _ = self.sock.try_send_to(data, to);
            }
        }
    }
}

// ---------- connessioni ----------

struct Peer {
    rtc: Rtc,
    session: String,
    offerer: bool,
    pending: Option<SdpPendingOffer>,
    has_remote: bool,
    /// Le corsie in ordine: 0 microfono, 1 webcam, 2 schermo, 3 audio dello schermo.
    lanes: Vec<Mid>,
    mic: Option<Mid>,
    pt: Option<Pt>,
    /// Tipo di payload Opus della corsia dell'audio dello schermo.
    sa_pt: Option<Pt>,
    /// Questa persona sta guardando il nostro schermo (ha mandato `{watch: true}`).
    watched_by: bool,
    ice_queue: Vec<Candidate>,
    connected: bool,
    created: Instant,
    lost_since: Option<Instant>,
    timeout: Instant,
    dec: opus::Decoder,
    dec_sa: opus::Decoder,
    /// Tempo RTP atteso del prossimo pacchetto audio (voce, audio dello schermo).
    next_mic: Option<u64>,
    next_sa: Option<u64>,
    /// Decoder video di webcam e schermo (si avviano al primo pacchetto).
    cam: Option<video::Decoder>,
    screen: Option<video::Decoder>,
    sink: FrameSink,
}

struct Engine {
    net: Net,
    host: SocketAddr,
    srflx: Option<SocketAddr>,
    /// Solo per i test: niente candidati diretti, tutto passa dal relè.
    relay_only: bool,
    shared: Arc<Shared>,
    events: UnboundedSender<VEvent>,
    sink: FrameSink,
    peers: HashMap<i64, Peer>,
    /// Candidati arrivati prima dell'offerta.
    early_ice: HashMap<i64, Vec<Candidate>>,
    rtp_time: u64,
    /// Tempo RTP dell'audio dello schermo.
    sa_time: u64,
}

fn random_session() -> String {
    format!("n{:016x}", fastrand::u64(..))
}

impl Engine {
    fn new_rtc(&self) -> Rtc {
        // Solo Opus e H.264 constrained baseline: è quello che decodifichiamo.
        let mut cfg = Rtc::builder().clear_codecs().enable_opus(true, false);
        cfg.codec_config().add_h264(108.into(), Some(109.into()), true, 0x42e01f);
        cfg.codec_config().add_h264(127.into(), Some(121.into()), true, 0x42001f);
        let mut rtc = cfg.build(Instant::now());
        if !self.relay_only {
            if let Ok(c) = Candidate::host(self.host, "udp") {
                rtc.add_local_candidate(c);
            }
            if let Some(addr) = self.srflx {
                if let Ok(c) = Candidate::server_reflexive(addr, self.host, "udp") {
                    rtc.add_local_candidate(c);
                }
            }
        }
        if let Some(r) = &self.net.relay {
            if let Ok(c) = Candidate::relayed(r.addr, self.host, "udp") {
                rtc.add_local_candidate(c);
            }
        }
        rtc
    }

    fn new_peer(&self, rtc: Rtc, session: String, offerer: bool) -> Option<Peer> {
        let dec = opus::Decoder::new(audio::RATE, opus::Channels::Mono).ok()?;
        let dec_sa = opus::Decoder::new(audio::RATE, opus::Channels::Mono).ok()?;
        Some(Peer {
            rtc,
            session,
            offerer,
            pending: None,
            has_remote: false,
            lanes: Vec::new(),
            mic: None,
            pt: None,
            sa_pt: None,
            watched_by: false,
            ice_queue: Vec::new(),
            connected: false,
            created: Instant::now(),
            lost_since: None,
            timeout: Instant::now(),
            dec,
            dec_sa,
            next_mic: None,
            next_sa: None,
            cam: None,
            screen: None,
            sink: self.sink.clone(),
        })
    }

    fn signal(&self, to: i64, data: Value) {
        let _ = self.events.send(VEvent::Signal { to, data });
    }

    fn count_watchers(&self) {
        let n = self.peers.values().filter(|p| p.watched_by).count() as u32;
        self.shared.screen_watchers.store(n, Relaxed);
    }

    /// Manda un fotogramma della webcam a tutti, o dello schermo a chi lo guarda.
    fn send_video(&mut self, v: VideoOut) {
        let data: Arc<[u8]> = v.data.into();
        let now = Instant::now();
        let time = MediaTime::new(v.ts, Frequency::NINETY_KHZ);
        let lane = if v.screen { 2 } else { 1 };
        for (id, p) in self.peers.iter_mut() {
            if !p.connected || (v.screen && !p.watched_by) {
                continue;
            }
            let Some(mid) = p.lanes.get(lane).copied() else { continue };
            let Some(w) = p.rtc.writer(mid) else { continue };
            let Some(pt) = w
                .payload_params()
                .find(|pp| pp.spec().codec == Codec::H264)
                .map(|pp| pp.pt())
            else {
                continue;
            };
            if let Err(e) = w.write(pt, now, time, data.clone()) {
                eprintln!("invio video: {e}");
            }
            // impacchetta subito: str0m ne prepara uno per giro, e la coda non deve crescere
            let _ = p.rtc.handle_input(Input::Timeout(Instant::now()));
            p.timeout = drain(&self.net, &self.shared, *id, p);
        }
    }

    fn remove(&mut self, id: i64) {
        if let Some(mut p) = self.peers.remove(&id) {
            p.rtc.disconnect();
            let _ = drain(&self.net, &self.shared, id, &mut p);
        }
        {
            let mut mixer = self.shared.mixer();
            mixer.remove(id);
            mixer.remove(id + audio::SCREEN_AUDIO);
        }
        self.count_watchers();
    }

    /// Siamo noi a proporre la connessione: quattro corsie come il browser, tutte in due direzioni.
    fn connect(&mut self, id: i64) {
        self.remove(id);
        let mut rtc = self.new_rtc();
        let mut api = rtc.sdp_api();
        let mic = api.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None);
        let cam = api.add_media(MediaKind::Video, Direction::SendRecv, None, None, None);
        let scr = api.add_media(MediaKind::Video, Direction::SendRecv, None, None, None);
        let sa = api.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None);
        let Some((offer, pending)) = api.apply() else { return };
        let session = random_session();
        let Some(mut peer) = self.new_peer(rtc, session.clone(), true) else { return };
        peer.mic = Some(mic);
        peer.lanes = vec![mic, cam, scr, sa];
        peer.pending = Some(pending);
        peer.ice_queue = self.early_ice.remove(&id).unwrap_or_default();
        peer.timeout = drain(&self.net, &self.shared, id, &mut peer);
        self.peers.insert(id, peer);
        self.signal(
            id,
            json!({ "sdp": { "type": "offer", "sdp": offer.to_sdp_string() }, "session": session }),
        );
    }

    fn on_signal(&mut self, from: i64, data: Value) {
        if let Some(on) = data.get("watch").and_then(|w| w.as_bool()) {
            // qualcuno inizia (o smette) a guardare il nostro schermo
            if let Some(p) = self.peers.get_mut(&from) {
                p.watched_by = on;
                if on {
                    self.shared.key_screen.store(true, Relaxed);
                }
            }
            self.count_watchers();
            return;
        }
        let session = data.get("session").and_then(|s| s.as_str()).unwrap_or("").to_string();
        if let Some(sdp) = data.get("sdp") {
            let typ = sdp.get("type").and_then(|t| t.as_str()).unwrap_or("");
            let text = sdp.get("sdp").and_then(|t| t.as_str()).unwrap_or("");
            match typ {
                "offer" => self.on_offer(from, session, text),
                "answer" => self.on_answer(from, session, text),
                _ => {}
            }
        } else if let Some(c) = data.get("candidate") {
            let line = c.get("candidate").and_then(|s| s.as_str()).unwrap_or("");
            let Some(cand) = parse_candidate(line) else { return };
            match self.peers.get_mut(&from) {
                Some(p) if p.has_remote => {
                    p.rtc.add_remote_candidate(cand);
                    p.timeout = drain(&self.net, &self.shared, from, p);
                }
                Some(p) => p.ice_queue.push(cand),
                None => self.early_ice.entry(from).or_default().push(cand),
            }
        }
    }

    fn on_offer(&mut self, from: i64, session: String, text: &str) {
        let Ok(offer) = SdpOffer::from_sdp_string(text) else {
            eprintln!("offerta non valida da {from}");
            return;
        };
        if self.peers.get(&from).is_some_and(|p| p.session != session) {
            self.remove(from);
        }
        if !self.peers.contains_key(&from) {
            let rtc = self.new_rtc();
            let Some(mut p) = self.new_peer(rtc, session.clone(), false) else { return };
            p.ice_queue = self.early_ice.remove(&from).unwrap_or_default();
            self.peers.insert(from, p);
        }
        let Some(p) = self.peers.get_mut(&from) else { return };
        let answer = match p.rtc.sdp_api().accept_offer(offer) {
            Ok(a) => a,
            Err(e) => {
                eprintln!("offerta rifiutata: {e}");
                return;
            }
        };
        p.has_remote = true;
        p.timeout = drain(&self.net, &self.shared, from, p);
        flush_ice(&self.net, &self.shared, from, p);
        self.signal(
            from,
            json!({ "sdp": { "type": "answer", "sdp": answer.to_sdp_string() }, "session": session }),
        );
    }

    fn on_answer(&mut self, from: i64, session: String, text: &str) {
        let Some(p) = self.peers.get_mut(&from) else { return };
        if p.session != session {
            return;
        }
        let (Some(pending), Ok(answer)) = (p.pending.take(), SdpAnswer::from_sdp_string(text)) else {
            return;
        };
        if let Err(e) = p.rtc.sdp_api().accept_answer(pending, answer) {
            eprintln!("risposta rifiutata: {e}");
            return;
        }
        p.has_remote = true;
        p.timeout = drain(&self.net, &self.shared, from, p);
        flush_ice(&self.net, &self.shared, from, p);
    }

    /// Manda un pacchetto Opus del microfono a tutti quelli già collegati.
    fn send_audio(&mut self, pkt: Vec<u8>) {
        let data: Arc<[u8]> = pkt.into();
        let now = Instant::now();
        let time = MediaTime::new(self.rtp_time, Frequency::FORTY_EIGHT_KHZ);
        self.rtp_time += audio::FRAME as u64;
        for (id, p) in self.peers.iter_mut() {
            if !p.connected {
                continue;
            }
            let Some(mid) = p.mic else { continue };
            let Some(w) = p.rtc.writer(mid) else { continue };
            if p.pt.is_none() {
                p.pt = w
                    .payload_params()
                    .find(|pp| pp.spec().codec == Codec::Opus)
                    .map(|pp| pp.pt());
            }
            let Some(pt) = p.pt else { continue };
            if let Err(e) = w.write(pt, now, time, data.clone()) {
                eprintln!("invio audio: {e}");
            }
            // impacchetta subito: str0m ne prepara uno per giro, e la coda non deve crescere
            let _ = p.rtc.handle_input(Input::Timeout(Instant::now()));
            p.timeout = drain(&self.net, &self.shared, *id, p);
        }
    }

    /// Un pacchetto arrivato dalla rete: va alla connessione a cui appartiene.
    fn receive(&mut self, data: &[u8], source: SocketAddr, destination: SocketAddr) {
        let Ok(contents) = data.try_into() else { return };
        let input = Input::Receive(Instant::now(), Receive {
            proto: Protocol::Udp,
            source,
            destination,
            contents,
        });
        if let Some((id, p)) = self.peers.iter_mut().find(|(_, p)| p.rtc.accepts(&input)) {
            if p.rtc.handle_input(input).is_ok() {
                p.timeout = drain(&self.net, &self.shared, *id, p);
            }
        }
    }

    /// Audio del computer (condivisione schermo): solo a chi guarda lo schermo.
    fn send_screen_audio(&mut self, pkt: Vec<u8>) {
        let data: Arc<[u8]> = pkt.into();
        let now = Instant::now();
        let time = MediaTime::new(self.sa_time, Frequency::FORTY_EIGHT_KHZ);
        self.sa_time += audio::FRAME as u64;
        for (id, p) in self.peers.iter_mut() {
            if !p.connected || !p.watched_by {
                continue;
            }
            let Some(mid) = p.lanes.get(3).copied() else { continue };
            let Some(w) = p.rtc.writer(mid) else { continue };
            if p.sa_pt.is_none() {
                p.sa_pt = w
                    .payload_params()
                    .find(|pp| pp.spec().codec == Codec::Opus)
                    .map(|pp| pp.pt());
            }
            let Some(pt) = p.sa_pt else { continue };
            if let Err(e) = w.write(pt, now, time, data.clone()) {
                eprintln!("invio audio dello schermo: {e}");
            }
            // impacchetta subito: str0m ne prepara uno per giro, e la coda non deve crescere
            let _ = p.rtc.handle_input(Input::Timeout(Instant::now()));
            p.timeout = drain(&self.net, &self.shared, *id, p);
        }
    }

    async fn run(
        &mut self,
        mut cmds: UnboundedReceiver<VCmd>,
        mut pkts: UnboundedReceiver<Vec<u8>>,
        mut videos: UnboundedReceiver<VideoOut>,
        mut screen_audio: UnboundedReceiver<Vec<u8>>,
        mut relayed: Option<UnboundedReceiver<(Vec<u8>, SocketAddr)>>,
    ) {
        let mut buf = vec![0u8; 2000];
        let mut audio_open = true;
        let mut last_check = Instant::now();
        loop {
            let next = self
                .peers
                .values()
                .map(|p| p.timeout)
                .min()
                .unwrap_or_else(|| Instant::now() + Duration::from_millis(500))
                .min(Instant::now() + Duration::from_millis(500));
            tokio::select! {
                c = cmds.recv() => match c {
                    None => break,
                    Some(VCmd::Connect(id)) => self.connect(id),
                    Some(VCmd::Remove(id)) => { self.remove(id); self.early_ice.remove(&id); }
                    Some(VCmd::Signal { from, data }) => self.on_signal(from, data),
                },
                p = pkts.recv(), if audio_open => match p {
                    Some(pkt) => self.send_audio(pkt),
                    None => audio_open = false,
                },
                Some(v) = videos.recv() => self.send_video(v),
                Some(pkt) = screen_audio.recv() => self.send_screen_audio(pkt),
                r = self.net.sock.recv_from(&mut buf) => {
                    let Ok((n, source)) = r else { continue };
                    self.receive(&buf[..n], source, self.host);
                },
                Some((data, source)) = async { relayed.as_mut()?.recv().await }, if relayed.is_some() => {
                    if let Some(dest) = self.net.relay.as_ref().map(|r| r.addr) {
                        self.receive(&data, source, dest);
                    }
                },
                _ = tokio::time::sleep_until(next.into()) => {
                    let now = Instant::now();
                    for (id, p) in self.peers.iter_mut() {
                        if p.timeout <= now && p.rtc.handle_input(Input::Timeout(now)).is_ok() {
                            p.timeout = drain(&self.net, &self.shared, *id, p);
                        }
                        request_keyframes(&self.net, &self.shared, *id, p);
                    }
                }
            }
            // Ogni tanto: se una connessione che abbiamo proposto noi non parte o cade, si rifà.
            if last_check.elapsed() > Duration::from_secs(1) {
                last_check = Instant::now();
                let retry: Vec<i64> = self
                    .peers
                    .iter()
                    .filter(|(_, p)| {
                        p.offerer
                            && ((!p.connected && p.created.elapsed() > Duration::from_secs(15))
                                || p.lost_since.is_some_and(|t| t.elapsed() > Duration::from_secs(8)))
                    })
                    .map(|(id, _)| *id)
                    .collect();
                for id in retry {
                    self.connect(id);
                }
            }
        }
        for (id, mut p) in std::mem::take(&mut self.peers) {
            p.rtc.disconnect();
            let _ = drain(&self.net, &self.shared, id, &mut p);
        }
        self.shared.mixer().clear();
    }
}

/// Se un decoder video ha perso il filo, chiede a chi trasmette un fotogramma completo.
fn request_keyframes(net: &Net, shared: &Shared, id: i64, p: &mut Peer) {
    if !p.connected {
        return;
    }
    for lane in [1usize, 2] {
        let dec = if lane == 2 { &p.screen } else { &p.cam };
        let Some(dec) = dec else { continue };
        if !dec.need_key.swap(false, Ordering::Relaxed) {
            continue;
        }
        let Some(mid) = p.lanes.get(lane).copied() else { continue };
        if let Some(mut w) = p.rtc.writer(mid) {
            let _ = w.request_keyframe(None, KeyframeRequestKind::Pli);
            p.timeout = drain(net, shared, id, p);
        }
    }
}

fn flush_ice(net: &Net, shared: &Shared, id: i64, p: &mut Peer) {
    for c in std::mem::take(&mut p.ice_queue) {
        p.rtc.add_remote_candidate(c);
        p.timeout = drain(net, shared, id, p);
    }
}

/// I browser mandano "candidate:..." (a volte con "a=" davanti). I candidati ".local"
/// (mDNS, che nascondono l'IP locale) non si possono usare e vengono saltati.
fn parse_candidate(line: &str) -> Option<Candidate> {
    let line = line.trim().trim_start_matches("a=");
    if line.is_empty() || line.contains(".local ") {
        return None;
    }
    Candidate::from_sdp_string(line).ok()
}

/// Decodifica un pacchetto Opus riempiendo i buchi lasciati dai pacchetti persi:
/// l'ultimo perso si ricostruisce dal pacchetto attuale (FEC, che mandano sia i browser sia
/// noi), gli altri si inventano (PLC). Senza, ogni pacchetto perso accorcia l'audio di
/// 20 ms, il buffer si svuota e la voce va a scatti, come se l'altro si mutasse.
fn decode_audio<'a>(dec: &mut opus::Decoder, next: &mut Option<u64>, time: u64, data: &[u8], buf: &'a mut [f32], lost_count: &mut u64) -> &'a [f32] {
    const MAX_LOST: u64 = 5;
    let frame = audio::FRAME;
    let mut len = 0;
    if let Some(exp) = *next {
        if time < exp && exp - time < audio::RATE as u64 {
            return &buf[..0]; // duplicato o arrivato dopo il suo posto
        }
        let lost = time.saturating_sub(exp) / frame as u64;
        if (1..=MAX_LOST).contains(&lost) {
            *lost_count += lost;
            for _ in 1..lost {
                if let Ok(n) = dec.decode_float(&[], &mut buf[len..len + frame], false) {
                    len += n;
                }
            }
            if let Ok(n) = dec.decode_float(data, &mut buf[len..len + frame], true) {
                len += n;
            }
        }
    }
    let room = buf.len() - len;
    match dec.decode_float(data, &mut buf[len..len + room.min(5760)], false) {
        Ok(n) => {
            len += n;
            *next = Some(time + n as u64);
        }
        Err(_) => *next = None,
    }
    &buf[..len]
}

/// Svuota le uscite di una connessione (pacchetti da spedire, eventi) e restituisce
/// quando va richiamata. Va chiamata dopo ogni modifica, come chiede str0m.
fn drain(net: &Net, shared: &Shared, id: i64, p: &mut Peer) -> Instant {
    let mut pcm = vec![0f32; 5760 * 6];
    loop {
        match p.rtc.poll_output() {
            Ok(Output::Timeout(t)) => return t,
            Ok(Output::Transmit(t)) => {
                net.send(t.source, t.destination, &t.contents);
            }
            Ok(Output::Event(e)) => match e {
                Event::MediaAdded(m) => {
                    p.lanes.push(m.mid);
                    if m.kind == MediaKind::Audio && p.mic.is_none() {
                        p.mic = Some(m.mid);
                    }
                }
                Event::MediaData(d) => match p.lanes.iter().position(|m| *m == d.mid) {
                    Some(0) => {
                        let t = d.time.rebase(Frequency::FORTY_EIGHT_KHZ).numer();
                        let mut lost = 0;
                        let pcm = decode_audio(&mut p.dec, &mut p.next_mic, t, &d.data, &mut pcm, &mut lost);
                        let mut mixer = shared.mixer();
                        mixer.note_lost(id, lost);
                        mixer.push(id, pcm);
                    }
                    Some(3) => {
                        let t = d.time.rebase(Frequency::FORTY_EIGHT_KHZ).numer();
                        let mut lost = 0;
                        let pcm = decode_audio(&mut p.dec_sa, &mut p.next_sa, t, &d.data, &mut pcm, &mut lost);
                        let mut mixer = shared.mixer();
                        mixer.note_lost(id + audio::SCREEN_AUDIO, lost);
                        mixer.push(id + audio::SCREEN_AUDIO, pcm);
                    }
                    Some(lane @ (1 | 2)) => {
                        let screen = lane == 2;
                        let slot = if screen { &mut p.screen } else { &mut p.cam };
                        if slot.is_none() {
                            *slot = video::Decoder::start(id, screen, p.sink.clone());
                        }
                        if let Some(dec) = slot {
                            dec.push(&d.data);
                        }
                    }
                    _ => {}
                },
                Event::Connected => {
                    p.connected = true;
                    p.lost_since = None;
                    // chi si è appena collegato ha bisogno di un fotogramma completo
                    shared.key_cam.store(true, Relaxed);
                }
                Event::KeyframeRequest(r) => match p.lanes.iter().position(|m| *m == r.mid) {
                    Some(1) => shared.key_cam.store(true, Relaxed),
                    Some(2) => shared.key_screen.store(true, Relaxed),
                    _ => {}
                },
                Event::IceConnectionStateChange(s) => match s {
                    IceConnectionState::Disconnected => {
                        p.lost_since.get_or_insert_with(Instant::now);
                    }
                    IceConnectionState::Connected | IceConnectionState::Completed => {
                        p.lost_since = None;
                    }
                    _ => {}
                },
                _ => {}
            },
            Err(e) => {
                eprintln!("webrtc ({id}): {e}");
                p.lost_since.get_or_insert_with(Instant::now);
                return Instant::now() + Duration::from_millis(200);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Server TURN locale (127.0.0.1) con utente "u" / password "p".
    async fn turn_server() -> (turn::server::Server, String) {
        use turn::auth::{generate_auth_key, AuthHandler};
        use turn::relay::relay_static::RelayAddressGeneratorStatic;
        use turn::server::config::{ConnConfig, ServerConfig};
        struct Auth(Vec<u8>);
        impl AuthHandler for Auth {
            fn auth_handle(&self, user: &str, _: &str, _: SocketAddr) -> Result<Vec<u8>, turn::Error> {
                if user == "u" { Ok(self.0.clone()) } else { Err(turn::Error::ErrFakeErr) }
            }
        }
        let conn = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let url = format!("turn:{}", conn.local_addr().unwrap());
        let server = turn::server::Server::new(ServerConfig {
            conn_configs: vec![ConnConfig {
                conn,
                relay_addr_generator: Box::new(RelayAddressGeneratorStatic {
                    relay_address: [127, 0, 0, 1].into(),
                    address: "127.0.0.1".to_owned(),
                    net: Arc::new(webrtc_util::vnet::net::Net::new(None)),
                }),
            }],
            realm: "hstle".to_owned(),
            auth_handler: Arc::new(Auth(generate_auth_key("u", "hstle", "p"))),
            channel_bind_timeout: Duration::from_secs(0),
            alloc_close_notify: None,
        })
        .await
        .unwrap();
        (server, url)
    }

    /// Due client nativi nello stesso canale: A entra dopo B e gli manda l'offerta.
    /// La voce di A deve arrivare nel mixer di B e viceversa.
    async fn call(relay_url: Option<String>) {
        let mut engines = Vec::new();
        for id in [1i64, 2] {
            let sock = UdpSocket::bind("0.0.0.0:0").unwrap();
            let host = SocketAddr::new(local_ip(), sock.local_addr().unwrap().port());
            let srflx = Some(SocketAddr::from(([203, 0, 113, 7], 40000 + id as u16)));
            let relay = match &relay_url {
                Some(u) => {
                    let ice = vec![IceServer { urls: vec![u.clone()], username: "u".into(), credential: "p".into() }];
                    Some(Relay::open(&ice).await.expect("relè TURN"))
                }
                None => None,
            };
            let shared = Shared::new(false);
            let (etx, erx) = unbounded_channel::<VEvent>();
            let (ptx, prx) = unbounded_channel::<Vec<u8>>();
            let sink: FrameSink = Arc::new(|_, _, _| {});
            let only = relay.is_some();
            let h = spawn_engine(sock, host, srflx, relay, only, shared.clone(), etx, sink, prx).unwrap();
            engines.push((h, erx, ptx, shared));
        }
        let (b, a) = (engines.pop().unwrap(), engines.pop().unwrap());
        let (ha, mut ev_a, pkt_a, sh_a) = a;
        let (hb, mut ev_b, pkt_b, sh_b) = b;
        // segnalazione: quello che A manda "a 2" arriva a B "da 1", e viceversa
        let (ca, cb) = (ha.cmd.clone(), hb.cmd.clone());
        tokio::spawn(async move {
            while let Some(VEvent::Signal { to, data }) = ev_a.recv().await {
                assert_eq!(to, 2);
                let _ = cb.send(VCmd::Signal { from: 1, data });
            }
        });
        tokio::spawn(async move {
            while let Some(VEvent::Signal { to, data }) = ev_b.recv().await {
                assert_eq!(to, 1);
                let _ = ca.send(VCmd::Signal { from: 2, data });
            }
        });
        ha.cmd.send(VCmd::Connect(2)).unwrap();
        // B guarda lo schermo di A: deve arrivargli anche l'audio dello schermo
        hb.cmd.send(VCmd::Signal { from: 1, data: json!({ "watch": false }) }).unwrap();
        let mut enc = opus::Encoder::new(audio::RATE, opus::Channels::Mono, opus::Application::Voip).unwrap();
        let tone: Vec<f32> = (0..audio::FRAME).map(|i| (i as f32 * 0.05).sin() * 0.5).collect();
        let mut out = [0u8; 1500];
        let n = enc.encode_float(&tone, &mut out).unwrap();
        let (mut got_a, mut got_b, mut got_sa) = (false, false, false);
        let mut watch_sent = false;
        for _ in 0..400 {
            let _ = pkt_a.send(out[..n].to_vec());
            let _ = pkt_b.send(out[..n].to_vec());
            let _ = ha.screen_audio.send(out[..n].to_vec());
            tokio::time::sleep(Duration::from_millis(20)).await;
            let lb = sh_b.mixer().levels();
            got_b |= lb.iter().any(|(id, l)| *id == 1 && *l > 0.01);
            got_sa |= lb.iter().any(|(id, l)| *id == 1 + audio::SCREEN_AUDIO && *l > 0.01);
            got_a |= sh_a.mixer().levels().iter().any(|(id, l)| *id == 2 && *l > 0.01);
            if got_b && !watch_sent {
                // B preme "guarda": il messaggio arriva ad A
                ha.cmd.send(VCmd::Signal { from: 2, data: json!({ "watch": true }) }).unwrap();
                watch_sent = true;
            }
            if got_a && got_b && got_sa {
                break;
            }
        }
        assert!(got_b, "B non sente A");
        assert!(got_a, "A non sente B");
        assert!(got_sa, "B non sente l'audio dello schermo di A");
        drop((hb.task, ha.task));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn native_to_native_direct() {
        call(None).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn native_to_native_turn_only() {
        let (_server, url) = turn_server().await;
        call(Some(url)).await;
    }

    #[test]
    fn lost_packets_are_filled() {
        let mut enc = opus::Encoder::new(audio::RATE, opus::Channels::Mono, opus::Application::Voip).unwrap();
        let _ = enc.set_inband_fec(true);
        let _ = enc.set_packet_loss_perc(10);
        let mut dec = opus::Decoder::new(audio::RATE, opus::Channels::Mono).unwrap();
        let mut next = None;
        let mut buf = vec![0f32; 5760 * 6];
        let mut total = 0;
        let mut lost = 0;
        let mut out = [0u8; 1500];
        for i in 0..20u64 {
            let tone: Vec<f32> = (0..audio::FRAME).map(|k| ((i as usize * audio::FRAME + k) as f32 * 0.03).sin() * 0.4).collect();
            let n = enc.encode_float(&tone, &mut out).unwrap();
            // si perdono il 5°, il 9° e il 10°; il 12° arriva due volte
            if [5, 9, 10].contains(&i) {
                continue;
            }
            let reps = if i == 12 { 2 } else { 1 };
            for _ in 0..reps {
                total += decode_audio(&mut dec, &mut next, 1000 + i * audio::FRAME as u64, &out[..n], &mut buf, &mut lost).len();
            }
        }
        assert_eq!(total, 20 * audio::FRAME, "l'audio deve restare lungo 20 pacchetti");
        assert_eq!(lost, 3);
    }

    #[test]
    fn ice_urls() {
        assert_eq!(parse_ice_url("stun:stun.l.google.com:19302"), Some(("stun.l.google.com:19302".into(), true)));
        assert_eq!(parse_ice_url("turn:t.it?transport=udp"), Some(("t.it:3478".into(), true)));
        assert_eq!(parse_ice_url("turn:t.it:443?transport=tcp"), Some(("t.it:443".into(), false)));
        assert_eq!(parse_ice_url("turns:t.it:443"), None);
    }
}
