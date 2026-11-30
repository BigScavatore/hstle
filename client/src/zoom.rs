//! Zoom dell'interfaccia (Ctrl +, Ctrl −, Ctrl 0 e le impostazioni).
//!
//! Slint disegna tutto in "pixel logici" moltiplicati per il fattore di scala del monitor.
//! Lo zoom cambia quel fattore: base del sistema × zoom. La finestra resta grande uguale,
//! è il contenuto che si ingrandisce o rimpicciolisce.

use crate::AppWindow;
use slint::platform::WindowEvent;
use slint::ComponentHandle;
use std::cell::Cell;
use std::time::Duration;

/// I passi di zoom, come nei browser.
const STEPS: [f32; 11] = [0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0];

thread_local! {
    /// Fattore di scala del monitor (senza zoom), 0 finché non si conosce.
    static BASE: Cell<f32> = const { Cell::new(0.0) };
    static ZOOM: Cell<f32> = const { Cell::new(1.0) };
}

/// Da chiamare dopo `show()`. Applica lo zoom salvato e tiene d'occhio i cambi di monitor.
pub fn init(ui: &AppWindow, zoom: f32) {
    ZOOM.set(zoom);
    ui.set_zoom_percent((zoom * 100.0).round() as i32);
    let w = ui.as_weak();
    // La finestra vera nasce con il ciclo degli eventi: si applica al primo giro.
    slint::Timer::single_shot(Duration::from_millis(0), move || {
        if let Some(ui) = w.upgrade() {
            BASE.set(ui.window().scale_factor());
            apply(&ui);
        }
    });
    // Spostando la finestra su un monitor con un'altra scala, il sistema reimposta il fattore:
    // lo si prende come nuova base e si rimette lo zoom.
    let w = ui.as_weak();
    let timer = Box::leak(Box::new(slint::Timer::default()));
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(700), move || {
        let Some(ui) = w.upgrade() else { return };
        let base = BASE.get();
        if base <= 0.0 {
            return;
        }
        let now = ui.window().scale_factor();
        if (now - base * ZOOM.get()).abs() > 0.001 {
            BASE.set(now);
            apply(&ui);
        }
    });
}

/// `d` = +1 / -1 per il passo successivo o precedente, 0 per tornare al 100%. Restituisce lo zoom nuovo.
pub fn step(ui: &AppWindow, d: i32) -> f32 {
    let cur = ZOOM.get();
    let next = match d {
        0 => 1.0,
        d if d > 0 => STEPS.iter().copied().find(|s| *s > cur + 0.001).unwrap_or(cur),
        _ => STEPS.iter().rev().copied().find(|s| *s < cur - 0.001).unwrap_or(cur),
    };
    ZOOM.set(next);
    ui.set_zoom_percent((next * 100.0).round() as i32);
    apply(ui);
    next
}

fn apply(ui: &AppWindow) {
    let base = BASE.get();
    if base <= 0.0 {
        return;
    }
    let scale = base * ZOOM.get();
    let window = ui.window();
    if (window.scale_factor() - scale).abs() < 0.001 {
        return;
    }
    let physical = window.size();
    window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: scale });
    window.dispatch_event(WindowEvent::Resized { size: physical.to_logical(scale) });
    window.request_redraw();
}

#[cfg(test)]
mod tests {
    use super::STEPS;

    #[test]
    fn steps_are_sorted_and_include_100() {
        assert!(STEPS.windows(2).all(|w| w[0] < w[1]));
        assert!(STEPS.contains(&1.0));
        assert_eq!(STEPS[0], crate::config::ZOOM_MIN);
        assert_eq!(STEPS[STEPS.len() - 1], crate::config::ZOOM_MAX);
    }
}
