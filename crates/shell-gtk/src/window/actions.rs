use super::session::reopen_last_session;
use super::tabs::{
    TabSwitchTarget, hibernate_tabs, navigate_active_tab, open_new_tab,
    reload_or_recover_active_tab, reopen_last_closed_tab, switch_tab_by_target,
};
use super::webview::{adjust_active_zoom, is_allowed_web_navigation_uri};
use super::*;

pub(super) fn toggle_side_panel(state: &Rc<RefCell<BrowserState>>, ui: &UiRefs) {
    let next = !ui.split_view.shows_sidebar();
    if next {
        ui.side_panel.refresh();
    }
    ui.split_view.set_show_sidebar(next);
    if next {
        ui.side_panel.focus_search();
    } else {
        focus_active_content(state, ui);
    }
}
pub(super) fn wire_shield_popover(state: &Rc<RefCell<BrowserState>>, ui: &Rc<UiRefs>) {
    let popover = gtk4::Popover::new();
    popover.add_css_class("cavatina-app-menu");
    popover.set_width_request(260);

    let container = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
    container.set_margin_top(6);
    container.set_margin_bottom(6);
    container.set_margin_start(8);
    container.set_margin_end(8);
    popover.set_child(Some(&container));
    ui.shield_btn.set_popover(Some(&popover));

    {
        let weak = WindowWeak::new(state, ui);
        popover.connect_closed(move |_| {
            if let Some(ui) = weak.ui() {
                *ui.shield_status_label.borrow_mut() = None;
            }
        });
    }

    let weak = WindowWeak::new(state, ui);
    popover.connect_show(move |pop| {
        let Some((state, ui)) = weak.upgrade() else {
            return;
        };
        clear_box_children(&container);

        let global_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
        let global_label = gtk4::Label::builder()
            .label("Ad & Tracker Blocker")
            .xalign(0.0)
            .hexpand(true)
            .build();
        global_label.add_css_class("heading");
        let global_switch = gtk4::Switch::builder()
            .active(ui.adblock.is_enabled())
            .valign(gtk4::Align::Center)
            .build();
        global_row.append(&global_label);
        global_row.append(&global_switch);
        container.append(&global_row);

        {
            let weak = weak.clone();
            let pop_weak = pop.downgrade();
            global_switch.connect_state_set(move |_, active| {
                if let Some((state, ui)) = weak.upgrade() {
                    ui.adblock.set_enabled(active);
                    if !ui.is_private {
                        ui.config.borrow_mut().adblock_enabled = active;
                        if let Ok(path) = Config::default_config_path()
                            && let Err(err) = ui.config.borrow().save(&path)
                        {
                            let safe_err = redact_error_for_log(&err.to_string(), false);
                            tracing::warn!(err = %safe_err, "failed to persist adblock_enabled");
                        }
                    }
                    let uri = active_tab_uri(&state, &ui);
                    sync_shield_button_for_uri(&ui, uri.as_deref());
                    if let Some(view) = active_webview(&state, &ui) {
                        view.reload();
                    }
                }
                if let Some(p) = pop_weak.upgrade() {
                    p.popdown();
                }
                gtk4::glib::Propagation::Proceed
            });
        }

        let current_uri = active_tab_uri(&state, &ui);
        let status_host = current_uri.as_deref().and_then(extract_adblock_host);
        let status_site_paused = status_host
            .as_deref()
            .is_some_and(|h| is_host_paused_for_window(&ui, h));
        let (_, status_caption) = format_shield_status(
            ui.adblock.status(),
            status_host.as_deref(),
            status_site_paused,
            ui.is_private,
        );
        let status_label = gtk4::Label::builder()
            .label(&status_caption)
            .xalign(0.0)
            .ellipsize(gtk4::pango::EllipsizeMode::End)
            .max_width_chars(34)
            .build();
        status_label.add_css_class("dim-label");
        status_label.add_css_class("caption");
        *ui.shield_status_label.borrow_mut() = Some(status_label.downgrade());
        container.append(&status_label);

        if ui.adblock.is_enabled()
            && let Some(host) = status_host
        {
            container.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));

            let site_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
            let site_label = gtk4::Label::builder()
                .label(format!("Pause on {host}"))
                .xalign(0.0)
                .hexpand(true)
                .ellipsize(gtk4::pango::EllipsizeMode::End)
                .max_width_chars(26)
                .build();
            let is_paused = is_host_paused_for_window(&ui, &host);
            let site_switch = gtk4::Switch::builder()
                .active(is_paused)
                .valign(gtk4::Align::Center)
                .build();
            site_row.append(&site_label);
            site_row.append(&site_switch);
            container.append(&site_row);

            let weak = weak.clone();
            let pop_weak = pop.downgrade();
            let host_owned = host;
            site_switch.connect_state_set(move |_, paused| {
                if let Some((state, ui)) = weak.upgrade() {
                    if ui.is_private {
                        let mut set = ui.private_paused_hosts.borrow_mut();
                        if paused {
                            set.insert(host_owned.clone());
                        } else {
                            set.remove(&host_owned);
                        }
                        drop(set);

                        let live_views: Vec<webkit6::WebView> = {
                            let st = state.borrow();
                            st.pages
                                .values()
                                .filter_map(|entry| entry.webview.borrow().clone())
                                .collect()
                        };
                        for view in live_views {
                            let uri = view.uri().map(|u| u.to_string());
                            sync_webview_adblock_for_uri(&ui, &view, uri.as_deref());
                        }
                        if let Some(view) = active_webview(&state, &ui) {
                            view.reload();
                        }
                    } else {
                        if let Err(err) = ui.storage.set_adblock_host_paused(&host_owned, paused) {
                            let safe_host = redact_host_for_log(&host_owned, false);
                            let safe_err = redact_error_for_log(&err.to_string(), false);
                            tracing::warn!(
                                err = %safe_err,
                                host = %safe_host,
                                "failed to persist per-site adblock setting"
                            );
                        }
                        ui.adblock.set_host_paused(&host_owned, paused);
                        if let Some(view) = active_webview(&state, &ui) {
                            view.reload();
                        }
                    }
                    let uri = active_tab_uri(&state, &ui);
                    sync_shield_button_for_uri(&ui, uri.as_deref());
                }
                if let Some(p) = pop_weak.upgrade() {
                    p.popdown();
                }
                gtk4::glib::Propagation::Proceed
            });
        }
    });
}

