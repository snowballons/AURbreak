use super::*;
use slint::ComponentHandle;

/// Register the header window-control callbacks.
pub fn register(ui: &AppWindow) {
    let ui_weak = ui.as_weak();
    ui.global::<AppLogic>().on_window_minimize(move || {
        if let Some(app) = ui_weak.upgrade() {
            app.window().set_minimized(true);
        }
    });

    let ui_weak = ui.as_weak();
    ui.global::<AppLogic>().on_window_toggle_maximize(move || {
        if let Some(app) = ui_weak.upgrade() {
            let window = app.window();
            window.set_maximized(!window.is_maximized());
            save_window_state(&app);
        }
    });

    let ui_weak = ui.as_weak();
    ui.global::<AppLogic>().on_window_close(move || {
        if let Some(app) = ui_weak.upgrade() {
            save_window_state(&app);
            let _ = app.window().hide();
        }
        let _ = slint::quit_event_loop();
    });
}
