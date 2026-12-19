use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use browser_core::{Config, redact_error_for_log};
use gtk4::prelude::*;
use libadwaita as adw;

/// Built-in search engine presets offered in the Preferences dialog.
pub const SEARCH_ENGINE_PRESETS: &[(&str, &str)] = &[
    ("DuckDuckGo", "https://duckduckgo.com/?q={}"),
    ("Google", "https://www.google.com/search?q={}"),
    ("Kagi", "https://kagi.com/search?q={}"),
    ("Startpage", "https://www.startpage.com/sp/search?query={}"),
];

const CUSTOM_SEARCH_ENGINE_INDEX: u32 = 4;

/// Returns the preset index (`0..4`) matching `url`, or `4` (`"Custom (config.toml)"`) if none matches.
pub fn search_engine_index_for_url(url: &str) -> u32 {
    let trimmed = url.trim();
    SEARCH_ENGINE_PRESETS
        .iter()
        .position(|(_, preset_url)| *preset_url == trimmed)
        .and_then(|idx| u32::try_from(idx).ok())
        .unwrap_or(CUSTOM_SEARCH_ENGINE_INDEX)
}

/// Maps a hibernation timeout in seconds to its Preferences combo row index (`0..=3`).
pub fn hibernation_preset_index(secs: u64) -> u32 {
    match secs {
        0 => 3,
        1..=900 => 0,
        901..=1800 => 1,
        _ => 2,
    }
}

/// Maps a Preferences combo row index (`0..=3`) back to a hibernation timeout in seconds.
pub fn hibernation_secs_for_index(index: u32) -> u64 {
    match index {
        0 => 900,
        1 => 1800,
        2 => 3600,
        3 => 0,
        _ => 900,
    }
}

/// Parses a persisted `color_scheme` string into an [`adw::ColorScheme`].
pub fn parse_color_scheme(value: &str) -> adw::ColorScheme {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("light") {
        adw::ColorScheme::ForceLight
    } else if trimmed.eq_ignore_ascii_case("dark") {
        adw::ColorScheme::ForceDark
    } else {
        adw::ColorScheme::Default
    }
}

/// Maps a persisted `color_scheme` string to its Preferences combo row index (`0..=2`).
pub fn color_scheme_index(value: &str) -> u32 {
    match parse_color_scheme(value) {
        adw::ColorScheme::ForceLight => 1,
        adw::ColorScheme::ForceDark => 2,
        _ => 0,
    }
}

/// Maps a Preferences combo row index (`0..=2`) to its persisted `color_scheme` string.
pub fn color_scheme_str_for_index(index: u32) -> &'static str {
    match index {
        1 => "light",
        2 => "dark",
        _ => "system",
    }
}

/// Applies the configured color scheme immediately via libadwaita's [`adw::StyleManager`].
pub fn apply_color_scheme(value: &str) {
    adw::StyleManager::default().set_color_scheme(parse_color_scheme(value));
}

fn save_config(config: &Config) {
    let path = match Config::default_config_path() {
        Ok(path) => path,
        Err(err) => {
            tracing::warn!(%err, "failed to resolve default config path");
            return;
        }
    };
    if let Err(err) = config.save(&path) {
        tracing::warn!(%err, path = %path.display(), "failed to save config.toml");
    }
}

/// Determines which WebKit `NetworkSession` website-data clearing operates on.
///
/// Private windows must ONLY clear their own ephemeral session — never the Normal profile.
fn target_network_session(
    is_private: bool,
    private_session: Option<&webkit6::NetworkSession>,
) -> Option<webkit6::NetworkSession> {
    if is_private {
        private_session.cloned()
    } else {
        webkit6::NetworkSession::default()
    }
}

/// Returns whether Preferences should show persistent Normal-profile browsing-history controls.
pub fn should_show_persistent_history_clear(is_private: bool) -> bool {
    !is_private
}