pub(super) fn wire_nav_controls(
    state: &Rc<RefCell<BrowserState>>,
    ui: &Rc<UiRefs>,
    tab_button: &adw::TabButton,
    new_tab_btn: &gtk4::Button,
) {
    {
        let weak = WindowWeak::new(state, ui);
        ui.back_btn.connect_clicked(move |_| {
            if let Some((state, ui)) = weak.upgrade()
                && let Some(view) = active_webview(&state, &ui)
            {
                view.go_back();
            }
        });
    }

    {
        let weak = WindowWeak::new(state, ui);
        ui.forward_btn.connect_clicked(move |_| {
            if let Some((state, ui)) = weak.upgrade()
                && let Some(view) = active_webview(&state, &ui)
            {
                view.go_forward();
            }
        });
    }

    {
        let weak = WindowWeak::new(state, ui);
        ui.reload_btn.connect_clicked(move |_| {
            if let Some((state, ui)) = weak.upgrade() {
                reload_or_recover_active_tab(&state, &ui);
            }
        });
    }

    {
        let overview_weak = ui.overview.downgrade();
        tab_button.connect_clicked(move |_| {
            if let Some(overview) = overview_weak.upgrade() {
                overview.set_open(true);
            }
        });
    }

    {
        let weak = WindowWeak::new(state, ui);
        new_tab_btn.connect_clicked(move |_| {
            if let Some((state, ui)) = weak.upgrade() {
                open_new_tab(&state, &ui, SPEED_DIAL_URL, true);
            }
        });
    }

    {
        let omnibox_weak = ui.omnibox.downgrade();
        let focus_ctrl = gtk4::EventControllerFocus::new();
        focus_ctrl.connect_enter(move |_| {
            let omnibox_weak = omnibox_weak.clone();
            // Select all text on initial click-to-focus (like Safari/Chrome/Firefox)
            // without overriding drag-selections or subsequent clicks inside the URL.
            gtk4::glib::idle_add_local_once(move || {
                if let Some(entry) = omnibox_weak.upgrade()
                    && entry.has_focus()
                    && entry.selection_bounds().is_none()
                    && !entry.text().is_empty()
                {
                    entry.select_region(0, -1);
                }
            });
        });
        ui.omnibox.add_controller(focus_ctrl);
    }

    {
        let weak = WindowWeak::new(state, ui);
        ui.omnibox.connect_activate(move |entry| {
            let Some((state, ui)) = weak.upgrade() else {
                return;
            };
            let target = if let Some(selected) = ui.omnibox_ac.selected_url() {
                ui.omnibox_ac.dismiss();
                selected
            } else {
                ui.omnibox_ac.dismiss();
                let raw = entry.text();
                let cfg = ui.config.borrow();
                OmniboxInput::resolve(raw.as_str(), &cfg)
                    .target_url()
                    .to_owned()
            };
            navigate_active_tab(&state, &ui, &target);
        });
    }
}

