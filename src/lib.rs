pub mod client;
pub mod storage;
pub mod ui {
    slint::include_modules!();
}

use client::AurPackage;
use slint::{ComponentHandle, VecModel};
use ui::{AppState, AppWindow, PackageItem};

pub fn search_haystack(p: &AurPackage) -> String {
    format!("{}\n{}\n{}", p.name, p.description, p.maintainer).to_lowercase()
}

pub fn build_lower(packages: &[AurPackage]) -> Vec<String> {
    packages.iter().map(search_haystack).collect()
}

/// Return the packages that match the text filter. Each haystack is the
/// precomputed lowercase search text for the package at the same index.
pub fn filter_packages<'a>(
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
pub fn search_page_slice(all: &[AurPackage], page: i32, page_size: i32) -> &[AurPackage] {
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
pub fn apply_filter(app: &AppWindow, packages: &[AurPackage], lower: &[String], filter: &str) {
    let state = app.global::<AppState>();
    state.set_total_items_count(packages.len() as i32);
    let matched = filter_packages(packages, lower, filter);
    state.set_displayed_items_count(matched.len() as i32);
    state.set_packages(slint::ModelRc::new(packages_to_model(matched.into_iter())));
    // A changed filter starts the list at the top again.
    state.set_list_scroll_y(0.0);
}

/// Convenience for static lists (snapshots): build the index and apply once.
pub fn apply_filter_fresh(app: &AppWindow, packages: &[AurPackage], filter: &str) {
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
pub fn apply_search_page(app: &AppWindow, all_results: &[AurPackage]) {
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

pub fn packages_to_model<'a>(pkgs: impl Iterator<Item = &'a AurPackage>) -> VecModel<PackageItem> {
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

pub fn format_duration(dur: chrono::Duration) -> String {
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
        assert_eq!(
            names(1, 100),
            vec!["pkg0", "pkg1", "pkg2", "pkg3", "pkg4", "pkg5", "pkg6"]
        );
    }
}
