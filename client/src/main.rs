// Su Windows niente finestra del terminale dietro all'app.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod api;
mod audio;
mod config;
mod net;
mod video;
mod voice;

use net::Cmd;
use tokio::sync::mpsc::UnboundedSender;

slint::include_modules!();

fn main() -> Result<(), slint::PlatformError> {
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
    ui.on_tile_clicked(|key| video::clicked(&key));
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
    on!(on_peer_volume, |id, d| Cmd::PeerVolume(id as i64, d));
    on!(on_cycle_input, |d| Cmd::CycleInput(d));
    on!(on_cycle_output, |d| Cmd::CycleOutput(d));
    on!(on_create_invite, | | Cmd::CreateInvite);
    on!(on_watch, |id, on| Cmd::Watch(id as i64, on));

}
