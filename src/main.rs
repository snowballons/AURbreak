slint::include_modules!();

mod client;
mod storage;

use client::{AurPackage, DetailPackage, FetchError, RssPackage, SearchBy, SearchResult};
use slint::VecModel;
use std::cell::RefCell;
use std::rc::Rc;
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

fn search_haystack(p: &AurPackage) -> String {
    format!("{}\n{}\n{}", p.name, p.description, p.maintainer).to_lowercase()
}

fn build_lower(packages: &[AurPackage]) -> Vec<String> {
    packages.iter().map(search_haystack).collect()
}

/// Return the packages that match the text filter. Each haystack is the
/// precomputed lowercase search text for the package at the same index.
fn filter_packages<'a>(
    packages: &'a [AurPackage],
    lower: &[String],
    filter: &str,
) -> Vec<&'a AurPackage> {
    let trimmed = filter.trim();
    if trimmed.is_empty() {
        return packages.iter().collect();
    }
    let q = trimmed.to_lowercase();
    lower
        .iter()
        .zip(packages.iter())
        .filter(|(haystack, _)| haystack.contains(&q))
        .map(|(_, pkg)| pkg)
        .collect()
}

/// Pick the slice of search results shown on one page. Page numbers start at 1.
fn search_page_slice(all: &[AurPackage], page: i32, page_size: i32) -> &[AurPackage] {
    let page_size = page_size.max(1) as usize;
    let page = (page.max(1) as usize) - 1;
    let start = page.saturating_mul(page_size);
    if start >= all.len() {
        return &[];
    }
    let end = start.saturating_add(page_size).min(all.len());
    &all[start..end]
}

/// Apply the text filter using a precomputed lowercase search text per package.
fn apply_filter(app: &AppWindow, packages: &[AurPackage], lower: &[String], filter: &str) {
    let state = app.global::<AppState>();
    state.set_total_items_count(packages.len() as i32);
    let matched = filter_packages(packages, lower, filter);
    state.set_displayed_items_count(matched.len() as i32);
    state.set_packages(slint::ModelRc::new(packages_to_model(matched.into_iter())));
    // A changed filter starts the list at the top again.
    state.set_list_scroll_y(0.0);
}

/// Convenience for static lists (snapshots): build the index and apply once.
fn apply_filter_fresh(app: &AppWindow, packages: &[AurPackage], filter: &str) {
    let lower = build_lower(packages);
    apply_filter(app, packages, &lower, filter);
}

/// Apply client-side pagination to search results.
///
/// AUR RPC v5 returns all matching results in a single response with no
/// server-side paging. We slice the full result set here so the UI shows
/// only the items for the current page.
///
/// `all_results` must be the complete unfiltered result set from the last
/// search. The current page and page size are read from `AppState`.
fn apply_search_page(app: &AppWindow, all_results: &[AurPackage]) {
    let state = app.global::<AppState>();
    let slice = search_page_slice(
        all_results,
        state.get_search_page(),
        state.get_search_page_size(),
    );
    state.set_packages(slint::ModelRc::new(packages_to_model(slice.iter())));
    state.set_displayed_items_count(slice.len() as i32);
    state.set_total_items_count(all_results.len() as i32);
    // A page change starts the list at the top again.
    state.set_list_scroll_y(0.0);
}

