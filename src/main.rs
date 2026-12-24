mod detail;
mod search;
mod settings;
mod window;

use aurbreak::client::{self, AurPackage, DetailPackage, FetchError, RssPackage, SearchBy, SearchResult};
use aurbreak::storage;
use aurbreak::ui::{AppLogic, AppState, AppWindow, Theme};
use aurbreak::{
    apply_filter, apply_filter_fresh, apply_search_page, build_lower, format_duration,
};
use slint::{ComponentHandle, VecModel};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

#[allow(clippy::enum_variant_names, clippy::large_enum_variant)]
enum BackgroundMsg {
    LastUpdatedFetched(Result<Vec<AurPackage>, FetchError>),
    RssFetched(Result<Vec<RssPackage>, FetchError>),
    SearchFetched(u64, Result<SearchResult, FetchError>),
    SuggestFetched(u64, Result<Vec<String>, FetchError>),
    DetailFetched(u64, Result<DetailPackage, FetchError>),
}

/// Pause network actions after a 429. Returns true when the error was a rate limit.
fn handle_rate_limit(state: &AppState, err: &FetchError) -> bool {
    if err.is_rate_limited() {
        state.set_rate_limited(true);
        state.set_status_text(
            "AUR rate limit hit. Refresh and search are paused for 10 seconds.".into(),
        );
        true
    } else {
        false
    }
}

type Job = Box<dyn FnOnce() + Send + 'static>;

/// Small fixed-size worker pool so bursts of requests cannot create many OS threads.
struct WorkerPool {
    tx: Mutex<mpsc::Sender<Job>>,
}

impl WorkerPool {
    fn new(workers: usize) -> Self {
        let (tx, rx) = mpsc::channel::<Job>();
        let rx = Arc::new(Mutex::new(rx));
        for i in 0..workers {
            let rx = Arc::clone(&rx);
            let _ = thread::Builder::new()
                .name(format!("aurbreak-worker-{i}"))
                .spawn(move || loop {
                    let job = match rx.lock() {
                        Ok(guard) => guard.recv(),
                        Err(_) => break,
                    };
                    match job {
                        Ok(job) => job(),
                        Err(_) => break,
                    }
                });
        }
        Self {
            tx: Mutex::new(tx),
        }
    }

    fn spawn<F: FnOnce() + Send + 'static>(&self, job: F) {
        if let Ok(tx) = self.tx.lock() {
            let _ = tx.send(Box::new(job));
        }
    }
}

