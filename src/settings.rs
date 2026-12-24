use super::*;
use slint::ComponentHandle;

/// Register settings and preference callbacks.
pub fn register(ui: &AppWindow, shared: &Arc<Shared>) {
    let ui_weak = ui.as_weak();
    ui.global::<AppLogic>().on_toggle_settings(move || {
        if let Some(app) = ui_weak.upgrade() {
            let state = app.global::<AppState>();
            let curr = state.get_show_settings();
            state.set_show_settings(!curr);
            if !curr {
                let (p, s) = storage::cache_stats();
                state.set_cache_path(p.into());
                state.set_cache_size_str(s.into());
            }
        }
    });

    let ui_weak = ui.as_weak();
    ui.global::<AppLogic>().on_close_settings(move || {
        if let Some(app) = ui_weak.upgrade() {
            app.global::<AppState>().set_show_settings(false);
        }
    });

    let ui_weak = ui.as_weak();
    ui.global::<AppLogic>()
        .on_theme_mode_changed(move |mode| {
            if let Some(app) = ui_weak.upgrade() {
                app.global::<Theme>().set_theme_mode(mode);
                let mut cfg = storage::load_config();
                cfg.theme_mode = mode;
                storage::save_config(&cfg);
            }
        });

    ui.global::<AppLogic>()
        .on_aur_helper_changed(move |helper| {
            let mut cfg = storage::load_config();
            cfg.aur_helper = helper.to_string();
            storage::save_config(&cfg);
        });

    ui.global::<AppLogic>()
        .on_default_search_by_changed(move |by| {
            let mut cfg = storage::load_config();
            cfg.default_search_by = by;
            storage::save_config(&cfg);
        });

    let ui_weak = ui.as_weak();
    let shared = Arc::clone(shared);
    ui.global::<AppLogic>()
        .on_search_page_size_changed(move |size| {
            if let Some(app) = ui_weak.upgrade() {
                let state = app.global::<AppState>();
                let count = state.get_search_result_count();
                if count > 0 && size > 0 {
                    // Recalculate total pages and reset to page 1.
                    state.set_search_page(1);
                    state.set_search_total_pages(
                        ((count as f64) / (size as f64)).ceil().max(1.0) as i32,
                    );
                    // Re-slice the existing results for the new page size.
                    let tabs = shared.tabs.lock().unwrap();
                    apply_search_page(&app, &tabs[2].packages);
                }
                let mut cfg = storage::load_config();
                cfg.search_page_size = size;
                storage::save_config(&cfg);
            }
        });

    let ui_weak = ui.as_weak();
    ui.global::<AppLogic>().on_clear_cache_requested(move || {
        if let Some(app) = ui_weak.upgrade() {
            let state = app.global::<AppState>();
            let _ = storage::clear_cache();
            let (p, s) = storage::cache_stats();
            state.set_cache_path(p.into());
            state.set_cache_size_str(s.into());
            state.set_status_text("Local cache cleared successfully.".into());
        }
    });
}
