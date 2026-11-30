//! Chiamata vocale: una connessione WebRTC (str0m) per ogni persona del canale, tutte su
//! un'unica porta UDP. Parla lo stesso "dialetto" del client web di Hstle:
//!
//! - chi entra nel canale manda l'offerta a chi c'è già (`voice_joined.peers`);
//! - ogni connessione ha quattro corsie fisse, in quest'ordine: microfono, camera,
//!   schermo, audio dello schermo;
//! - i messaggi di segnalazione sono `{sdp, session}`, `{candidate}` e `{watch}`.
//!
//! Per ora il client nativo usa solo la prima corsia (la voce): camera e schermo
//! vengono rifiutati nell'offerta, quindi non consumano banda.

use crate::audio::{self, Shared};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::format::Codec;
use str0m::media::{Direction, Frequency, MediaKind, MediaTime, Mid, Pt};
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

pub struct Session {
    cmd: UnboundedSender<VCmd>,
    task: tokio::task::JoinHandle<()>,
    _audio: audio::Audio,
    pub has_mic: bool,
}

impl Session {
    pub fn send(&self, c: VCmd) {
        let _ = self.cmd.send(c);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Apre microfono, altoparlanti e porta UDP, poi avvia il ciclo WebRTC.
pub async fn start(
    ice_urls: Vec<String>,
    shared: Arc<Shared>,
    input: String,
    output: String,
    events: UnboundedSender<VEvent>,
) -> Result<Session, String> {
    let (sock, host, srflx) = tokio::task::spawn_blocking(move || gather(&ice_urls))
        .await
        .map_err(|e| e.to_string())??;
    let (pkt_tx, pkt_rx) = unbounded_channel::<Vec<u8>>();
    let sh = shared.clone();
    let audio = tokio::task::spawn_blocking(move || audio::start(sh, input, output, pkt_tx))
        .await
        .map_err(|e| e.to_string())??;
    let has_mic = audio.has_mic;
    sock.set_nonblocking(true).map_err(|e| e.to_string())?;
    let sock = tokio::net::UdpSocket::from_std(sock).map_err(|e| e.to_string())?;
    let (cmd_tx, cmd_rx) = unbounded_channel();
    let mut engine = Engine {
        sock,
        host,
        srflx,
        shared,
        events,
        peers: HashMap::new(),
        early_ice: HashMap::new(),
        rtp_time: 0,
    };
    let task = tokio::spawn(async move { engine.run(cmd_rx, pkt_rx).await });
    Ok(Session {
        cmd: cmd_tx,
        task,
        _audio: audio,
        has_mic,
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
    for url in ice_urls.iter().filter(|u| u.starts_with("stun:")).take(3) {
        let target = url.trim_start_matches("stun:").split('?').next().unwrap_or("");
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

// ---------- connessioni ----------

struct Peer {
    rtc: Rtc,
    session: String,
    offerer: bool,
    pending: Option<SdpPendingOffer>,
    has_remote: bool,
    mic: Option<Mid>,
    pt: Option<Pt>,
    ice_queue: Vec<Candidate>,
    connected: bool,
    created: Instant,
    lost_since: Option<Instant>,
    timeout: Instant,
    dec: opus::Decoder,
}

struct Engine {
    sock: tokio::net::UdpSocket,
    host: SocketAddr,
    srflx: Option<SocketAddr>,
    shared: Arc<Shared>,
    events: UnboundedSender<VEvent>,
    peers: HashMap<i64, Peer>,
    /// Candidati arrivati prima dell'offerta.
    early_ice: HashMap<i64, Vec<Candidate>>,
    rtp_time: u64,
}

fn random_session() -> String {
    format!("n{:016x}", fastrand::u64(..))
}

impl Engine {
    fn new_rtc(&self) -> Rtc {
        let mut rtc = Rtc::builder().build(Instant::now());
        if let Ok(c) = Candidate::host(self.host, "udp") {
            rtc.add_local_candidate(c);
        }
        if let Some(addr) = self.srflx {
            if let Ok(c) = Candidate::server_reflexive(addr, self.host, "udp") {
                rtc.add_local_candidate(c);
            }
        }
        rtc
    }

    fn new_peer(&self, rtc: Rtc, session: String, offerer: bool) -> Option<Peer> {
        let dec = opus::Decoder::new(audio::RATE, opus::Channels::Mono).ok()?;
        Some(Peer {
            rtc,
            session,
            offerer,
            pending: None,
            has_remote: false,
            mic: None,
            pt: None,
            ice_queue: Vec::new(),
            connected: false,
            created: Instant::now(),
            lost_since: None,
            timeout: Instant::now(),
            dec,
        })
    }

    fn signal(&self, to: i64, data: Value) {
        let _ = self.events.send(VEvent::Signal { to, data });
    }

    fn remove(&mut self, id: i64) {
        if let Some(mut p) = self.peers.remove(&id) {
            p.rtc.disconnect();
            let _ = drain(&self.sock, &self.shared, id, &mut p);
        }
        self.shared.mixer().remove(id);
    }

    /// Siamo noi a proporre la connessione: quattro corsie come il browser, ma solo la voce attiva.
    fn connect(&mut self, id: i64) {
        self.remove(id);
        let mut rtc = self.new_rtc();
        let mut api = rtc.sdp_api();
        let mic = api.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None);
        api.add_media(MediaKind::Video, Direction::Inactive, None, None, None);
        api.add_media(MediaKind::Video, Direction::Inactive, None, None, None);
        api.add_media(MediaKind::Audio, Direction::Inactive, None, None, None);
        let Some((offer, pending)) = api.apply() else { return };
        let session = random_session();
        let Some(mut peer) = self.new_peer(rtc, session.clone(), true) else { return };
        peer.mic = Some(mic);
        peer.pending = Some(pending);
        peer.ice_queue = self.early_ice.remove(&id).unwrap_or_default();
        peer.timeout = drain(&self.sock, &self.shared, id, &mut peer);
        self.peers.insert(id, peer);
        self.signal(
            id,
            json!({ "sdp": { "type": "offer", "sdp": offer.to_sdp_string() }, "session": session }),
        );
    }

    fn on_signal(&mut self, from: i64, data: Value) {
        if data.get("watch").is_some() {
            return; // qualcuno vuole guardare il nostro schermo: non lo condividiamo (ancora)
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
                    p.timeout = drain(&self.sock, &self.shared, from, p);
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
        p.timeout = drain(&self.sock, &self.shared, from, p);
        flush_ice(&self.sock, &self.shared, from, p);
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
        p.timeout = drain(&self.sock, &self.shared, from, p);
        flush_ice(&self.sock, &self.shared, from, p);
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
            p.timeout = drain(&self.sock, &self.shared, *id, p);
        }
    }

    async fn run(&mut self, mut cmds: UnboundedReceiver<VCmd>, mut pkts: UnboundedReceiver<Vec<u8>>) {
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
                r = self.sock.recv_from(&mut buf) => {
                    let Ok((n, source)) = r else { continue };
                    let Ok(contents) = buf[..n].try_into() else { continue };
                    let input = Input::Receive(Instant::now(), Receive {
                        proto: Protocol::Udp,
                        source,
                        destination: self.host,
                        contents,
                    });
                    if let Some((id, p)) = self.peers.iter_mut().find(|(_, p)| p.rtc.accepts(&input)) {
                        if p.rtc.handle_input(input).is_ok() {
                            p.timeout = drain(&self.sock, &self.shared, *id, p);
                        }
                    }
                },
                _ = tokio::time::sleep_until(next.into()) => {
                    let now = Instant::now();
                    for (id, p) in self.peers.iter_mut() {
                        if p.timeout <= now && p.rtc.handle_input(Input::Timeout(now)).is_ok() {
                            p.timeout = drain(&self.sock, &self.shared, *id, p);
                        }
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
            let _ = drain(&self.sock, &self.shared, id, &mut p);
        }
        self.shared.mixer().clear();
    }
}

fn flush_ice(sock: &tokio::net::UdpSocket, shared: &Shared, id: i64, p: &mut Peer) {
    for c in std::mem::take(&mut p.ice_queue) {
        p.rtc.add_remote_candidate(c);
        p.timeout = drain(sock, shared, id, p);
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

/// Svuota le uscite di una connessione (pacchetti da spedire, eventi) e restituisce
/// quando va richiamata. Va chiamata dopo ogni modifica, come chiede str0m.
fn drain(sock: &tokio::net::UdpSocket, shared: &Shared, id: i64, p: &mut Peer) -> Instant {
    let mut pcm = [0f32; 5760];
    loop {
        match p.rtc.poll_output() {
            Ok(Output::Timeout(t)) => return t,
            Ok(Output::Transmit(t)) => {
                let _ = sock.try_send_to(&t.contents, t.destination);
            }
            Ok(Output::Event(e)) => match e {
                Event::MediaAdded(m) => {
                    if m.kind == MediaKind::Audio && p.mic.is_none() {
                        p.mic = Some(m.mid);
                    }
                }
                Event::MediaData(d) => {
                    if Some(d.mid) == p.mic {
                        if let Ok(n) = p.dec.decode_float(&d.data, &mut pcm, false) {
                            shared.mixer().push(id, &pcm[..n]);
                        }
                    }
                }
                Event::Connected => {
                    p.connected = true;
                    p.lost_since = None;
                }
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