fn build_menu_item(
    label: &str,
    shortcut: Option<&str>,
    popover: &gtk4::Popover,
    on_click: impl Fn() + 'static,
) -> gtk4::Button {
    let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 16);
    let title = gtk4::Label::new(Some(label));
    title.set_xalign(0.0);
    title.set_hexpand(true);
    row.append(&title);

    if let Some(hint) = shortcut {
        let accel = gtk4::Label::new(Some(hint));
        accel.add_css_class("dim-label");
        accel.add_css_class("caption");
        row.append(&accel);
    }

    let btn = gtk4::Button::new();
    btn.add_css_class("flat");
    btn.add_css_class("cavatina-menu-row");
    btn.set_child(Some(&row));

    let pop_weak = popover.downgrade();
    btn.connect_clicked(move |_| {
        if let Some(pop) = pop_weak.upgrade() {
            pop.popdown();
        }
        on_click();
    });
    btn
}

pub(super) fn wire_app_menu(
    menu_btn: &gtk4::MenuButton,
    downloads: &DownloadsManager,
    state: &Rc<RefCell<BrowserState>>,
    ui: &Rc<UiRefs>,
) {
    let popover = gtk4::Popover::new();
    popover.add_css_class("cavatina-app-menu");
    popover.set_width_request(240);

    let list = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
    let weak = WindowWeak::new(state, ui);

    {
        let weak = weak.clone();
        list.append(&build_menu_item(
            "New Tab",
            Some("Ctrl+T"),
            &popover,
            move || {
                if let Some((state, ui)) = weak.upgrade() {
                    open_new_tab(&state, &ui, SPEED_DIAL_URL, true);
                }
            },
        ));
    }
    {
        let weak = weak.clone();
        list.append(&build_menu_item(
            "New Window",
            Some("Ctrl+N"),
            &popover,
            move || {
                if let Some(ui) = weak.ui() {
                    open_new_normal_window(&ui);
                }
            },
        ));
    }
    {
        let weak = weak.clone();
        list.append(&build_menu_item(
            "New Private Window",
            Some("Ctrl+Shift+N"),
            &popover,
            move || {
                if let Some(ui) = weak.ui() {
                    open_private_window(&ui);
                }
            },
        ));
    }
    if !ui.is_private {
        let weak_reopen = weak.clone();
        let reopen_btn = build_menu_item("Reopen Last Session", None, &popover, move || {
            if let Some((state, ui)) = weak_reopen.upgrade() {
                reopen_last_session(&state, &ui);
            }
        });
        reopen_btn.set_tooltip_text(Some(
            "Reopen all windows and tabs from the previous session",
        ));
        list.append(&reopen_btn);

        let reopen_btn_weak = reopen_btn.downgrade();
        let session_coord = Rc::clone(&ui.session_coord);
        popover.connect_show(move |_| {
            if let Some(btn) = reopen_btn_weak.upgrade() {
                let has_last = session_coord.load_restorable_last_session().is_some();
                btn.set_sensitive(has_last);
            }
        });
    }

    list.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));

    {
        let weak = weak.clone();
        list.append(&build_menu_item(
            "Quick Switcher…",
            Some("Ctrl+K"),
            &popover,
            move || {
                if let Some((state, ui)) = weak.upgrade() {
                    open_quick_switcher(&state, &ui);
                }
            },
        ));
    }
    {
        let weak = weak.clone();
        list.append(&build_menu_item(
            "Side Panel",
            Some("F4"),
            &popover,
            move || {
                if let Some((state, ui)) = weak.upgrade() {
                    toggle_side_panel(&state, &ui);
                }
            },
        ));
    }
    {
        let weak = weak.clone();
        list.append(&build_menu_item(
            "Find in Page…",
            Some("Ctrl+F"),
            &popover,
            move || {
                if let Some(ui) = weak.ui() {
                    ui.find_bar.open();
                }
            },
        ));
    }
    {
        let weak = weak.clone();
        list.append(&build_menu_item(
            "Print…",
            Some("Ctrl+P"),
            &popover,
            move || {
                if let Some((state, ui)) = weak.upgrade() {
                    print_active_tab(&state, &ui);
                }
            },
        ));
    }
    {
        let downloads_btn_weak = downloads.button().downgrade();
        list.append(&build_menu_item("Downloads", None, &popover, move || {
            if let Some(btn) = downloads_btn_weak.upgrade() {
                btn.set_visible(true);
                btn.popup();
            }
        }));
    }

    list.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));

    {
        let weak = weak.clone();
        list.append(&build_menu_item(
            "Preferences…",
            Some("Ctrl+,"),
            &popover,
            move || {
                if let Some(ui) = weak.ui() {
                    open_preferences_dialog(&ui);
                }
            },
        ));
    }
    {
        let weak = weak.clone();
        list.append(&build_menu_item(
            "Developer Tools",
            Some("F12"),
            &popover,
            move || {
                if let Some((state, ui)) = weak.upgrade()
                    && let Some(view) = active_webview(&state, &ui)
                    && let Some(inspector) = view.inspector()
                {
                    inspector.show();
                }
            },
        ));
    }

    list.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));

    {
        let weak = weak.clone();
        list.append(&build_menu_item(
            "Quit Cavatina",
            Some("Ctrl+Q"),
            &popover,
            move || {
                if let Some(ui) = weak.ui() {
                    ui.session_coord.quit_application(&ui.app);
                }
            },
        ));
    }

    popover.set_child(Some(&list));
    menu_btn.set_popover(Some(&popover));
}
pub(super) fn open_preferences_dialog(ui: &UiRefs) {
    let Some(win) = ui.window.upgrade() else {
        return;
    };
    let session_coord = Rc::clone(&ui.session_coord);
    show_preferences_dialog(
        &win,
        Rc::clone(&ui.config),
        ui.is_private,
        ui.network_session.clone(),
        Rc::new(move || session_coord.clear_browsing_history()),
    );
}