pub fn save_snapshot(ui: &AppWindow, output_path: &str) -> Result<(), Box<dyn std::error::Error>> {
    ui.window().set_size(slint::LogicalSize::new(1080.0, 720.0));
    ui.show()?;
    let pix = ui.window().take_snapshot()?;
    let ppm_path = format!("{output_path}.ppm");
    let mut file = std::fs::File::create(&ppm_path)?;
    use std::io::Write;
    write!(file, "P6\n{} {}\n255\n", pix.width(), pix.height())?;
    let mut bytes = Vec::with_capacity((pix.width() * pix.height() * 3) as usize);
    for pixel in pix.as_slice() {
        bytes.push(pixel.r);
        bytes.push(pixel.g);
        bytes.push(pixel.b);
    }
    file.write_all(&bytes)?;
    drop(file);
    let status = std::process::Command::new("convert")
        .args([&ppm_path, output_path])
        .status()?;
    let _ = std::fs::remove_file(ppm_path);
    if !status.success() {
        return Err(format!("convert command failed with status: {status}").into());
    }
    Ok(())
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
    // Headless snapshot mode for visual verification & screenshots
    if let Some(_target) = std::env::args().nth(1).filter(|a| a == "--snapshot") {
        let out_dir = std::env::args()
            .nth(2)
            .unwrap_or_else(|| "/tmp".to_string());
        let _ = std::fs::create_dir_all(&out_dir);
        println!("Generating snapshots in {out_dir}...");

        let mock_pkgs = vec![
            AurPackage {
                name: "visual-studio-code-bin".to_string(),
                version: "1.96.2-1".to_string(),
                votes: 2450,
                popularity: 42.15,
                description: "Visual Studio Code. Code editing. Redefined. Official binary package"
                    .to_string(),
                maintainer: "dpeukert".to_string(),
                updated_str: "2026-11-06 18:24 (UTC)".to_string(),
                updated_utc: None,
            },
            AurPackage {
                name: "yay".to_string(),
                version: "12.4.2-1".to_string(),
                votes: 4120,
                popularity: 68.30,
                description: "Yet another yogurt. Pacman wrapper and AUR helper written in Go"
                    .to_string(),
                maintainer: "Morganamilo".to_string(),
                updated_str: "2026-11-05 14:10 (UTC)".to_string(),
                updated_utc: None,
            },
            AurPackage {
                name: "spotify".to_string(),
                version: "1.2.53.440-1".to_string(),
                votes: 3890,
                popularity: 55.40,
                description: "A proprietary music streaming service".to_string(),
                maintainer: "gromit".to_string(),
                updated_str: "2026-11-04 09:12 (UTC)".to_string(),
                updated_utc: None,
            },
            AurPackage {
                name: "google-chrome".to_string(),
                version: "131.0.6778.85-1".to_string(),
                votes: 3120,
                popularity: 38.90,
                description: "The popular and trusted web browser by Google (stable channel)"
                    .to_string(),
                maintainer: "antonio".to_string(),
                updated_str: "2026-11-03 22:05 (UTC)".to_string(),
                updated_utc: None,
            },
            AurPackage {
                name: "rust-analyzer-bin".to_string(),
                version: "2026-11-04-1".to_string(),
                votes: 820,
                popularity: 14.50,
                description: "A modular compiler frontend for the Rust language (binary release)"
                    .to_string(),
                maintainer: "orhun".to_string(),
                updated_str: "2026-11-04 11:30 (UTC)".to_string(),
                updated_utc: None,
            },
        ];

        let ui_main = AppWindow::new().expect("Failed to create snapshot window");
        let state = ui_main.global::<AppState>();
        state.set_active_tab(0);
        state.set_last_fetched_str("just now".into());
        state.set_status_text("Loaded 5 packages • Ready".into());
                    apply_filter_fresh(&ui_main, &mock_pkgs, "");

        if let Err(e) = save_snapshot(&ui_main, &format!("{out_dir}/aur-view-last-modified.png")) {
            eprintln!("Failed to save last-modified snapshot: {e}");
        }

        // Snapshot 2: Tab 2 (Search) with query and result
        let ui_search = AppWindow::new().expect("Failed to create search window");
        let state_search = ui_search.global::<AppState>();
        state_search.set_active_tab(2);
        state_search.set_search_query("telegram".into());
        state_search.set_search_result_count(1);
        state_search.set_search_page(1);
        state_search.set_search_total_pages(1);
        let search_pkgs = vec![AurPackage {
            name: "telegram-a-appimage".to_string(),
            version: "10.9.48-1".to_string(),
            votes: 18,
            popularity: 0.85,
            description: "Official Telegram Web client version A AppImage version".to_string(),
            maintainer: "alesar1".to_string(),
            updated_str: "2025-04-05 20:08 (UTC)".to_string(),
            updated_utc: None,
        }];
        apply_filter_fresh(&ui_search, &search_pkgs, "");
        state_search.set_status_text("Found 1 package.".into());
        if let Err(e) = save_snapshot(&ui_search, &format!("{out_dir}/aur-view-search.png")) {
            eprintln!("Failed to save search snapshot: {e}");
        }

        // Snapshot 3: Detail pane open side-by-side with search results
        let ui_detail = AppWindow::new().expect("Failed to create detail window");
        let state_detail = ui_detail.global::<AppState>();
        state_detail.set_active_tab(2);
        state_detail.set_search_query("telegram".into());
        state_detail.set_search_result_count(1);
        state_detail.set_search_page(1);
        state_detail.set_search_total_pages(1);
        apply_filter_fresh(&ui_detail, &search_pkgs, "");
        state_detail.set_status_text("Found 1 package.".into());
        state_detail.set_show_detail(true);
        state_detail.set_detail_name("telegram-a-appimage".into());
        state_detail.set_detail_version("10.9.48-1".into());
        state_detail.set_detail_description("Official Telegram Web client version A AppImage version. Provides a seamless desktop experience for Telegram Web A with native desktop notifications, media keys, and system tray integration.".into());
        state_detail.set_detail_url("https://web.telegram.org/a/".into());
        state_detail.set_detail_maintainer("alesar1".into());
        state_detail.set_detail_submitter("alesar1".into());
        state_detail.set_detail_votes(18);
        state_detail.set_detail_popularity(0.85);
        state_detail.set_detail_license("GPL-3.0-only".into());
        state_detail.set_detail_last_modified("2025-04-05 20:08 UTC".into());
        state_detail.set_detail_first_submitted("2024-01-15 12:00 UTC".into());
        state_detail.set_detail_depends(slint::ModelRc::new(slint::VecModel::from(vec![
            "zlib".into(),
            "glibc".into(),
            "fuse2".into(),
        ])));
        state_detail.set_detail_make_depends(slint::ModelRc::new(slint::VecModel::from(vec![
            "squashfs-tools".into(),
        ])));
        state_detail.set_detail_opt_depends(slint::ModelRc::new(slint::VecModel::from(vec![
            "libnotify: Desktop notifications support".into(),
        ])));
        if let Err(e) = save_snapshot(&ui_detail, &format!("{out_dir}/aur-view-detail.png")) {
            eprintln!("Failed to save detail snapshot: {e}");
        }

        // Snapshot 4: Dark mode preview
        let ui_dark = AppWindow::new().expect("Failed to create dark mode window");
        ui_dark.global::<Theme>().set_theme_mode(1);
        let state_dark = ui_dark.global::<AppState>();
        state_dark.set_active_tab(0);
        state_dark.set_last_fetched_str("just now".into());
        state_dark.set_status_text("Loaded 5 packages • Ready".into());
        apply_filter_fresh(&ui_dark, &mock_pkgs, "");
        if let Err(e) = save_snapshot(
            &ui_dark,
            &format!("{out_dir}/aur-view-last-modified-dark.png"),
        ) {
            eprintln!("Failed to save dark snapshot: {e}");
        }

        // Snapshot 5: Dark mode with detail inspector
        let ui_detail_dark = AppWindow::new().expect("Failed to create dark detail window");
        ui_detail_dark.global::<Theme>().set_theme_mode(1);
        let state_detail_dark = ui_detail_dark.global::<AppState>();
        state_detail_dark.set_active_tab(2);
        state_detail_dark.set_search_query("telegram".into());
        state_detail_dark.set_search_result_count(1);
        state_detail_dark.set_search_page(1);
        state_detail_dark.set_search_total_pages(1);
        apply_filter_fresh(&ui_detail_dark, &search_pkgs, "");
        state_detail_dark.set_status_text("Found 1 package.".into());
        state_detail_dark.set_show_detail(true);
        state_detail_dark.set_detail_name("telegram-a-appimage".into());
        state_detail_dark.set_detail_version("10.9.48-1".into());
        state_detail_dark.set_detail_description("Official Telegram Web client version A AppImage version. Provides a seamless desktop experience for Telegram Web A with native desktop notifications, media keys, and system tray integration.".into());
        state_detail_dark.set_detail_url("https://web.telegram.org/a/".into());
        state_detail_dark.set_detail_maintainer("alesar1".into());
        state_detail_dark.set_detail_submitter("alesar1".into());
        state_detail_dark.set_detail_votes(18);
        state_detail_dark.set_detail_popularity(0.85);
        state_detail_dark.set_detail_license("GPL-3.0-only".into());
        state_detail_dark.set_detail_last_modified("2025-04-05 20:08 UTC".into());
        state_detail_dark.set_detail_first_submitted("2024-01-15 12:00 UTC".into());
        state_detail_dark.set_detail_depends(slint::ModelRc::new(slint::VecModel::from(vec![
            "zlib".into(),
            "glibc".into(),
            "fuse2".into(),
        ])));
        state_detail_dark.set_detail_make_depends(slint::ModelRc::new(slint::VecModel::from(
            vec!["squashfs-tools".into()],
        )));
        state_detail_dark.set_detail_opt_depends(slint::ModelRc::new(slint::VecModel::from(vec![
            "libnotify: Desktop notifications support".into(),
        ])));
        if let Err(e) = save_snapshot(
            &ui_detail_dark,
            &format!("{out_dir}/aur-view-detail-dark.png"),
        ) {
            eprintln!("Failed to save dark detail snapshot: {e}");
        }

        // Snapshot 6: Settings View (Light)
        let ui_settings = AppWindow::new().expect("Failed to create settings window");
        let state_settings = ui_settings.global::<AppState>();
        state_settings.set_show_settings(true);
        state_settings.set_cache_path("~/.local/share/aurbreak/cache.json".into());
        state_settings.set_cache_size_str("Cached file size: 142.5 KB".into());
        state_settings.set_aur_helper("yay".into());
        state_settings.set_default_search_by(1);
        state_settings.set_search_page_size(50);
        ui_settings.global::<Theme>().set_theme_mode(0);
        if let Err(e) = save_snapshot(&ui_settings, &format!("{out_dir}/aur-view-settings.png")) {
            eprintln!("Failed to save settings snapshot: {e}");
        }

        // Snapshot 7: Settings View (Dark)
        let ui_settings_dark = AppWindow::new().expect("Failed to create dark settings window");
        let state_settings_dark = ui_settings_dark.global::<AppState>();
        state_settings_dark.set_show_settings(true);
        state_settings_dark.set_cache_path("~/.local/share/aurbreak/cache.json".into());
        state_settings_dark.set_cache_size_str("Cached file size: 142.5 KB".into());
        state_settings_dark.set_aur_helper("yay".into());
        state_settings_dark.set_default_search_by(1);
        state_settings_dark.set_search_page_size(50);
        ui_settings_dark.global::<Theme>().set_theme_mode(1);
        if let Err(e) = save_snapshot(
            &ui_settings_dark,
            &format!("{out_dir}/aur-view-settings-dark.png"),
        ) {
            eprintln!("Failed to save dark settings snapshot: {e}");
        }

        println!("Snapshots generated successfully!");
        return;
    }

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

    // Filter callback handler
    // Debounce filter edits by 100 ms so typing does not rebuild the list on
    // every keystroke.
    let ui_weak = ui.as_weak();
    let shared_filter = Arc::clone(&shared);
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
    let rx_refresh = Arc::clone(&rx);
    let shared_refresh = Arc::clone(&shared);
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
                        let res =
                            client::search_packages(&query, Some(by));
                        BackgroundMsg::SearchFetched(id, res)
                    });
                }
            }
        }
    });

    let ui_weak = ui.as_weak();
    let tx_tab = tx.clone();
    let rx_tab = Arc::clone(&rx);
    let shared_tab = Arc::clone(&shared);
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

    // Settings callbacks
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
            let state = app.global::<AppState>();
            state.set_show_settings(false);
        }
    });

    // Header window controls.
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

    let ui_weak = ui.as_weak();
    ui.global::<AppLogic>().on_theme_mode_changed(move |mode| {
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
    let shared_pgsize = Arc::clone(&shared);
    ui.global::<AppLogic>()
        .on_search_page_size_changed(move |size| {
            if let Some(app) = ui_weak.upgrade() {
                let state = app.global::<AppState>();
                let count = state.get_search_result_count();
                if count > 0 && size > 0 {
                    // Recalculate total pages and reset to page 1.
                    state.set_search_page(1);
                    state.set_search_total_pages(
                        ((count as f64) / (size as f64)).ceil().max(1.0) as i32
                    );
                    // Re-slice the existing results for the new page size.
                    let tabs = shared_pgsize.tabs.lock().unwrap();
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

    // Search callback
    let ui_weak = ui.as_weak();
    let tx_search = tx.clone();
    let rx_search = Arc::clone(&rx);
    let shared_search = Arc::clone(&shared);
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
    let rx_suggest = Arc::clone(&rx);
    let shared_suggest = Arc::clone(&shared);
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
    let shared_page = Arc::clone(&shared);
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
    let rx_by = Arc::clone(&rx);
    let shared_by = Arc::clone(&shared);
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

    // Show package detail callback
    let ui_weak = ui.as_weak();
    let tx_detail = tx.clone();
    let rx_detail = Arc::clone(&rx);
    let shared_detail = Arc::clone(&shared);
    ui.global::<AppLogic>().on_show_package_detail(move |name| {
        if let Some(app) = ui_weak.upgrade() {
            let state = app.global::<AppState>();
            state.set_show_detail(true);
            state.set_detail_name(name.clone());
            state.set_detail_version("…".into());
            state.set_detail_description("Loading details from aur.archlinux.org…".into());
            state.set_detail_maintainer("".into());
            state.set_detail_submitter("".into());
            state.set_detail_votes(0);
            state.set_detail_popularity(0.0);
            state.set_detail_url("".into());
            state.set_detail_license("".into());
            state.set_detail_depends(slint::ModelRc::new(VecModel::default()));
            state.set_detail_make_depends(slint::ModelRc::new(VecModel::default()));
            state.set_detail_opt_depends(slint::ModelRc::new(VecModel::default()));
            state.set_detail_check_depends(slint::ModelRc::new(VecModel::default()));
            state.set_detail_provides(slint::ModelRc::new(VecModel::default()));
            state.set_detail_conflicts(slint::ModelRc::new(VecModel::default()));
            state.set_detail_replaces(slint::ModelRc::new(VecModel::default()));
            state.set_detail_groups(slint::ModelRc::new(VecModel::default()));
            state.set_detail_keywords(slint::ModelRc::new(VecModel::default()));
            state.set_detail_co_maintainers(slint::ModelRc::new(VecModel::default()));
            state.set_detail_first_submitted("".into());
            state.set_detail_last_modified("".into());
            state.set_detail_out_of_date("".into());

            let id = next_id(&shared_detail.detail_seq);
            let name_str = name.to_string();
            let shared = Arc::clone(&shared_detail);
            let rx = Arc::clone(&rx_detail);
            let tx = tx_detail.clone();
            spawn_bg(&shared, &rx, &tx, move || {
                let res = client::get_package_info(&name_str).map(DetailPackage::from_detailed);
                BackgroundMsg::DetailFetched(id, res)
            });
        }
    });

    // Close detail callback
    let ui_weak = ui.as_weak();
    let shared_close = Arc::clone(&shared);
    ui.global::<AppLogic>().on_close_detail(move || {
        // Invalidate any in-flight detail reply so it cannot reopen the pane.
        next_id(&shared_close.detail_seq);
        if let Some(app) = ui_weak.upgrade() {
            let state = app.global::<AppState>();
            state.set_show_detail(false);
        }
    });

    // Clear search history callback
    let ui_weak = ui.as_weak();
    ui.global::<AppLogic>().on_clear_search_history(move || {
        storage::clear_history();
        if let Some(app) = ui_weak.upgrade() {
            let state = app.global::<AppState>();
            state.set_search_history(slint::ModelRc::new(VecModel::default()));
        }
    });

    // Retry last search callback — re-runs the current query with the current
    // search-by setting. Used by the error state retry button.
    let ui_weak = ui.as_weak();
    let tx_retry = tx.clone();
    let rx_retry = Arc::clone(&rx);
    let shared_retry = Arc::clone(&shared);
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
    let shared_dismiss = Arc::clone(&shared);
    ui.global::<AppLogic>().on_dismiss_suggestions(move || {
        next_id(&shared_dismiss.suggest_seq);
        if let Some(app) = ui_weak.upgrade() {
            app.global::<AppState>()
                .set_suggestions(slint::ModelRc::new(VecModel::default()));
        }
    });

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

fn packages_to_model<'a>(pkgs: impl Iterator<Item = &'a AurPackage>) -> VecModel<PackageItem> {
    pkgs.map(|p| PackageItem {
        name: p.name.clone().into(),
        version: p.version.clone().into(),
        votes: p.votes,
        popularity: if p.popularity > 0.0 {
            format!("{:.2}", p.popularity).into()
        } else {
            "".to_string().into()
        },
        description: p.description.clone().into(),
        maintainer: p.maintainer.clone().into(),
        updated: p.updated_str.clone().into(),
    })
    .collect()
}

fn format_duration(dur: chrono::Duration) -> String {
    let mins = dur.num_minutes();
    if mins < 1 {
        "just now".to_string()
    } else if mins < 60 {
        format!("{mins}m")
    } else {
        format!("{}h", dur.num_hours())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkg(name: &str, description: &str, maintainer: &str) -> AurPackage {
        AurPackage {
            name: name.to_string(),
            version: "1.0-1".to_string(),
            votes: 1,
            popularity: 1.0,
            description: description.to_string(),
            maintainer: maintainer.to_string(),
            updated_str: "2026-01-01".to_string(),
            updated_utc: None,
        }
    }

    #[test]
    fn test_filter_packages_matches_name_description_maintainer() {
        let pkgs = vec![
            pkg("firefox", "Fast web browser", "alice"),
            pkg("ripgrep", "Search tool", "bob"),
            pkg("vim", "Text editor", "alice_edit"),
        ];
        let lower = build_lower(&pkgs);

        let names = |q: &str| -> Vec<String> {
            filter_packages(&pkgs, &lower, q)
                .into_iter()
                .map(|p| p.name.clone())
                .collect()
        };

        assert_eq!(names(""), vec!["firefox", "ripgrep", "vim"]);
        assert_eq!(names("  "), vec!["firefox", "ripgrep", "vim"]);
        assert_eq!(names("FIRE"), vec!["firefox"]);
        assert_eq!(names("search"), vec!["ripgrep"]);
        assert_eq!(names("ALICE"), vec!["firefox", "vim"]);
        assert_eq!(names("missing"), Vec::<String>::new());
    }

    #[test]
    fn test_search_page_slice_bounds() {
        let pkgs: Vec<AurPackage> = (0..7)
            .map(|i| pkg(&format!("pkg{i}"), "", ""))
            .collect();
        let names = |page: i32, size: i32| -> Vec<String> {
            search_page_slice(&pkgs, page, size)
                .iter()
                .map(|p| p.name.clone())
                .collect()
        };

        assert_eq!(names(1, 3), vec!["pkg0", "pkg1", "pkg2"]);
        assert_eq!(names(2, 3), vec!["pkg3", "pkg4", "pkg5"]);
        assert_eq!(names(3, 3), vec!["pkg6"]);
        assert_eq!(names(4, 3), Vec::<String>::new());
        assert_eq!(names(0, 3), vec!["pkg0", "pkg1", "pkg2"]);
        assert_eq!(names(1, 0), vec!["pkg0"]);
        assert_eq!(names(1, 100), vec!["pkg0", "pkg1", "pkg2", "pkg3", "pkg4", "pkg5", "pkg6"]);
    }
}
