# Changelog

All notable changes to AURbreak are recorded in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).
This project uses [semantic versioning](https://semver.org/).

## [0.1.5] - 2026-12-24

### Added

- Add Nord, Dracula, Catppuccin and Solarized Light themes. The selected theme is saved in the config file.
- Add a frameless window with in-app minimize, maximize/restore and close buttons.
- Add header drag to move the window and header double-click to maximize it.
- Save and restore the window size, position and maximized state.
- Add the `/` shortcut to switch to the Search tab and focus the search input.
- Add a copy button next to the install command in the package detail pane.
- Add accessible labels, roles and keyboard focus to custom controls.
- Add unit tests for package filtering and search page slicing.
- Add a snapshot example that writes UI screenshot PNG files.
- Check snapshot dimensions and pixel variance in CI.

### Changed

- Use one shared HTTP client for all requests.
- Run background requests on a fixed worker pool.
- Wake the UI with event-loop callbacks instead of polling.
- Write the package cache from the worker thread.
- Keep one package list per tab and refetch only when the list is stale.
- Remember the scroll position for each tab.
- Precompute filter text, debounce filter changes and reset scroll on tab change.
- Animate the search spinner with `animation-tick` instead of a timer.
- Play the tab fade-in over a rendered frame.
- Render theme tokens from a palette table and theme buttons from a data model.
- Validate all settings and move an unreadable config file to `config.json.bak`.
- Use one atomic write helper with unique temp files and error logs.
- Use the AUR result count for search page counts.
- Keep missing package dates missing in the cache.
- Split window, settings, search and detail callbacks into separate modules.
- Move shared UI and model helpers into a library crate.
- Remove unused client functions, fields, labels and snapshot-only values.
- Remove the unused API endpoint setting and the snapshot-only force-dark setting.
- Fix the duplicated word in the package description.

### Fixed

- Percent-encode package names in URL paths.
- Handle entities, CDATA and tag attributes in the RSS parser.
- Stop the suggestion debounce timer when the input becomes short.
- Ignore stale async replies with request IDs.
- Use one loading flag per background task so tabs do not block each other.
- Pause network actions for ten seconds after HTTP 429.
- Keep the theme mode only in the Theme global.
- Replace the header brand with a shorter layout on narrow windows to stop a Slint layout binding loop.

[0.1.5]: https://github.com/snowballons/AURbreak/releases/tag/v0.1.5