pub(super) fn open_new_normal_window(ui: &UiRefs) {
    ui.session_coord.clear_recovery_pending();
    ui.session_coord.resume_session_persistence();
    let (win, _) = build_window_with_startup(
        &ui.app,
        Rc::clone(&ui.config),
        Rc::clone(&ui.storage),
        Rc::clone(&ui.session_coord),
        WindowMode::Normal,
        WindowStartup::Fresh,
    );
    win.present();
}

pub(super) fn open_private_window(ui: &UiRefs) {
    let (win, _) = build_window_with_startup(
        &ui.app,
        Rc::clone(&ui.config),
        Rc::clone(&ui.storage),
        Rc::clone(&ui.session_coord),
        WindowMode::Private,
        WindowStartup::Fresh,
    );
    win.present();
}

pub(super) fn open_private_window_at(ui: &UiRefs, url: &str) {
    if !is_allowed_external_open_uri(url) {
        return;
    }
    let (win, _) = build_window_with_startup(
        &ui.app,
        Rc::clone(&ui.config),
        Rc::clone(&ui.storage),
        Rc::clone(&ui.session_coord),
        WindowMode::Private,
        WindowStartup::InitialUrls(vec![url.to_owned()]),
    );
    win.present();
}

pub(super) fn print_active_tab(state: &Rc<RefCell<BrowserState>>, ui: &UiRefs) {
    if let Some(view) = active_webview(state, ui) {
        let win = ui.window.upgrade();
        let op = webkit6::PrintOperation::new(&view);
        let _ = op.run_dialog(win.as_ref());
    }
}

