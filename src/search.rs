use super::*;
use slint::ComponentHandle;
use std::cell::RefCell;
use std::rc::Rc;

/// Register the filter, tab, search, suggestion and retry callbacks.
pub fn register(
    ui: &AppWindow,
    shared: &Arc<Shared>,
    rx: &MsgRx,
    tx: &mpsc::Sender<BackgroundMsg>,
) {
    // Filter callback handler
    // Debounce filter edits by 100 ms so typing does not rebuild the list on
    // every keystroke.
    let ui_weak = ui.as_weak();
    let shared_filter = Arc::clone(shared);
    let filter_timer = Rc::new(RefCell::new(slint::Timer::default()));
    ui.global::<AppLogic>().on_filter_changed(move |_filter| {
        let ui_weak2 = ui_weak.clone();
        let shared2 = Arc::clone(&shared_filter);
        let timer_ref = filter_timer.clone();
        let new_timer = slint::Timer::default();
        new_timer.start(
            slint::TimerMode::SingleShot,
            std::time::Duration::from_millis(100),
            move || {
                if let Some(app) = ui_weak2.upgrade() {
                    let state = app.global::<AppState>();
                    let filter = state.get_search_filter().to_string();
                    let tab = state.get_active_tab().clamp(0, 2) as usize;
                    let tabs = shared2.tabs.lock().unwrap();
                    apply_filter(&app, &tabs[tab].packages, &tabs[tab].lower, &filter);
                }
            },
        );
        *timer_ref.borrow_mut() = new_timer;
    });

    // Callback handlers from AppLogic.
    let ui_weak = ui.as_weak();
    let tx_refresh = tx.clone();
    let rx_refresh = Arc::clone(rx);
    let shared_refresh = Arc::clone(shared);
    ui.global::<AppLogic>().on_refresh_requested(move || {
        if let Some(app) = ui_weak.upgrade() {
            let state = app.global::<AppState>();
            if state.get_rate_limited() {
                return;
            }
            let tab = state.get_active_tab();
            if tab == 0 {
                trigger_last_updated_fetch(&app, &shared_refresh, &rx_refresh, &tx_refresh);
            } else if tab == 1 {
                trigger_rss_fetch(&app, &shared_refresh, &rx_refresh, &tx_refresh);
            } else if tab == 2 {
                // Re-run current search
                let state = app.global::<AppState>();
                let query = state.get_search_query().to_string();
                if !query.is_empty() {
                    let search_by_idx = state.get_search_by() as usize;
                    let by = SearchBy::all()
                        .get(search_by_idx)
                        .copied()
                        .unwrap_or(SearchBy::NameDesc);
                    state.set_search_loading(true);
                    let id = next_id(&shared_refresh.search_seq);
                    let shared = Arc::clone(&shared_refresh);
                    let rx = Arc::clone(&rx_refresh);
                    let tx = tx_refresh.clone();
                    spawn_bg(&shared, &rx, &tx, move || {
                        let res = client::search_packages(&query, Some(by));
                        BackgroundMsg::SearchFetched(id, res)
                    });
                }
            }
        }
    });

    let ui_weak = ui.as_weak();
    let tx_tab = tx.clone();
    let rx_tab = Arc::clone(rx);
    let shared_tab = Arc::clone(shared);
    ui.global::<AppLogic>().on_tab_changed(move |new_tab| {
        if let Some(app) = ui_weak.upgrade() {
            let state = app.global::<AppState>();
            // Remember where the old tab was scrolled before switching.
            let old_tab = state.get_active_tab().clamp(0, 2) as usize;
            let saved_scroll = state.get_list_scroll_y();
            shared_tab.scroll_y.lock().unwrap()[old_tab] = saved_scroll;
            state.set_show_settings(false);
            state.set_active_tab(new_tab);
            state.set_search_filter("".into());
            // Fade in: drop opacity to 0; a Slint timer restores it next frame
            // so the animate declaration plays the transition.
            state.set_tab_opacity(0.0);
            if new_tab == 2 {
                // Show the last search results again instead of clearing them.
                let empty = {
                    let tabs = shared_tab.tabs.lock().unwrap();
                    apply_search_page(&app, &tabs[2].packages);
                    tabs[2].packages.is_empty()
                };
                if empty {
                    state.set_status_text("Enter a search query above to search AUR".into());
                }
            } else {
                // Restore this tab's own list without a network call.
                let stale = {
                    let tabs = shared_tab.tabs.lock().unwrap();
                    let tab = &tabs[new_tab as usize];
                    apply_filter(&app, &tab.packages, &tab.lower, "");
                    match tab.fetched_at {
                        None => true,
                        Some(fetched) => {
                            let max_age = if new_tab == 0 {
                                LAST_UPDATED_MAX_AGE_SECS
                            } else {
                                RSS_MAX_AGE_SECS
                            };
                            chrono::Utc::now().signed_duration_since(fetched)
                                > chrono::Duration::seconds(max_age)
                        }
                    }
                };
                if stale {
                    if new_tab == 0 {
                        if !state.get_last_updated_loading() {
                            trigger_last_updated_fetch(&app, &shared_tab, &rx_tab, &tx_tab);
                        }
                    } else if !state.get_rss_loading() {
                        trigger_rss_fetch(&app, &shared_tab, &rx_tab, &tx_tab);
                    }
                }
            }
            // Restore the new tab's saved scroll position after its list is shown.
            let new_idx = new_tab.clamp(0, 2) as usize;
            let restore = shared_tab.scroll_y.lock().unwrap()[new_idx];
            state.set_list_scroll_y(restore);
        }
    });

    ui.global::<AppLogic>().on_open_pkg_page(move |pkg_name| {
        let url = client::package_page_url(&pkg_name);
        // open::that() blocks on Linux until xdg-open exits (which can be
        // until the browser window closes). Use that_in_background() so the
        // UI thread is never stalled.
        let _ = open::that_in_background(&url);
    });

    ui.global::<AppLogic>().on_open_url(move |raw_url| {
        let s = raw_url.to_string();
        // Only open http/https URLs — reject file://, custom protocol handlers,
        // or anything a malicious AUR package metadata field could inject.
        if s.starts_with("https://") || s.starts_with("http://") {
            let _ = open::that_in_background(&s);
        }
    });

    // Search callback
    let ui_weak = ui.as_weak();
    let tx_search = tx.clone();
    let rx_search = Arc::clone(rx);
    let shared_search = Arc::clone(shared);
    ui.global::<AppLogic>()
        .on_search_requested(move |query, by, _page| {
            if let Some(app) = ui_weak.upgrade() {
                let state = app.global::<AppState>();
                if state.get_rate_limited() {
                    return;
                }
                let q = query.to_string();
                state.set_search_loading(true);
                state.set_search_error("".into()); // clear any prior error
                state.set_suggestions(slint::ModelRc::new(VecModel::default())); // dismiss dropdown
                state.set_status_text(format!("Searching for \"{}\"…", q).into());

                // Persist this query to search history immediately.
                storage::push_history(&q);
                // Reload history into state so chips update.
                let hist: Vec<slint::SharedString> = storage::load_history()
                    .into_iter()
                    .map(|s| s.into())
                    .collect();
                state.set_search_history(slint::ModelRc::new(slint::VecModel::from(hist)));

                let id = next_id(&shared_search.search_seq);
                let by = SearchBy::all()
                    .get(by as usize)
                    .copied()
                    .unwrap_or(SearchBy::NameDesc);
                let shared = Arc::clone(&shared_search);
                let rx = Arc::clone(&rx_search);
                let tx = tx_search.clone();
                spawn_bg(&shared, &rx, &tx, move || {
                    let res = client::search_packages(&q, Some(by));
                    BackgroundMsg::SearchFetched(id, res)
                });
            }
        });

    // Suggest callback — 300ms debounce so we don't fire a request on every
    // keystroke. We hold a single-shot timer in an Rc<RefCell> and restart it
    // on each call; only the final keystroke within the debounce window fires.
    let ui_weak = ui.as_weak();
    let tx_suggest = tx.clone();
    let rx_suggest = Arc::clone(rx);
    let shared_suggest = Arc::clone(shared);
    let debounce_timer = Rc::new(RefCell::new(slint::Timer::default()));
    ui.global::<AppLogic>().on_get_suggestions(move |prefix| {
        let prefix_str = prefix.to_string();
        // Every keystroke invalidates any earlier suggestion request.
        let id = next_id(&shared_suggest.suggest_seq);
        if prefix_str.len() < 2
            || ui_weak
                .upgrade()
                .is_some_and(|app| app.global::<AppState>().get_rate_limited())
        {
            // Cancel a pending debounce so an older longer prefix cannot fire.
            debounce_timer.borrow().stop();
            // Clear stale suggestions immediately when the input is too short.
            if let Some(app) = ui_weak.upgrade() {
                app.global::<AppState>()
                    .set_suggestions(slint::ModelRc::new(VecModel::default()));
            }
            return;
        }
        let tx = tx_suggest.clone();
        let rx = Arc::clone(&rx_suggest);
        let shared = Arc::clone(&shared_suggest);
        let ui_weak2 = ui_weak.clone();
        let timer_ref = debounce_timer.clone();
        // Restart the debounce window.
        let new_timer = slint::Timer::default();
        new_timer.start(
            slint::TimerMode::SingleShot,
            std::time::Duration::from_millis(300),
            move || {
                // If the UI is gone by the time the timer fires, skip.
                if ui_weak2.upgrade().is_none() {
                    return;
                }
                let p = prefix_str.clone();
                let shared = Arc::clone(&shared);
                let rx = Arc::clone(&rx);
                let tx = tx.clone();
                spawn_bg(&shared, &rx, &tx, move || {
                    let res = client::suggest_packages(&p);
                    BackgroundMsg::SuggestFetched(id, res)
                });
            },
        );
        *timer_ref.borrow_mut() = new_timer;
    });

    // Search page change callback — re-slice the already-fetched results for
    // the requested page. No new network request needed: AUR RPC v5 returns
    // all results in a single response.
    let ui_weak = ui.as_weak();
    let shared_page = Arc::clone(shared);
    ui.global::<AppLogic>().on_search_page_changed(move |page| {
        if let Some(app) = ui_weak.upgrade() {
            let state = app.global::<AppState>();
            if state.get_search_query().is_empty() {
                return;
            }
            state.set_search_page(page);
            let tabs = shared_page.tabs.lock().unwrap();
            apply_search_page(&app, &tabs[2].packages);
        }
    });

    // Search by changed callback
    let ui_weak = ui.as_weak();
    let tx_by = tx.clone();
    let rx_by = Arc::clone(rx);
    let shared_by = Arc::clone(shared);
    ui.global::<AppLogic>().on_search_by_changed(move |by| {
        if let Some(app) = ui_weak.upgrade() {
            let state = app.global::<AppState>();
            if state.get_rate_limited() {
                return;
            }
            let query = state.get_search_query().to_string();
            if query.is_empty() {
                return;
            }
            let by = SearchBy::all()
                .get(by as usize)
                .copied()
                .unwrap_or(SearchBy::NameDesc);
            state.set_search_loading(true);
            let id = next_id(&shared_by.search_seq);
            let shared = Arc::clone(&shared_by);
            let rx = Arc::clone(&rx_by);
            let tx = tx_by.clone();
            spawn_bg(&shared, &rx, &tx, move || {
                let res = client::search_packages(&query, Some(by));
                BackgroundMsg::SearchFetched(id, res)
            });
        }
    });

    // Clear search history callback
    let ui_weak = ui.as_weak();
    ui.global::<AppLogic>().on_clear_search_history(move || {
        storage::clear_history();
        if let Some(app) = ui_weak.upgrade() {
            app.global::<AppState>()
                .set_search_history(slint::ModelRc::new(VecModel::default()));
        }
    });

    // Retry last search callback — re-runs the current query with the current
    // search-by setting. Used by the error state retry button.
    let ui_weak = ui.as_weak();
    let tx_retry = tx.clone();
    let rx_retry = Arc::clone(rx);
    let shared_retry = Arc::clone(shared);
    ui.global::<AppLogic>().on_retry_search(move || {
        if let Some(app) = ui_weak.upgrade() {
            let state = app.global::<AppState>();
            if state.get_rate_limited() {
                return;
            }
            let query = state.get_search_query().to_string();
            if query.is_empty() {
                return;
            }
            let by = SearchBy::all()
                .get(state.get_search_by() as usize)
                .copied()
                .unwrap_or(SearchBy::NameDesc);
            state.set_search_loading(true);
            state.set_search_error("".into());
            state.set_status_text(format!("Retrying search for \"{}\"…", query).into());
            let id = next_id(&shared_retry.search_seq);
            let shared = Arc::clone(&shared_retry);
            let rx = Arc::clone(&rx_retry);
            let tx = tx_retry.clone();
            spawn_bg(&shared, &rx, &tx, move || {
                let res = client::search_packages(&query, Some(by));
                BackgroundMsg::SearchFetched(id, res)
            });
        }
    });

    // Dismiss suggestions (e.g. Esc pressed in search input)
    let ui_weak = ui.as_weak();
    let shared_dismiss = Arc::clone(shared);
    ui.global::<AppLogic>().on_dismiss_suggestions(move || {
        next_id(&shared_dismiss.suggest_seq);
        if let Some(app) = ui_weak.upgrade() {
            app.global::<AppState>()
                .set_suggestions(slint::ModelRc::new(VecModel::default()));
        }
    });
}
