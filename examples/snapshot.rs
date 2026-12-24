//! Generate headless PNG snapshots of the main UI views.
//!
//! Run with a display, for example:
//! `xvfb-run -a env SLINT_BACKEND=winit-software cargo run --example snapshot -- /tmp/snapshots`

use aurbreak::apply_filter_fresh;
use aurbreak::client::AurPackage;
use aurbreak::ui::{AppState, AppWindow, Theme};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::error::Error;

fn make_window(theme_mode: i32) -> AppWindow {
    let ui = AppWindow::new().expect("Failed to create snapshot window");
    ui.global::<Theme>().set_theme_mode(theme_mode);
    ui
}

fn set_package_list(ui: &AppWindow, packages: &[AurPackage]) {
    let state = ui.global::<AppState>();
    state.set_active_tab(0);
    state.set_last_fetched_str("just now".into());
    state.set_status_text(format!("Loaded {} packages • Ready", packages.len()).into());
    apply_filter_fresh(ui, packages, "");
}

fn set_search_results(ui: &AppWindow, packages: &[AurPackage]) {
    let state = ui.global::<AppState>();
    state.set_active_tab(2);
    state.set_search_query("telegram".into());
    state.set_search_result_count(packages.len() as i32);
    state.set_search_page(1);
    state.set_search_total_pages(1);
    apply_filter_fresh(ui, packages, "");
    let plural = if packages.len() == 1 { "" } else { "s" };
    state.set_status_text(format!("Found {} package{plural}.", packages.len()).into());
}

fn open_detail(ui: &AppWindow) {
    let state = ui.global::<AppState>();
    state.set_show_detail(true);
    state.set_detail_name("telegram-a-appimage".into());
    state.set_detail_version("10.9.48-1".into());
    state.set_detail_description("Official Telegram Web client version A AppImage version. Provides a seamless desktop experience for Telegram Web A with native desktop notifications, media keys, and system tray integration.".into());
    state.set_detail_url("https://web.telegram.org/a/".into());
    state.set_detail_maintainer("alesar1".into());
    state.set_detail_submitter("alesar1".into());
    state.set_detail_votes(18);
    state.set_detail_popularity(0.85);
    state.set_detail_license("GPL-3.0-only".into());
    state.set_detail_last_modified("2025-04-05 20:08 UTC".into());
    state.set_detail_first_submitted("2024-01-15 12:00 UTC".into());
    state.set_detail_depends(ModelRc::new(VecModel::from(vec![
        "zlib".into(),
        "glibc".into(),
        "fuse2".into(),
    ])));
    state.set_detail_make_depends(ModelRc::new(VecModel::from(vec!["squashfs-tools".into()])));
    state.set_detail_opt_depends(ModelRc::new(VecModel::from(vec![
        "libnotify: Desktop notifications support".into(),
    ])));
}

fn set_settings(ui: &AppWindow) {
    let state = ui.global::<AppState>();
    state.set_show_settings(true);
    state.set_cache_path("~/.local/share/aurbreak/cache.json".into());
    state.set_cache_size_str("Cached file size: 142.5 KB".into());
    state.set_aur_helper("yay".into());
    state.set_default_search_by(1);
    state.set_search_page_size(50);
}

fn save_snapshot_png(ui: &AppWindow, output_path: &str) -> Result<(), Box<dyn Error>> {
    ui.window().set_size(slint::LogicalSize::new(1080.0, 720.0));
    ui.show()?;
    let pix = ui.window().take_snapshot()?;
    let mut bytes = Vec::with_capacity((pix.width() * pix.height() * 3) as usize);
    for pixel in pix.as_slice() {
        bytes.extend_from_slice(&[pixel.r, pixel.g, pixel.b]);
    }
    let file = std::fs::File::create(output_path)?;
    let writer = std::io::BufWriter::new(file);
    let mut encoder = png::Encoder::new(writer, pix.width(), pix.height());
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut png_writer = encoder.write_header()?;
    png_writer.write_image_data(&bytes)?;
    Ok(())
}

fn save(ui: &AppWindow, out_dir: &str, name: &str) {
    let path = format!("{out_dir}/{name}");
    if let Err(err) = save_snapshot_png(ui, &path) {
        eprintln!("Failed to save snapshot {name}: {err}");
    }
}

fn mock_packages() -> Vec<AurPackage> {
    vec![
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
    ]
}

fn main() {
    let out_dir = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "/tmp".to_string());
    std::fs::create_dir_all(&out_dir).expect("Failed to create snapshot directory");
    println!("Generating snapshots in {out_dir}...");

    let pkgs = mock_packages();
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

    let ui = make_window(0);
    set_package_list(&ui, &pkgs);
    save(&ui, &out_dir, "aur-view-last-modified.png");

    let ui = make_window(0);
    set_search_results(&ui, &search_pkgs);
    save(&ui, &out_dir, "aur-view-search.png");

    let ui = make_window(0);
    set_search_results(&ui, &search_pkgs);
    open_detail(&ui);
    save(&ui, &out_dir, "aur-view-detail.png");

    let ui = make_window(1);
    set_package_list(&ui, &pkgs);
    save(&ui, &out_dir, "aur-view-last-modified-dark.png");

    let ui = make_window(1);
    set_search_results(&ui, &search_pkgs);
    open_detail(&ui);
    save(&ui, &out_dir, "aur-view-detail-dark.png");

    let ui = make_window(0);
    set_settings(&ui);
    save(&ui, &out_dir, "aur-view-settings.png");

    let ui = make_window(1);
    set_settings(&ui);
    save(&ui, &out_dir, "aur-view-settings-dark.png");

    println!("Snapshots generated successfully!");
}