fn copyable_page_url(uri: &str) -> Option<&str> {
    let trimmed = uri.trim();
    if is_allowed_external_open_uri(trimmed) {
        Some(trimmed)
    } else {
        None
    }
}

fn format_hibernation_toast(count: usize) -> String {
    match count {
        0 => "No idle background tabs to hibernate".to_owned(),
        1 => "Hibernated 1 background tab".to_owned(),
        n => format!("Hibernated {n} background tabs"),
    }
}

pub(super) fn copy_active_url(state: &Rc<RefCell<BrowserState>>, ui: &UiRefs) {
    let Some(uri) = active_tab_uri(state, ui) else {
        let toast = adw::Toast::builder()
            .title("No web URL to copy")
            .use_markup(false)
            .timeout(2)
            .build();
        ui.toast_overlay.add_toast(toast);
        return;
    };
    let Some(clean) = copyable_page_url(&uri) else {
        let toast = adw::Toast::builder()
            .title("No web URL to copy")
            .use_markup(false)
            .timeout(2)
            .build();
        ui.toast_overlay.add_toast(toast);
        return;
    };
    let Some(win) = ui.window.upgrade() else {
        return;
    };
    win.clipboard().set_text(clean);
    let toast = adw::Toast::builder()
        .title("URL copied")
        .use_markup(false)
        .timeout(2)
        .build();
    ui.toast_overlay.add_toast(toast);
}
pub(super) fn open_quick_switcher(state: &Rc<RefCell<BrowserState>>, ui: &Rc<UiRefs>) {
    let open_tabs: Vec<OpenTabSnapshot> = {
        let st = state.borrow();
        st.workspace_manager
            .active_workspace()
            .tabs
            .iter()
            .map(|tab| OpenTabSnapshot {
                id: tab.id,
                title: tab.title.clone(),
                url: tab.url.clone(),
                hibernated: tab.hibernated
                    || st
                        .pages
                        .get(&tab.id)
                        .is_some_and(|e| e.webview.borrow().is_none()),
            })
            .collect()
    };

    let Some(win) = ui.window.upgrade() else {
        return;
    };
    let weak_action = WindowWeak::new(state, ui);
    let weak_dismiss = WindowWeak::new(state, ui);
    show_quick_switcher(
        &win,
        open_tabs,
        &ui.storage,
        ui.is_private,
        Rc::new(move |action| {
            let Some((state_for_action, ui_for_action)) = weak_action.upgrade() else {
                return;
            };
            match action {
                QuickAction::FocusTab(tab_id) => {
                    let target_page = {
                        let st = state_for_action.borrow();
                        st.pages.get(&tab_id).map(|entry| entry.tab_page.clone())
                    };
                    if let Some(page) = target_page {
                        ui_for_action.tab_view.set_selected_page(&page);
                        focus_active_content(&state_for_action, &ui_for_action);
                    }
                }
                QuickAction::Navigate(url) => {
                    if is_allowed_web_navigation_uri(&url) {
                        navigate_active_tab(&state_for_action, &ui_for_action, &url);
                    }
                }
                QuickAction::NewWindow => {
                    open_new_normal_window(&ui_for_action);
                }
                QuickAction::NewPrivateWindow => {
                    open_private_window(&ui_for_action);
                }
                QuickAction::ReopenLastSession => {
                    reopen_last_session(&state_for_action, &ui_for_action);
                }
                QuickAction::ToggleAdblock => {
                    let enabled = ui_for_action.adblock.toggle();
                    if !ui_for_action.is_private {
                        ui_for_action.config.borrow_mut().adblock_enabled = enabled;
                        if let Ok(path) = Config::default_config_path()
                            && let Err(err) = ui_for_action.config.borrow().save(&path)
                        {
                            let safe_err = redact_error_for_log(&err.to_string(), false);
                            tracing::warn!(err = %safe_err, "failed to persist adblock_enabled");
                        }
                    }
                    let uri = active_tab_uri(&state_for_action, &ui_for_action);
                    sync_shield_button_for_uri(&ui_for_action, uri.as_deref());
                    let msg = if enabled {
                        "Ad & Tracker Blocker enabled"
                    } else {
                        "Ad & Tracker Blocker disabled"
                    };
                    let toast = adw::Toast::builder()
                        .title(msg)
                        .use_markup(false)
                        .timeout(2)
                        .build();
                    ui_for_action.toast_overlay.add_toast(toast);
                }
                QuickAction::RefreshFilters => {
                    ui_for_action.adblock.refresh_remote_lists();
                    let toast = adw::Toast::builder()
                        .title("Refreshing adblock filter lists…")
                        .use_markup(false)
                        .timeout(2)
                        .build();
                    ui_for_action.toast_overlay.add_toast(toast);
                }
                QuickAction::HibernateBackgroundTabs => {
                    let count = hibernate_tabs(&state_for_action, &ui_for_action, 0);
                    let toast = adw::Toast::builder()
                        .title(format_hibernation_toast(count))
                        .use_markup(false)
                        .timeout(2)
                        .build();
                    ui_for_action.toast_overlay.add_toast(toast);
                }
                QuickAction::PrintPage => {
                    print_active_tab(&state_for_action, &ui_for_action);
                }
                QuickAction::CopyCurrentUrl => {
                    copy_active_url(&state_for_action, &ui_for_action);
                }
                QuickAction::OpenDevTools => {
                    if let Some(view) = active_webview(&state_for_action, &ui_for_action)
                        && let Some(inspector) = view.inspector()
                    {
                        inspector.show();
                    }
                }
                QuickAction::ToggleTabOverview => {
                    ui_for_action
                        .overview
                        .set_open(!ui_for_action.overview.is_open());
                }
            }
        }),
        Rc::new(move || {
            if let Some((state, ui)) = weak_dismiss.upgrade() {
                focus_active_content(&state, &ui);
            }
        }),
    );
}