/// Presents a native `AdwAlertDialog` confirming an irreversible/destructive action.
pub fn confirm_destructive_action(
    parent: &impl IsA<gtk4::Widget>,
    heading: &str,
    body: &str,
    confirm_label: &str,
    on_confirm: impl FnOnce() + 'static,
) {
    let dialog = adw::AlertDialog::builder()
        .heading(heading)
        .body(body)
        .default_response("cancel")
        .close_response("cancel")
        .build();
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("confirm", confirm_label);
    dialog.set_response_appearance("confirm", adw::ResponseAppearance::Destructive);
    dialog.choose(Some(parent), gtk4::gio::Cancellable::NONE, move |resp| {
        if resp == "confirm" {
            on_confirm();
        }
    });
}

/// Builds and presents Cavatina's compact single-page Preferences dialog (`Ctrl+,`).
///
/// General settings (Search Engine, Session Restore, Auto-Hibernate, Appearance) are
/// intentionally shared across windows. Privacy data clearing is strictly scoped:
/// Private windows only clear their own ephemeral session and never expose or mutate
/// Normal browsing history or cookies.
pub fn show_preferences_dialog(
    parent: &adw::ApplicationWindow,
    config: Rc<RefCell<Config>>,
    is_private: bool,
    private_network_session: Option<webkit6::NetworkSession>,
    on_clear_history: Rc<dyn Fn() -> browser_core::Result<usize>>,
) {
    let dialog = adw::PreferencesDialog::builder()
        .title("Preferences")
        .search_enabled(false)
        .build();

    let page = adw::PreferencesPage::new();

    // 1. General
    let general_group = if is_private {
        adw::PreferencesGroup::builder()
            .title("General")
            .description("General preferences are shared across browser windows.")
            .build()
    } else {
        adw::PreferencesGroup::builder().title("General").build()
    };

    let search_labels: Vec<&str> = SEARCH_ENGINE_PRESETS
        .iter()
        .map(|(name, _)| *name)
        .chain(std::iter::once("Custom (config.toml)"))
        .collect();
    let search_model = gtk4::StringList::new(&search_labels);
    let initial_search_idx = search_engine_index_for_url(&config.borrow().default_search_url);
    let search_row = adw::ComboRow::builder()
        .title("Search Engine")
        .model(&search_model)
        .selected(initial_search_idx)
        .build();
    {
        let cfg = Rc::clone(&config);
        search_row.connect_selected_notify(move |row| {
            let idx = row.selected() as usize;
            if let Some((_, preset_url)) = SEARCH_ENGINE_PRESETS.get(idx) {
                let mut guard = cfg.borrow_mut();
                guard.default_search_url = (*preset_url).to_string();
                save_config(&guard);
            }
        });
    }
    general_group.add(&search_row);

    let initial_restore = config.borrow().restore_session;
    let restore_row = adw::SwitchRow::builder()
        .title("Restore Previous Session")
        .subtitle("Reopen tabs from your last normal session")
        .active(initial_restore)
        .build();
    {
        let cfg = Rc::clone(&config);
        restore_row.connect_active_notify(move |row| {
            let mut guard = cfg.borrow_mut();
            guard.restore_session = row.is_active();
            save_config(&guard);
        });
    }
    general_group.add(&restore_row);

    let hibernation_model = gtk4::StringList::new(&["15 minutes", "30 minutes", "1 hour", "Off"]);
    let initial_hib_idx = hibernation_preset_index(config.borrow().hibernation_timeout_secs);
    let hibernation_row = adw::ComboRow::builder()
        .title("Auto-Hibernate Idle Tabs")
        .subtitle("Unload inactive background tabs to free memory")
        .model(&hibernation_model)
        .selected(initial_hib_idx)
        .build();
    {
        let cfg = Rc::clone(&config);
        hibernation_row.connect_selected_notify(move |row| {
            let secs = hibernation_secs_for_index(row.selected());
            let mut guard = cfg.borrow_mut();
            guard.hibernation_timeout_secs = secs;
            save_config(&guard);
        });
    }
    general_group.add(&hibernation_row);

    let appearance_model = gtk4::StringList::new(&["Follow System", "Light", "Dark"]);
    let initial_scheme_idx = color_scheme_index(&config.borrow().color_scheme);
    let appearance_row = adw::ComboRow::builder()
        .title("Appearance")
        .model(&appearance_model)
        .selected(initial_scheme_idx)
        .build();
    {
        let cfg = Rc::clone(&config);
        appearance_row.connect_selected_notify(move |row| {
            let scheme = color_scheme_str_for_index(row.selected());
            apply_color_scheme(scheme);
            let mut guard = cfg.borrow_mut();
            guard.color_scheme = scheme.to_string();
            save_config(&guard);
        });
    }
    general_group.add(&appearance_row);

    page.add(&general_group);

    // 2. Privacy & Browsing Data
    let privacy_group = adw::PreferencesGroup::builder()
        .title("Privacy &amp; Browsing Data")
        .build();

    if should_show_persistent_history_clear(is_private) {
        let clear_history_row = adw::ActionRow::builder()
            .title("Clear Browsing History")
            .subtitle("Remove saved visit history and session snapshots")
            .use_markup(false)
            .build();
        let clear_history_btn = gtk4::Button::builder()
            .label("Clear")
            .valign(gtk4::Align::Center)
            .build();
        clear_history_btn.add_css_class("flat");
        clear_history_btn.add_css_class("destructive-action");
        clear_history_row.add_suffix(&clear_history_btn);
        {
            let clear_cb = Rc::clone(&on_clear_history);
            let row_weak = clear_history_row.downgrade();
            let dialog_weak = dialog.downgrade();
            clear_history_btn.connect_clicked(move |_| {
                let Some(dlg) = dialog_weak.upgrade() else {
                    return;
                };
                let clear_cb = Rc::clone(&clear_cb);
                let row_weak = row_weak.clone();
                confirm_destructive_action(
                    &dlg,
                    "Clear browsing history?",
                    "This removes all saved visit history and session snapshots. Open tabs stay open.",
                    "Clear History",
                    move || {
                        let Some(row) = row_weak.upgrade() else {
                            return;
                        };
                        match clear_cb() {
                            Ok(_) => row.set_subtitle("History & session data cleared"),
                            Err(err) => {
                                let safe_err = redact_error_for_log(&err.to_string(), false);
                                tracing::warn!(err = %safe_err, "failed to clear browsing history");
                                row.set_subtitle("Failed to clear history");
                            }
                        }
                    },
                );
            });
        }
        privacy_group.add(&clear_history_row);
    }

    let clear_data_subtitle = if is_private {
        "Clear cookies and cache for this Private window only"
    } else {
        "Sign out of websites and empty WebKit caches"
    };
    let clear_data_row = adw::ActionRow::builder()
        .title("Clear Cookies & Cache")
        .subtitle(clear_data_subtitle)
        .use_markup(false)
        .build();
    let clear_data_btn = gtk4::Button::builder()
        .label("Clear")
        .valign(gtk4::Align::Center)
        .build();
    clear_data_btn.add_css_class("flat");
    clear_data_btn.add_css_class("destructive-action");
    clear_data_row.add_suffix(&clear_data_btn);
    {
        let row_weak = clear_data_row.downgrade();
        let btn_weak = clear_data_btn.downgrade();
        let dialog_weak = dialog.downgrade();
        let confirm_body = if is_private {
            "This clears cookies, site storage, and cache for this Private window only."
        } else {
            "This signs you out of websites and empties WebKit caches."
        };
        clear_data_btn.connect_clicked(move |_| {
            let Some(dlg) = dialog_weak.upgrade() else {
                return;
            };
            let private_session = private_network_session.clone();
            let row_weak = row_weak.clone();
            let btn_weak = btn_weak.clone();
            confirm_destructive_action(
                &dlg,
                "Clear cookies and cache?",
                confirm_body,
                "Clear Data",
                move || {
                    let Some(mgr) = target_network_session(is_private, private_session.as_ref())
                        .and_then(|s| s.website_data_manager())
                    else {
                        if let Some(row) = row_weak.upgrade() {
                            row.set_subtitle("Website data manager unavailable");
                        }
                        return;
                    };

                    if let Some(btn) = btn_weak.upgrade() {
                        btn.set_sensitive(false);
                    }

                    let types = webkit6::WebsiteDataTypes::COOKIES
                        | webkit6::WebsiteDataTypes::LOCAL_STORAGE
                        | webkit6::WebsiteDataTypes::SESSION_STORAGE
                        | webkit6::WebsiteDataTypes::INDEXEDDB_DATABASES
                        | webkit6::WebsiteDataTypes::DISK_CACHE
                        | webkit6::WebsiteDataTypes::MEMORY_CACHE
                        | webkit6::WebsiteDataTypes::OFFLINE_APPLICATION_CACHE;

                    let (tx, rx) = async_channel::bounded::<Result<(), String>>(1);
                    mgr.clear(
                        types,
                        webkit6::glib::TimeSpan::from_seconds(0),
                        webkit6::gio::Cancellable::NONE,
                        move |res| {
                            let _ = tx.send_blocking(res.map_err(|err| err.to_string()));
                        },
                    );

                    let row_weak = row_weak.clone();
                    let btn_weak = btn_weak.clone();
                    gtk4::glib::MainContext::default().spawn_local(async move {
                        let result = rx.recv().await;
                        if let Some(btn) = btn_weak.upgrade() {
                            btn.set_sensitive(true);
                        }
                        let Some(row) = row_weak.upgrade() else {
                            return;
                        };
                        match result {
                            Ok(Ok(())) => row.set_subtitle("Cookies & cache cleared"),
                            Ok(Err(err)) => {
                                let safe_err = redact_error_for_log(&err, is_private);
                                tracing::warn!(err = %safe_err, "failed to clear WebKit website data");
                                row.set_subtitle("Failed to clear cookies & cache");
                            }
                            Err(err) => {
                                let safe_err = redact_error_for_log(&err.to_string(), is_private);
                                tracing::warn!(
                                    err = %safe_err,
                                    "website data clear channel closed unexpectedly"
                                );
                                row.set_subtitle("Failed to clear cookies & cache");
                            }
                        }
                    });
                },
            );
        });
    }
    privacy_group.add(&clear_data_row);

    page.add(&privacy_group);

    // 3. Configuration
    let config_group = adw::PreferencesGroup::builder()
        .title("Configuration")
        .build();

    let config_subtitle = Config::default_config_path()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "~/.config/cavatina/config.toml".to_string());
    let config_row = adw::ActionRow::builder()
        .title("Configuration File")
        .subtitle(&config_subtitle)
        .use_markup(false)
        .build();
    let open_btn = gtk4::Button::builder()
        .label("Open")
        .valign(gtk4::Align::Center)
        .build();
    config_row.add_suffix(&open_btn);
    {
        let cfg = Rc::clone(&config);
        let parent_weak = parent.downgrade();
        let row_weak = config_row.downgrade();
        open_btn.connect_clicked(move |_| {
            let path = match Config::default_config_path() {
                Ok(path) => path,
                Err(err) => {
                    let safe_err = redact_error_for_log(&err.to_string(), false);
                    tracing::warn!(err = %safe_err, "failed to resolve default config path");
                    if let Some(row) = row_weak.upgrade() {
                        row.set_subtitle("Failed to open configuration file");
                    }
                    return;
                }
            };
            if !path.exists()
                && let Err(err) = cfg.borrow().save(&path)
            {
                let safe_err = redact_error_for_log(&err.to_string(), false);
                tracing::warn!(err = %safe_err, "failed to create default config file");
                if let Some(row) = row_weak.upgrade() {
                    row.set_subtitle("Failed to open configuration file");
                }
                return;
            }
            let file = gtk4::gio::File::for_path(&path);
            let launcher = gtk4::FileLauncher::new(Some(&file));
            let parent_win = parent_weak.upgrade();
            let row_weak = row_weak.clone();
            launcher.launch(
                parent_win.as_ref(),
                gtk4::gio::Cancellable::NONE,
                move |res| {
                    if let Err(err) = res {
                        let safe_err = redact_error_for_log(&err.to_string(), false);
                        tracing::warn!(err = %safe_err, "failed to open config.toml");
                        if let Some(row) = row_weak.upgrade() {
                            row.set_subtitle("Failed to open configuration file");
                        }
                    }
                },
            );
        });
    }
    config_group.add(&config_row);

    page.add(&config_group);
    dialog.add(&page);
    dialog.present(Some(parent));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_engine_index_matches_presets_and_falls_back_to_custom() {
        for (idx, (_, url)) in SEARCH_ENGINE_PRESETS.iter().enumerate() {
            assert_eq!(
                search_engine_index_for_url(url),
                u32::try_from(idx).unwrap_or(u32::MAX)
            );
        }
        assert_eq!(
            search_engine_index_for_url("https://search.brave.com/search?q={}"),
            4
        );
        assert_eq!(search_engine_index_for_url(""), 4);
    }

    #[test]
    fn hibernation_preset_round_trips_and_handles_edges() {
        assert_eq!(hibernation_secs_for_index(0), 900);
        assert_eq!(hibernation_secs_for_index(1), 1800);
        assert_eq!(hibernation_secs_for_index(2), 3600);
        assert_eq!(hibernation_secs_for_index(3), 0);
        assert_eq!(hibernation_secs_for_index(99), 900);

        for index in 0..=3 {
            let secs = hibernation_secs_for_index(index);
            assert_eq!(hibernation_preset_index(secs), index);
        }

        assert_eq!(hibernation_preset_index(0), 3);
        assert_eq!(hibernation_preset_index(1), 0);
        assert_eq!(hibernation_preset_index(600), 0);
        assert_eq!(hibernation_preset_index(1200), 1);
        assert_eq!(hibernation_preset_index(7200), 2);
    }

    #[test]
    fn color_scheme_parsing_and_indices_work() {
        assert_eq!(parse_color_scheme("system"), adw::ColorScheme::Default);
        assert_eq!(parse_color_scheme("light"), adw::ColorScheme::ForceLight);
        assert_eq!(parse_color_scheme("LIGHT"), adw::ColorScheme::ForceLight);
        assert_eq!(parse_color_scheme("dark"), adw::ColorScheme::ForceDark);
        assert_eq!(parse_color_scheme("DaRk"), adw::ColorScheme::ForceDark);
        assert_eq!(parse_color_scheme("unknown"), adw::ColorScheme::Default);
        assert_eq!(parse_color_scheme(""), adw::ColorScheme::Default);

        assert_eq!(color_scheme_index("system"), 0);
        assert_eq!(color_scheme_index("light"), 1);
        assert_eq!(color_scheme_index("DARK"), 2);
        assert_eq!(color_scheme_index("other"), 0);

        assert_eq!(color_scheme_str_for_index(0), "system");
        assert_eq!(color_scheme_str_for_index(1), "light");
        assert_eq!(color_scheme_str_for_index(2), "dark");
        assert_eq!(color_scheme_str_for_index(42), "system");
    }

    #[test]
    fn private_preferences_hide_normal_history_clear_and_isolate_session_target() {
        assert!(should_show_persistent_history_clear(false));
        assert!(!should_show_persistent_history_clear(true));
        // Private mode without an ephemeral session must never fall back to NetworkSession::default().
        assert!(target_network_session(true, None).is_none());
    }
}
