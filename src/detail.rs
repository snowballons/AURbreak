use super::*;
use slint::ComponentHandle;

/// Register package detail pane callbacks.
pub fn register(
    ui: &AppWindow,
    shared: &Arc<Shared>,
    rx: &MsgRx,
    tx: &mpsc::Sender<BackgroundMsg>,
) {
    let ui_weak = ui.as_weak();
    let tx_detail = tx.clone();
    let rx_detail = Arc::clone(rx);
    let shared_detail = Arc::clone(shared);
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

    let ui_weak = ui.as_weak();
    let shared_close = Arc::clone(shared);
    ui.global::<AppLogic>().on_close_detail(move || {
        // Invalidate any in-flight detail reply so it cannot reopen the pane.
        next_id(&shared_close.detail_seq);
        if let Some(app) = ui_weak.upgrade() {
            app.global::<AppState>().set_show_detail(false);
        }
    });

    // Copy text (e.g. the install command) to the system clipboard.
    ui.global::<AppLogic>().on_copy_text(move |text| {
        match arboard::Clipboard::new()
            .and_then(|mut clipboard| clipboard.set_text(text.to_string()))
        {
            Ok(()) => true,
            Err(err) => {
                eprintln!("Could not copy to clipboard: {err}");
                false
            }
        }
    });
}
