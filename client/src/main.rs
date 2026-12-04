// Su Windows niente finestra del terminale dietro all'app.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod api;
mod audio;
mod avatars;
mod config;
mod media;
mod net;
mod sounds;
mod sysaudio;
mod update;
mod video;
mod voice;
mod zoom;

use net::Cmd;
use tokio::sync::mpsc::UnboundedSender;

slint::include_modules!();

fn main() -> Result<(), slint::PlatformError> {
    update::remember_exe();
    debug_log::init();
    // Su Windows l'app non ha una console: con HSTLE_DEBUG=1 se ne apre una per i messaggi
    // (errori del microfono, fotogrammi al secondo, pacchetti persi...).
    #[cfg(windows)]
    if std::env::var_os("HSTLE_DEBUG").is_some() {
        // SAFETY: nessun requisito; se c'è già una console non fa niente.
        unsafe {
            windows_sys::Win32::System::Console::AllocConsole();
        }
    }
    // Due thread bastano: rete e voce sono leggere.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("impossibile avviare il runtime");

    let ui = AppWindow::new()?;
    video::init(&ui);
    ui.show()?;
    ui.window().set_size(slint::LogicalSize::new(1240.0, 780.0));
    zoom::init(&ui, config::Config::load().zoom());
    ui.on_tile_clicked(|key| video::clicked(&key));
    ui.on_tile_fullscreen(|key| video::fullscreen(&key));
    ui.on_exit_fullscreen(video::exit_fullscreen);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Cmd>();
    rt.spawn(net::run(ui.as_weak(), rx));
    wire(&ui, tx);

    ui.run()?;
    // Chiusa la finestra: si esce senza aspettare i task (la chiamata si chiude con il processo).
    rt.shutdown_timeout(std::time::Duration::from_millis(300));
    Ok(())
}

/// Collega i pulsanti dell'interfaccia ai comandi verso il task di rete.
fn wire(ui: &AppWindow, tx: UnboundedSender<Cmd>) {
    let send = move |c: Cmd| {
        let _ = tx.send(c);
    };
    macro_rules! on {
        ($setter:ident, |$($a:ident),*| $cmd:expr) => {{
            let s = send.clone();
            ui.$setter(move |$($a),*| s($cmd));
        }};
    }
    on!(on_login, |server, username, password, invite, register| Cmd::Login {
        server: server.into(),
        username: username.into(),
        password: password.into(),
        invite: invite.into(),
        register,
    });
    on!(on_logout, | | Cmd::Logout);
    on!(on_select_channel, |id| Cmd::SelectChannel(id as i64));
    on!(on_send, |text| Cmd::Send(text.into()));
    on!(on_edit, |id, text| Cmd::Edit(id as i64, text.into()));
    on!(on_delete, |id| Cmd::Delete(id as i64));
    on!(on_voice_join, |id| Cmd::VoiceJoin(id as i64));
    on!(on_voice_leave, | | Cmd::VoiceLeave);
    on!(on_toggle_mute, | | Cmd::ToggleMute);
    on!(on_toggle_deaf, | | Cmd::ToggleDeaf);
    on!(on_toggle_noise, | | Cmd::ToggleNoise);
    on!(on_peer_volume, |id, v, stream| Cmd::PeerVolume(id as i64, v, stream));
    on!(on_tile_menu, |id, x, y| Cmd::TileMenu(id as i64, x, y));
    on!(on_menu_opened, |id| Cmd::MenuOpened(id as i64));
    on!(on_toggle_sounds, | | Cmd::ToggleSounds);
    on!(on_toggle_share_audio, | | Cmd::ToggleShareAudio);
    on!(on_set_share_mode, |i| Cmd::SetShareMode(i));
    on!(on_toggle_auto_update, | | Cmd::ToggleAutoUpdate);
    on!(on_open_update_page, | | Cmd::OpenUpdatePage);
    ui.on_restart_app(update::restart);
    {
        // Lo zoom si applica qui, sul thread dell'interfaccia; al task di rete va solo da salvare.
        let s = send.clone();
        let w = ui.as_weak();
        ui.on_zoom_step(move |d| {
            if let Some(ui) = w.upgrade() {
                s(Cmd::SaveZoom(zoom::step(&ui, d)));
            }
        });
    }
    on!(on_list_devices, |input| Cmd::ListDevices(input));
    on!(on_pick_device, |input, i| Cmd::PickDevice(input, i));
    on!(on_settings_toggled, |open| Cmd::SettingsOpen(open));
    on!(on_create_invite, | | Cmd::CreateInvite);
    on!(on_watch, |id, on| Cmd::Watch(id as i64, on));
    on!(on_toggle_cam, | | Cmd::ToggleCam);
    on!(on_toggle_screen, | | Cmd::ToggleScreen);
    on!(on_share_source, |i| Cmd::ShareSource(i.max(0) as usize));
    on!(on_open_settings, | | Cmd::OpenSettings);
    on!(on_save_profile, |name, bio, accent| Cmd::SaveProfile {
        name: name.into(),
        bio: bio.into(),
        accent: accent.into(),
    });
    on!(on_clear_avatar, | | Cmd::ClearAvatar);
    {
        // La finestra di scelta del file blocca l'interfaccia finché è aperta, come ogni finestra modale.
        let s = send.clone();
        ui.on_pick_avatar(move || {
            let file = rfd::FileDialog::new()
                .set_title("Immagine del profilo")
                .add_filter("Immagini", &["jpg", "jpeg", "png", "webp", "gif", "bmp"])
                .pick_file();
            if let Some(path) = file {
                s(Cmd::SetAvatar(path));
            }
        });
    }
    let avatars = ui.global::<Avatars>();
    avatars.on_image(|id, _| avatars::get(id as i64).unwrap_or_default());
    avatars.on_has(|id, _| avatars::get(id as i64).is_some());

}

/// Con HSTLE_DEBUG=1 si vedono anche i messaggi interni delle librerie (per esempio la cattura
/// dello schermo su Wayland), non solo quelli di Hstle.
mod debug_log {
    struct Logger;

    impl log::Log for Logger {
        fn enabled(&self, m: &log::Metadata) -> bool {
            m.level() <= log::Level::Warn || (m.target().starts_with("xcap") && m.level() <= log::Level::Info)
        }

        fn log(&self, r: &log::Record) {
            if self.enabled(r.metadata()) {
                eprintln!("[{} {}] {}", r.level(), r.target(), r.args());
            }
        }

        fn flush(&self) {}
    }

    pub fn init() {
        if std::env::var_os("HSTLE_DEBUG").is_some() {
            static LOGGER: Logger = Logger;
            if log::set_logger(&LOGGER).is_ok() {
                log::set_max_level(log::LevelFilter::Info);
            }
        }
    }
}
