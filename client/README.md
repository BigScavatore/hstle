# Hstle, client nativo

Client di Hstle scritto in Rust con [Slint](https://slint.dev): niente browser, niente Electron,
niente JavaScript. Ha lo stesso aspetto del sito (bordeaux scuro, pannello grigio, testo monospazio)
e parla lo stesso protocollo del client web, quindi nella stessa chiamata possono esserci
persone dal browser, dall'app Electron e da questo client.

## Cosa fa

- Accesso e registrazione con invito, sessione ricordata
- Canali di testo: cronologia, messaggi in tempo reale, modifica ed eliminazione, "nuovi" sui canali non letti
- Membri con stato online e colore del ruolo
- Canali vocali: entrare e uscire, microfono e cuffie, volume per persona (0–200%), chi sta parlando
- Riduzione del rumore (RNNoise, la stessa del client web) attivabile dalle impostazioni
- Scelta di microfono e uscita audio, creazione di inviti
- **Video in arrivo**: webcam degli altri e condivisioni schermo (con il loro audio). Chi condivide
  ha il badge `live` accanto al nome: un clic e lo guardi. Clic su un riquadro per metterlo in grande.
- **Video in uscita**: la tua webcam e la condivisione di uno schermo o di una finestra (pulsanti nel
  pannello della chiamata). Lo schermo arriva solo a chi preme "guarda", come nel client web.
- **Profilo**: immagine (ritagliata al centro e compressa), nome visualizzato, presentazione, colore.

**Non ancora** (le prossime fasi): audio del computer nella condivisione schermo, messaggi privati,
allegati (si vede solo il nome del file), cancellazione dell'eco (usa le cuffie), server TURN
(serve solo con NAT molto restrittivi).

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

Gli eseguibili per Windows, macOS e Linux si possono creare da GitHub:
*Actions → Client nativo → Run workflow*, oppure creando un tag `client-v0.1.0`.

## Come è fatto

| File | Cosa fa |
|---|---|
| `ui/theme.slint` | colori e font del sito, componenti di base (menu, titoli, pulsanti, campi) |
| `ui/app.slint` | le schermate: accesso, chat, impostazioni |
| `src/net.rs` | WebSocket con il server, stato della chat e della voce, aggiornamento dell'interfaccia |
| `src/voice.rs` | WebRTC con [str0m](https://github.com/algesten/str0m): una connessione per persona, tutte su una porta UDP |
| `src/video.rs` | decodifica H.264 (openh264) e riquadri video |
| `src/media.rs` | webcam (nokhwa), cattura dello schermo (xcap), codifica H.264 |
| `src/avatars.rs` | immagini del profilo: ritaglio, compressione, cache |
| `src/audio.rs` | microfono e altoparlanti (cpal), mixer, RNNoise, Opus |
| `src/api.rs` | accesso, registrazione, uscita, inviti (HTTP) |
| `src/config.rs` | impostazioni salvate su disco |

Le impostazioni (e il token della sessione) sono in `client.json`, nella cartella di configurazione
del sistema: `%APPDATA%\hstle\Hstle\config` su Windows, `~/Library/Application Support/it.hstle.Hstle`
su macOS, `~/.config/hstle` su Linux.

Il font è [Fira Mono](https://github.com/mozilla/Fira) (licenza SIL OFL, in `fonts/`).