/// Cached package list and fetch time for one tab.
#[derive(Default)]
struct TabData {
    packages: Vec<AurPackage>,
    /// Lowercase search text, one entry per package in the same order.
    lower: Vec<String>,
    fetched_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl TabData {
    fn set_packages(&mut self, packages: Vec<AurPackage>) {
        self.lower = build_lower(&packages);
        self.packages = packages;
    }
}

/// How long each feed stays fresh before the next tab visit refetches it.
const LAST_UPDATED_MAX_AGE_SECS: i64 = 6 * 60 * 60;
const RSS_MAX_AGE_SECS: i64 = 5 * 60;

/// State shared between the UI thread and background worker threads.
struct Shared {
    ui: slint::Weak<AppWindow>,
    tabs: Mutex<[TabData; 3]>,
    /// Saved ScrollView offset for each tab (0 = Last Modified, 1 = Newest, 2 = Search).
    scroll_y: Mutex<[f32; 3]>,
    search_seq: AtomicU64,
    suggest_seq: AtomicU64,
    detail_seq: AtomicU64,
    pool: WorkerPool,
}

type MsgRx = Arc<Mutex<mpsc::Receiver<BackgroundMsg>>>;

fn next_id(counter: &AtomicU64) -> u64 {
    counter.fetch_add(1, Ordering::SeqCst).wrapping_add(1)
}

fn current_id(counter: &AtomicU64) -> u64 {
    counter.load(Ordering::SeqCst)
}

/// Run `job` on a background thread, send its message, then wake the UI thread
/// with `invoke_from_event_loop` so no polling timer is needed.
fn spawn_bg<F>(shared: &Arc<Shared>, rx: &MsgRx, tx: &mpsc::Sender<BackgroundMsg>, job: F)
where
    F: FnOnce() -> BackgroundMsg + Send + 'static,
{
    let shared_worker = Arc::clone(shared);
    let rx = Arc::clone(rx);
    let tx = tx.clone();
    shared.pool.spawn(move || {
        let msg = job();
        let _ = tx.send(msg);
        let shared2 = Arc::clone(&shared_worker);
        let rx2 = Arc::clone(&rx);
        let _ = slint::invoke_from_event_loop(move || drain_messages(&shared2, &rx2));
    });
}

/// Runs on the UI thread: handle every message that is ready.
fn drain_messages(shared: &Arc<Shared>, rx: &MsgRx) {
    let Some(app) = shared.ui.upgrade() else {
        return;
    };
    loop {
        let msg = {
            let Ok(guard) = rx.lock() else {
                break;
            };
            guard.try_recv()
        };
        let Ok(msg) = msg else {
            break;
        };
        handle_message(&app, shared, msg);
    }
}

fn handle_message(app: &AppWindow, shared: &Shared, msg: BackgroundMsg) {
    let state = app.global::<AppState>();
    match msg {
        BackgroundMsg::LastUpdatedFetched(res) => {
            state.set_last_updated_loading(false);

            // Store the result in tab 0 and show it only when that tab is active.
            match res {
                Ok(pkgs) => {
                    let count = pkgs.len();
                    let filter = state.get_search_filter().to_string();
                    let active = state.get_active_tab();
                    {
                        let mut tabs = shared.tabs.lock().unwrap();
                        tabs[0].set_packages(pkgs);
                        tabs[0].fetched_at = Some(chrono::Utc::now());
                        if active == 0 {
                            apply_filter(app, &tabs[0].packages, &tabs[0].lower, &filter);
                        }
                    }
                    if active == 0 {
                        state.set_last_fetched_str("just now".into());
                        state.set_status_text(
                            format!("Fetched {} packages successfully.", count).into(),
                        );
                    }
                }
                Err(err) => {
                    if !handle_rate_limit(&state, &err) && state.get_active_tab() == 0 {
                        state.set_status_text(format!("Fetch failed: {}", err).into());
                    }
                }
            }
        }
        BackgroundMsg::RssFetched(res) => {
            state.set_rss_loading(false);

            match res {
                Ok(rss_pkgs) => {
                    let aur_pkgs: Vec<AurPackage> = rss_pkgs
                        .into_iter()
                        .map(|r| AurPackage {
                            name: r.name,
                            version: "new".to_string(),
                            votes: 0,
                            popularity: 0.0,
                            description: r.description,
                            maintainer: "".to_string(),
                            updated_str: r.pub_date,
                            updated_utc: None,
                        })
                        .collect();

                    let count = aur_pkgs.len();
                    let filter = state.get_search_filter().to_string();
                    let active = state.get_active_tab();
                    {
                        let mut tabs = shared.tabs.lock().unwrap();
                        tabs[1].set_packages(aur_pkgs);
                        tabs[1].fetched_at = Some(chrono::Utc::now());
                        if active == 1 {
                            apply_filter(app, &tabs[1].packages, &tabs[1].lower, &filter);
                        }
                    }
                    if active == 1 {
                        state.set_last_fetched_str("just now".into());
                        state.set_status_text(
                            format!("Fetched {} RSS submission items.", count).into(),
                        );
                    }
                }
                Err(err) => {
                    if !handle_rate_limit(&state, &err) && state.get_active_tab() == 1 {
                        state.set_status_text(format!("RSS fetch failed: {}", err).into());
                    }
                }
            }
        }
        BackgroundMsg::SearchFetched(id, res) => {
            if id != current_id(&shared.search_seq) {
                return;
            }
            state.set_search_loading(false);

            let active = state.get_active_tab() == 2;
            match res {
                Ok(search_result) => {
                    let aur_pkgs: Vec<AurPackage> = search_result
                        .results
                        .into_iter()
                        .map(|p| AurPackage {
                            name: p.name,
                            version: p.version,
                            votes: p.num_votes,
                            popularity: p.popularity,
                            description: p.description.unwrap_or_default(),
                            maintainer: p.maintainer.unwrap_or_default(),
                            updated_str: {
                                let dt = chrono::DateTime::from_timestamp(p.last_modified, 0);
                                dt.map(|d| d.format("%Y-%m-%d %H:%M (UTC)").to_string())
                                    .unwrap_or_default()
                            },
                            updated_utc: chrono::DateTime::from_timestamp(p.last_modified, 0),
                        })
                        .collect();

                    // Reset to page 1 on every new search result, then slice.
                    state.set_search_page(1);
                    state.set_search_error("".into()); // clear any prior error
                    // Use the returned item count for both the page count
                    // and the page-size handler so they always agree.
                    let actual_count = aur_pkgs.len() as i32;
                    state.set_search_result_count(actual_count);
                    let page_size = state.get_search_page_size().max(1);
                    state.set_search_total_pages(
                        ((actual_count as f64) / (page_size as f64)).ceil().max(1.0) as i32,
                    );
                    {
                        let mut tabs = shared.tabs.lock().unwrap();
                        tabs[2].set_packages(aur_pkgs);
                        tabs[2].fetched_at = Some(chrono::Utc::now());
                        if active {
                            // Show only the first page of results.
                            apply_search_page(app, &tabs[2].packages);
                        }
                    }

                    if active {
                        state.set_last_fetched_str("just now".into());
                        state.set_status_text(format!("Found {} packages.", actual_count).into());
                    }
                }
                Err(err) => {
                    let limited = handle_rate_limit(&state, &err);
                    if active && !limited {
                        state.set_status_text(format!("Search failed: {}", err).into());
                    }
                    state.set_search_error(err.to_string().into());
                }
            }
        }
        BackgroundMsg::SuggestFetched(id, res) => {
            if id != current_id(&shared.suggest_seq) {
                return;
            }
            match res {
                Ok(suggestions) => {
                    let shared_strings: Vec<slint::SharedString> =
                        suggestions.into_iter().map(|s| s.into()).collect();
                    state.set_suggestions(slint::ModelRc::new(slint::VecModel::from(
                        shared_strings,
                    )));
                }
                Err(err) => {
                    handle_rate_limit(&state, &err);
                }
            }
        }
        BackgroundMsg::DetailFetched(id, res) => {
            if id != current_id(&shared.detail_seq) || !state.get_show_detail() {
                return;
            }
            match res {
                Ok(detail) => {
                    state.set_show_detail(true);
                    state.set_detail_name(detail.name.into());
                    state.set_detail_version(detail.version.into());
                    state.set_detail_description(detail.description.into());
                    state.set_detail_maintainer(detail.maintainer.into());
                    state.set_detail_votes(detail.votes);
                    state.set_detail_popularity(detail.popularity as f32);
                    state.set_detail_url(detail.url.into());
                    state.set_detail_license(detail.license.join(", ").into());

                    let depends: Vec<slint::SharedString> =
                        detail.depends.into_iter().map(|s| s.into()).collect();
                    state
                        .set_detail_depends(slint::ModelRc::new(slint::VecModel::from(depends)));

                    let make_depends: Vec<slint::SharedString> =
                        detail.make_depends.into_iter().map(|s| s.into()).collect();
                    state.set_detail_make_depends(slint::ModelRc::new(slint::VecModel::from(
                        make_depends,
                    )));

                    let opt_depends: Vec<slint::SharedString> =
                        detail.opt_depends.into_iter().map(|s| s.into()).collect();
                    state.set_detail_opt_depends(slint::ModelRc::new(slint::VecModel::from(
                        opt_depends,
                    )));

                    let check_depends: Vec<slint::SharedString> = detail
                        .check_depends
                        .into_iter()
                        .map(|s| s.into())
                        .collect();
                    state.set_detail_check_depends(slint::ModelRc::new(slint::VecModel::from(
                        check_depends,
                    )));

                    let provides: Vec<slint::SharedString> =
                        detail.provides.into_iter().map(|s| s.into()).collect();
                    state
                        .set_detail_provides(slint::ModelRc::new(slint::VecModel::from(provides)));

                    let conflicts: Vec<slint::SharedString> =
                        detail.conflicts.into_iter().map(|s| s.into()).collect();
                    state.set_detail_conflicts(slint::ModelRc::new(slint::VecModel::from(
                        conflicts,
                    )));

                    let replaces: Vec<slint::SharedString> =
                        detail.replaces.into_iter().map(|s| s.into()).collect();
                    state
                        .set_detail_replaces(slint::ModelRc::new(slint::VecModel::from(replaces)));

                    let groups: Vec<slint::SharedString> =
                        detail.groups.into_iter().map(|s| s.into()).collect();
                    state.set_detail_groups(slint::ModelRc::new(slint::VecModel::from(groups)));

                    let keywords: Vec<slint::SharedString> =
                        detail.keywords.into_iter().map(|s| s.into()).collect();
                    state
                        .set_detail_keywords(slint::ModelRc::new(slint::VecModel::from(keywords)));

                    let co_maintainers: Vec<slint::SharedString> = detail
                        .co_maintainers
                        .into_iter()
                        .map(|s| s.into())
                        .collect();
                    state.set_detail_co_maintainers(slint::ModelRc::new(slint::VecModel::from(
                        co_maintainers,
                    )));
                    state.set_detail_submitter(detail.submitter.into());
                    state.set_detail_first_submitted(
                        chrono::DateTime::from_timestamp(detail.first_submitted, 0)
                            .map(|d| d.format("%Y-%m-%d %H:%M UTC").to_string())
                            .unwrap_or_default()
                            .into(),
                    );
                    state.set_detail_last_modified(
                        chrono::DateTime::from_timestamp(detail.last_modified, 0)
                            .map(|d| d.format("%Y-%m-%d %H:%M UTC").to_string())
                            .unwrap_or_default()
                            .into(),
                    );
                    state.set_detail_out_of_date(
                        detail
                            .out_of_date
                            .and_then(|ts| chrono::DateTime::from_timestamp(ts, 0))
                            .map(|d| d.format("%Y-%m-%d %H:%M UTC").to_string())
                            .unwrap_or_default()
                            .into(),
                    );
                }
                Err(err) => {
                    if !handle_rate_limit(&state, &err) {
                        state.set_status_text(format!("Detail fetch failed: {}", err).into());
                    }
                }
            }
        }
    }
}

fn main() {
    let ui = AppWindow::new().expect("Failed to create Slint window");
    let (tx, rx) = mpsc::channel::<BackgroundMsg>();
    let rx: MsgRx = Arc::new(Mutex::new(rx));
    let shared = Arc::new(Shared {
        ui: ui.as_weak(),
        tabs: Mutex::new(std::array::from_fn(|_| TabData::default())),
        scroll_y: Mutex::new([0.0; 3]),
        // Monotonic ids invalidate late replies from older requests.
        search_seq: AtomicU64::new(0),
        suggest_seq: AtomicU64::new(0),
        detail_seq: AtomicU64::new(0),
        pool: WorkerPool::new(4),
    });

    // Load saved settings & cache stats
    let config = storage::load_config();
    {
        let state = ui.global::<AppState>();
        let (cache_path, cache_size) = storage::cache_stats();
        state.set_cache_path(cache_path.into());
        state.set_cache_size_str(cache_size.into());
        state.set_aur_helper(config.aur_helper.into());
        state.set_default_search_by(config.default_search_by);
        state.set_search_by(config.default_search_by);
        state.set_search_page_size(config.search_page_size);
        ui.global::<Theme>().set_theme_mode(config.theme_mode);

        // Restore the saved window geometry.
        let window = ui.window();
        window.set_size(slint::LogicalSize::new(
            config.window_width as f32,
            config.window_height as f32,
        ));
        if let (Some(x), Some(y)) = (config.window_x, config.window_y) {
            window.set_position(slint::PhysicalPosition::new(x, y));
        }
        if config.maximized {
            window.set_maximized(true);
        }

        // Restore persisted search history into the UI model.
        let hist: Vec<slint::SharedString> = storage::load_history()
            .into_iter()
            .map(|s| s.into())
            .collect();
        state.set_search_history(slint::ModelRc::new(slint::VecModel::from(hist)));

        // Inject the build-time version string so the About panel in Settings
        // always reflects the actual binary version rather than a hardcoded default.
        state.set_app_version(env!("CARGO_PKG_VERSION").into());
    }

    // Offline-first: paint from the local cache immediately, then refresh in
    // the background if the cache is empty or stale (older than 6 hours).
    let cached = match storage::load() {
        storage::LoadOutcome::Loaded(loaded) => {
            let age = chrono::Utc::now().signed_duration_since(loaded.fetched_at);
            let state = ui.global::<AppState>();
            state.set_last_fetched_str(format!("cached {} ago", format_duration(age)).into());
            {
                let mut tabs = shared.tabs.lock().unwrap();
                tabs[0].set_packages(loaded.packages.clone());
                tabs[0].fetched_at = Some(loaded.fetched_at);
            }
            apply_filter_fresh(&ui, &loaded.packages, "");
            Some((loaded.packages, age))
        }
        _ => None,
    };

    match cached {
        None => {
            // No cache on disk yet — fetch immediately.
            trigger_last_updated_fetch(&ui, &shared, &rx, &tx);
        }
        Some((_, age)) if age > chrono::Duration::hours(6) => {
            // Cache is stale; refresh in the background while the stale data
            // remains visible so the app feels instant.
            trigger_last_updated_fetch(&ui, &shared, &rx, &tx);
        }
        Some(_) => {
            // Cache is fresh — nothing to do until the user manually refreshes.
        }
    }

    window::register(&ui);
    settings::register(&ui, &shared);
    search::register(&ui, &shared, &rx, &tx);
    detail::register(&ui, &shared, &rx, &tx);

    ui.run().expect("Failed to run Slint app");
}

/// Store the current window size, position and maximized state.
fn save_window_state(app: &AppWindow) {
    let window = app.window();
    let logical_size = window.size().to_logical(window.scale_factor());
    let position = window.position();
    let mut cfg = storage::load_config();
    cfg.window_width = logical_size.width.round() as i32;
    cfg.window_height = logical_size.height.round() as i32;
    cfg.window_x = Some(position.x);
    cfg.window_y = Some(position.y);
    cfg.maximized = window.is_maximized();
    storage::save_config(&cfg);
}

fn trigger_last_updated_fetch(
    app: &AppWindow,
    shared: &Arc<Shared>,
    rx: &MsgRx,
    tx: &mpsc::Sender<BackgroundMsg>,
) {
    let state = app.global::<AppState>();
    if state.get_rate_limited() {
        return;
    }
    state.set_last_updated_loading(true);
    state.set_status_text("Fetching latest modified packages from aur.archlinux.org…".into());

    spawn_bg(shared, rx, tx, || {
        let res = client::fetch_last_updated();
        // Write the cache on the worker thread so the UI thread never blocks on disk.
        if let Ok(pkgs) = &res {
            storage::save(pkgs, chrono::Utc::now());
        }
        BackgroundMsg::LastUpdatedFetched(res)
    });
}

fn trigger_rss_fetch(
    app: &AppWindow,
    shared: &Arc<Shared>,
    rx: &MsgRx,
    tx: &mpsc::Sender<BackgroundMsg>,
) {
    let state = app.global::<AppState>();
    if state.get_rate_limited() {
        return;
    }
    state.set_rss_loading(true);
    state.set_status_text("Fetching newest RSS submissions from aur.archlinux.org…".into());

    spawn_bg(shared, rx, tx, || {
        let res = client::fetch_rss_newest();
        BackgroundMsg::RssFetched(res)
    });
}