pub(super) fn wire_shortcuts(
    window: &adw::ApplicationWindow,
    state: &Rc<RefCell<BrowserState>>,
    ui: &Rc<UiRefs>,
) -> gtk4::EventControllerKey {
    let controller = gtk4::EventControllerKey::new();
    controller.set_propagation_phase(gtk4::PropagationPhase::Capture);

    let weak = WindowWeak::new(state, ui);
    controller.connect_key_pressed(move |_, key, _keycode, modifiers| {
        let Some((state, ui)) = weak.upgrade() else {
            return gtk4::glib::Propagation::Proceed;
        };
        let relevant = modifiers
            & (gtk4::gdk::ModifierType::CONTROL_MASK
                | gtk4::gdk::ModifierType::SHIFT_MASK
                | gtk4::gdk::ModifierType::ALT_MASK);

        let ctrl_only = relevant == gtk4::gdk::ModifierType::CONTROL_MASK;
        let ctrl_shift = relevant
            == (gtk4::gdk::ModifierType::CONTROL_MASK | gtk4::gdk::ModifierType::SHIFT_MASK);
        let alt_only = relevant == gtk4::gdk::ModifierType::ALT_MASK;

        if ctrl_shift && matches!(key, gtk4::gdk::Key::n | gtk4::gdk::Key::N) {
            open_private_window(&ui);
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_only && matches!(key, gtk4::gdk::Key::n | gtk4::gdk::Key::N) {
            open_new_normal_window(&ui);
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_only && matches!(key, gtk4::gdk::Key::q | gtk4::gdk::Key::Q) {
            ui.session_coord.quit_application(&ui.app);
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_only && matches!(key, gtk4::gdk::Key::p | gtk4::gdk::Key::P) {
            print_active_tab(&state, &ui);
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_shift && matches!(key, gtk4::gdk::Key::c | gtk4::gdk::Key::C) {
            copy_active_url(&state, &ui);
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_only
            && matches!(
                key,
                gtk4::gdk::Key::Tab | gtk4::gdk::Key::KP_Tab | gtk4::gdk::Key::Page_Down
            )
        {
            switch_tab_by_target(&state, &ui, TabSwitchTarget::Next);
            return gtk4::glib::Propagation::Stop;
        }

        if (ctrl_shift
            && matches!(
                key,
                gtk4::gdk::Key::Tab | gtk4::gdk::Key::ISO_Left_Tab | gtk4::gdk::Key::KP_Tab
            ))
            || (ctrl_only && key == gtk4::gdk::Key::Page_Up)
        {
            switch_tab_by_target(&state, &ui, TabSwitchTarget::Previous);
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_only {
            let tab_target = match key {
                gtk4::gdk::Key::_1 | gtk4::gdk::Key::KP_1 => Some(TabSwitchTarget::Index(0)),
                gtk4::gdk::Key::_2 | gtk4::gdk::Key::KP_2 => Some(TabSwitchTarget::Index(1)),
                gtk4::gdk::Key::_3 | gtk4::gdk::Key::KP_3 => Some(TabSwitchTarget::Index(2)),
                gtk4::gdk::Key::_4 | gtk4::gdk::Key::KP_4 => Some(TabSwitchTarget::Index(3)),
                gtk4::gdk::Key::_5 | gtk4::gdk::Key::KP_5 => Some(TabSwitchTarget::Index(4)),
                gtk4::gdk::Key::_6 | gtk4::gdk::Key::KP_6 => Some(TabSwitchTarget::Index(5)),
                gtk4::gdk::Key::_7 | gtk4::gdk::Key::KP_7 => Some(TabSwitchTarget::Index(6)),
                gtk4::gdk::Key::_8 | gtk4::gdk::Key::KP_8 => Some(TabSwitchTarget::Index(7)),
                gtk4::gdk::Key::_9 | gtk4::gdk::Key::KP_9 => Some(TabSwitchTarget::Last),
                _ => None,
            };
            if let Some(target) = tab_target {
                switch_tab_by_target(&state, &ui, target);
                return gtk4::glib::Propagation::Stop;
            }
        }

        if ctrl_shift && matches!(key, gtk4::gdk::Key::t | gtk4::gdk::Key::T) {
            reopen_last_closed_tab(&state, &ui);
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_shift && matches!(key, gtk4::gdk::Key::o | gtk4::gdk::Key::O) {
            ui.overview.set_open(!ui.overview.is_open());
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_only && key == gtk4::gdk::Key::comma {
            open_preferences_dialog(&ui);
            return gtk4::glib::Propagation::Stop;
        }

        if relevant.is_empty() && key == gtk4::gdk::Key::F4 {
            toggle_side_panel(&state, &ui);
            return gtk4::glib::Propagation::Stop;
        }

        if (ctrl_only || ctrl_shift)
            && matches!(
                key,
                gtk4::gdk::Key::plus | gtk4::gdk::Key::equal | gtk4::gdk::Key::KP_Add
            )
        {
            adjust_active_zoom(&state, &ui, None, ZOOM_STEP);
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_only && matches!(key, gtk4::gdk::Key::minus | gtk4::gdk::Key::KP_Subtract) {
            adjust_active_zoom(&state, &ui, None, -ZOOM_STEP);
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_only && matches!(key, gtk4::gdk::Key::_0 | gtk4::gdk::Key::KP_0) {
            adjust_active_zoom(&state, &ui, Some(1.0), 0.0);
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_only && matches!(key, gtk4::gdk::Key::k | gtk4::gdk::Key::K) {
            open_quick_switcher(&state, &ui);
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_only && matches!(key, gtk4::gdk::Key::d | gtk4::gdk::Key::D) {
            ui.bookmark_btn.toggle_or_open();
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_only && matches!(key, gtk4::gdk::Key::t | gtk4::gdk::Key::T) {
            open_new_tab(&state, &ui, SPEED_DIAL_URL, true);
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_only && matches!(key, gtk4::gdk::Key::w | gtk4::gdk::Key::W) {
            if let Some(page) = ui.tab_view.selected_page() {
                ui.tab_view.close_page(&page);
            }
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_only && matches!(key, gtk4::gdk::Key::f | gtk4::gdk::Key::F) {
            ui.find_bar.open();
            return gtk4::glib::Propagation::Stop;
        }

        if ui.find_bar.is_open()
            && ((ctrl_only && matches!(key, gtk4::gdk::Key::g | gtk4::gdk::Key::G))
                || (relevant.is_empty() && key == gtk4::gdk::Key::F3))
        {
            ui.find_bar.find_next();
            return gtk4::glib::Propagation::Stop;
        }

        if ui.find_bar.is_open()
            && ((ctrl_shift && matches!(key, gtk4::gdk::Key::g | gtk4::gdk::Key::G))
                || (relevant == gtk4::gdk::ModifierType::SHIFT_MASK && key == gtk4::gdk::Key::F3))
        {
            ui.find_bar.find_previous();
            return gtk4::glib::Propagation::Stop;
        }

        if relevant.is_empty() && key == gtk4::gdk::Key::Escape {
            if ui.find_bar.is_open() {
                ui.find_bar.close();
                return gtk4::glib::Propagation::Stop;
            }
            if ui.split_view.shows_sidebar() {
                ui.split_view.set_show_sidebar(false);
                focus_active_content(&state, &ui);
                return gtk4::glib::Propagation::Stop;
            }
            if ui.omnibox.has_focus() {
                if ui.omnibox_ac.is_open() {
                    ui.omnibox_ac.dismiss();
                } else {
                    if let Some(uri) = active_tab_uri(&state, &ui) {
                        sync_omnibox_for_uri(&ui, &uri);
                    }
                    focus_active_content(&state, &ui);
                }
                return gtk4::glib::Propagation::Stop;
            }
        }

        if ctrl_only && matches!(key, gtk4::gdk::Key::l | gtk4::gdk::Key::L) {
            focus_omnibox(&ui);
            return gtk4::glib::Propagation::Stop;
        }

        if (ctrl_only && matches!(key, gtk4::gdk::Key::r | gtk4::gdk::Key::R))
            || (relevant.is_empty() && key == gtk4::gdk::Key::F5)
        {
            reload_or_recover_active_tab(&state, &ui);
            return gtk4::glib::Propagation::Stop;
        }

        if relevant.is_empty() && key == gtk4::gdk::Key::F12 {
            if let Some(view) = active_webview(&state, &ui)
                && let Some(inspector) = view.inspector()
            {
                inspector.show();
            }
            return gtk4::glib::Propagation::Stop;
        }

        if alt_only && key == gtk4::gdk::Key::Left {
            if let Some(view) = active_webview(&state, &ui) {
                view.go_back();
            }
            return gtk4::glib::Propagation::Stop;
        }

        if alt_only && key == gtk4::gdk::Key::Right {
            if let Some(view) = active_webview(&state, &ui) {
                view.go_forward();
            }
            return gtk4::glib::Propagation::Stop;
        }

        gtk4::glib::Propagation::Proceed
    });

    window.add_controller(controller.clone());
    controller
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copyable_page_url_accepts_http_and_https_only() {
        assert_eq!(
            copyable_page_url("https://github.com/titanmaru"),
            Some("https://github.com/titanmaru")
        );
        assert_eq!(
            copyable_page_url("http://localhost:8080/app"),
            Some("http://localhost:8080/app")
        );
        assert_eq!(copyable_page_url("cavatina://speeddial"), None);
        assert_eq!(copyable_page_url("about:blank"), None);
        assert_eq!(copyable_page_url(""), None);
    }

    #[test]
    fn format_hibernation_toast_handles_zero_one_and_many() {
        assert_eq!(
            format_hibernation_toast(0),
            "No idle background tabs to hibernate"
        );
        assert_eq!(format_hibernation_toast(1), "Hibernated 1 background tab");
        assert_eq!(format_hibernation_toast(4), "Hibernated 4 background tabs");
    }
}
