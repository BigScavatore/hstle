# Hstle, client nativo

Client di Hstle scritto in Rust con [Slint](https://slint.dev): niente browser, niente Electron,
niente JavaScript. Ha lo stesso aspetto del sito (bordeaux scuro, pannello grigio, testo monospazio)
e parla lo stesso protocollo del client web, quindi nella stessa chiamata possono esserci
persone dal browser, dall'app Electron e da questo client.

## Cosa fa

- Accesso e registrazione con invito, sessione ricordata
- Canali di testo: cronologia, messaggi in tempo reale, modifica ed eliminazione, "nuovi" sui canali non letti
- Membri con stato online e colore del ruolo
- Canali vocali: entrare e uscire, microfono e cuffie, chi sta parlando, suoni quando qualcuno entra o esce
  (si spengono dalle impostazioni)
- **Tasto destro** su una persona della chiamata (o sul suo riquadro video): volume della voce e della
  sua stream (0–200%, "muto per te"), guarda / smetti di guardare lo schermo condiviso
- **Relè TURN**: se il server ha un TURN in `HSTLE_ICE`, il client lo usa come il browser. Serve quando
  due persone sono dietro NAT che non si lasciano attraversare (tipico con la fibra o il 4G/5G)
- **Zoom dell'interfaccia** dal 50% al 200%: Ctrl + / Ctrl − / Ctrl 0, oppure dalle impostazioni
- Riduzione del rumore (RNNoise, la stessa del client web) attivabile dalle impostazioni
- Scelta di microfono e uscita audio, creazione di inviti
- **Video in arrivo**: webcam degli altri e condivisioni schermo (con il loro audio). Chi condivide
  ha il badge `live` accanto al nome: un clic e lo guardi. Clic su un riquadro per metterlo in grande.
- **Vista della chiamata**: guardando una stream (o cliccando il canale vocale in cui sei) i video
  prendono tutto lo spazio al posto della chat; senza video si vede chi c'è e chi parla. Si torna
  alla chat cliccando un canale di testo.
- **Schermo intero**: doppio clic su un video o pulsante in alto a destra del riquadro; Esc per uscire.
- **Video in uscita**: la tua webcam e la condivisione di uno schermo o di una finestra (pulsanti nel
  pannello della chiamata). Lo schermo arriva solo a chi preme "guarda", come nel client web.
- **Qualità della condivisione**, da scegliere prima di condividere: *Fluidità* (720p fino a 60 fps,
  per i giochi), *Bilanciata* (1080p 30 fps) o *Nitidezza* (fino a 1440p, 15 fps, per il testo).
  Fino a 6 Mbit/s per chi guarda (14 in tutto, divisi tra gli spettatori). Su Windows gli schermi
  interi si catturano con DXGI, molto più leggero degli screenshot.
- **Audio del computer nella condivisione** (interruttore nella scelta dello schermo): tutto l'audio
  tranne quello di Hstle, quindi chi guarda non risente le voci della chiamata.
  Su Windows serve la 10 versione 2004 o più recente. Su Linux serve PipeWire (`pactl`, `pw-link`,
  `pw-dump` e `parec`: pacchetti `pipewire-bin` e `pulseaudio-utils`); durante la condivisione
  compare un'uscita "Hstle (audio condiviso)" a cui Hstle collega gli altri programmi, che
  continuano a suonare anche sulle tue casse. Con il solo PulseAudio si registra tutto quello che
  esce dalle casse, voci comprese, e l'interruttore parte spento.
- **Voce senza scatti**: i pacchetti persi in rete si ricostruiscono (FEC e PLC di Opus), il buffer
  si adatta alla rete (40–200 ms) e il ritardo accumulato si recupera togliendo 10 ms di silenzio
  (o, se l'altro parla di continuo, 10 ms con una dissolvenza: niente campioni saltati, che gracchiano).
- **Dispositivi audio** da un elenco (impostazioni → *cambia*), applicati subito anche durante una
  chiamata, con la barra del livello del microfono per provarlo e il motivo se non si apre. Su Linux si passa da
  PulseAudio/PipeWire: si vedono i nomi veri delle schede, non le decine di voci tecniche di ALSA.
  Il client chiede blocchi da 10 ms (microfono) e 20 ms (uscita): lasciando decidere al server,
  PulseAudio userebbe buffer da circa 2 secondi.
- **Linux Wayland**: lo schermo si cattura con il portale ScreenCast (PipeWire), che all'avvio della
  condivisione chiede quale schermo usare; su X11 si continua con la cattura diretta. Il portale
  manda fotogrammi solo quando lo schermo cambia: se all'inizio è fermo, si aspetta.
- **Banda della stream sotto controllo**: se un'immagine è troppo difficile per la banda scelta,
  il codificatore salta qualche fotogramma invece di sforare (altrimenti l'upload si intasa e
  anche la voce arriva in ritardo).
- **Profilo**: immagine (ritagliata al centro e compressa), nome visualizzato, presentazione, colore.

**Non ancora** (le prossime fasi): build per macOS, messaggi privati, allegati (si vede
solo il nome del file), cancellazione dell'eco (usa le cuffie), TURN su TCP/TLS (`turns:`).

Il video viaggia in H.264, che i browser (Chrome, Edge, Firefox) e l'app Electron gestiscono già.

## Quanta memoria usa

L'ultima riga delle *impostazioni* mostra la memoria usata in quel momento.
Misurato su Linux, in release: circa **28 MB** in chat, **35 MB** in chiamata, **47 MB** con una
webcam in arrivo e **67 MB** guardando anche uno schermo condiviso. L'app Electron ne usa qualche centinaio. L'interfaccia è disegnata via software apposta: con OpenGL la
memoria saliva a 170 MB, quasi tutti del driver grafico.
Il server non cambia: il client nativo non gli aggiunge lavoro.

## Compilare

Serve [Rust](https://rustup.rs) e CMake (per Opus).

```bash
cd client
cargo run --release
```

Su Linux servono anche le librerie di sviluppo di ALSA, xkbcommon, fontconfig e Wayland:

```bash
sudo apt install libasound2-dev libxkbcommon-dev libfontconfig1-dev libwayland-dev \
  libpipewire-0.3-dev libclang-dev libxcb1-dev libxcb-randr0-dev libdbus-1-dev libegl-dev libgbm-dev cmake
```

## Release e aggiornamenti automatici

Ogni merge su `main` che tocca `client/` fa partire il workflow *Client nativo*: compila per
Windows e Linux e, se entrambe le build riescono, pubblica da solo una Release con il numero
successivo (`client-v0.1.3`, `client-v0.1.4`, ...) e l'elenco delle modifiche.

Il client controlla le Release all'avvio e ogni 6 ore. Se ce n'è una più nuova scarica
l'eseguibile, controlla che sia integro (SHA-256 pubblicato insieme), sostituisce quello in uso
e mostra "Hstle x.y.z è installato" con il pulsante *riavvia ora*; altrimenti la versione nuova
parte al prossimo avvio. Si può spegnere dalle impostazioni (*Aggiornamenti automatici*).
Se l'eseguibile sta in una cartella dove non si può scrivere, il client propone di scaricarlo a mano.

Solo le build del workflow hanno un numero di versione (`HSTLE_VERSION`): quelle compilate a mano
o con *Run workflow* non si aggiornano da sole. Per provare gli aggiornamenti con un server locale
c'è `HSTLE_UPDATE_URL` (indirizzo di un JSON come quello di `releases/latest` di GitHub).

## Come è fatto

| File | Cosa fa |
|---|---|
| `ui/theme.slint` | colori e font del sito, componenti di base (menu, titoli, pulsanti, campi) |
| `ui/app.slint` | le schermate: accesso, chat, impostazioni |
| `src/net.rs` | WebSocket con il server, stato della chat e della voce, aggiornamento dell'interfaccia |
| `src/voice.rs` | WebRTC con [str0m](https://github.com/algesten/str0m): una connessione per persona, tutte su una porta UDP, più il relè TURN |
| `src/sysaudio.rs` | audio del computer per la condivisione schermo (WASAPI su Windows, `parec` su Linux) |
| `src/sounds.rs` | suoni di entrata e uscita, generati al volo |
| `src/zoom.rs` | zoom dell'interfaccia |
| `src/video.rs` | decodifica H.264 (openh264) e riquadri video |
| `src/media.rs` | webcam (nokhwa), cattura dello schermo (xcap), codifica H.264 |
| `src/avatars.rs` | immagini del profilo: ritaglio, compressione, cache |
| `src/audio.rs` | microfono e altoparlanti (cpal), mixer (voci, stream, suoni), RNNoise, Opus |
| `src/api.rs` | accesso, registrazione, uscita, inviti (HTTP) |
| `src/config.rs` | impostazioni salvate su disco |

Le impostazioni (e il token della sessione) sono in `client.json`, nella cartella di configurazione
del sistema: `%APPDATA%\hstle\Hstle\config` su Windows, `~/Library/Application Support/it.hstle.Hstle`
su macOS, `~/.config/hstle` su Linux.

Il font è [Fira Mono](https://github.com/mozilla/Fira) (licenza SIL OFL, in `fonts/`).

## Prove

`cargo test` avvia, tra l'altro, due motori voce nello stesso processo e controlla che si sentano a
vicenda (voce e audio dello schermo), sia collegati direttamente sia passando solo da un server TURN
locale; controlla anche la ricostruzione dei pacchetti persi e il buffer audio con jitter e deriva.

Prove che servono hardware o servizi, da lanciare a mano con `-- --ignored`: `pipeline_times`
(tempi di codifica dello schermo, meglio con `--release`), `pipewire_excludes_own_audio` (su Linux
con PipeWire), `standalone_sound`.

Con `HSTLE_DEBUG=1` (su Windows si apre una console apposta) il client scrive ogni 5 secondi risoluzione e fotogrammi al secondo dei video
che riceve e, ogni 10 secondi, come arriva la voce di ognuno: pacchetti persi in rete, buchi,
ritardo del buffer. Se i pacchetti persi crescono la causa è la rete (o il server TURN), non Hstle.
