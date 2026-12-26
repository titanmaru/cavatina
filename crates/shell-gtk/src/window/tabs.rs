use super::session::persist_session_if_normal;
use super::webview::{load_trusted_uri, spawn_tab_webview};
use super::*;

pub(super) fn wire_tab_context_menu(
    window: &adw::ApplicationWindow,
    state: &Rc<RefCell<BrowserState>>,
    ui: &Rc<UiRefs>,
) {
    let menu = gtk4::gio::Menu::new();
    menu.append(Some("Pin / Unpin Tab"), Some("tab.toggle-pin"));
    menu.append(Some("Mute / Unmute Tab"), Some("tab.toggle-mute"));
    menu.append(Some("Duplicate Tab"), Some("tab.duplicate"));
    menu.append(Some("Close Other Tabs"), Some("tab.close-others"));
    ui.tab_view.set_menu_model(Some(&menu));

    let target_page: Rc<RefCell<Option<gtk4::glib::WeakRef<adw::TabPage>>>> =
        Rc::new(RefCell::new(None));

    let actions = gtk4::gio::SimpleActionGroup::new();

    let close_others_action = gtk4::gio::SimpleAction::new("close-others", None);
    {
        let target_page = Rc::clone(&target_page);
        let tab_view_weak = ui.tab_view.downgrade();
        close_others_action.connect_activate(move |_, _| {
            let Some(tab_view) = tab_view_weak.upgrade() else {
                return;
            };
            let Some(keep) = target_page.borrow().as_ref().and_then(|w| w.upgrade()) else {
                return;
            };
            let mut to_close = Vec::new();
            for i in 0..tab_view.n_pages() {
                let page = tab_view.nth_page(i);
                if page != keep && !page.is_pinned() {
                    to_close.push(page);
                }
            }
            for page in to_close {
                tab_view.close_page(&page);
            }
        });
    }
    actions.add_action(&close_others_action);

    let toggle_pin_action = gtk4::gio::SimpleAction::new("toggle-pin", None);
    {
        let target_page = Rc::clone(&target_page);
        let weak = WindowWeak::new(state, ui);
        toggle_pin_action.connect_activate(move |_, _| {
            let Some((state, ui)) = weak.upgrade() else {
                return;
            };
            let Some(page) = target_page.borrow().as_ref().and_then(|w| w.upgrade()) else {
                return;
            };
            let next_pinned = !page.is_pinned();
            ui.tab_view.set_page_pinned(&page, next_pinned);
            {
                let mut st = state.borrow_mut();
                if let Some(&tab_id) = st.page_to_tab.get(&page) {
                    let _ = st.workspace_manager.toggle_pin(tab_id);
                }
            }
            persist_session_if_normal(&state, &ui);
        });
    }
    actions.add_action(&toggle_pin_action);

    let toggle_mute_action = gtk4::gio::SimpleAction::new("toggle-mute", None);
    {
        let target_page = Rc::clone(&target_page);
        let state_weak = Rc::downgrade(state);
        toggle_mute_action.connect_activate(move |_, _| {
            let Some(state) = state_weak.upgrade() else {
                return;
            };
            let Some(page) = target_page.borrow().as_ref().and_then(|w| w.upgrade()) else {
                return;
            };
            let webview = {
                let st = state.borrow();
                st.page_to_tab
                    .get(&page)
                    .and_then(|id| st.pages.get(id))
                    .and_then(|entry| entry.webview.borrow().clone())
            };
            if let Some(view) = webview {
                let next_muted = !view.is_muted();
                view.set_is_muted(next_muted);
                sync_tab_indicator_icon(&page, false, next_muted, view.is_playing_audio());
            }
        });
    }
    actions.add_action(&toggle_mute_action);

    let duplicate_action = gtk4::gio::SimpleAction::new("duplicate", None);
    {
        let target_page = Rc::clone(&target_page);
        let weak = WindowWeak::new(state, ui);
        duplicate_action.connect_activate(move |_, _| {
            let Some((state, ui)) = weak.upgrade() else {
                return;
            };
            let Some(page) = target_page.borrow().as_ref().and_then(|w| w.upgrade()) else {
                return;
            };
            let url = {
                let st = state.borrow();
                st.page_to_tab.get(&page).and_then(|&tab_id| {
                    st.workspace_manager
                        .active_workspace()
                        .tabs
                        .iter()
                        .find(|t| t.id == tab_id)
                        .map(|t| t.url.clone())
                })
            };
            if let Some(url) = url {
                open_new_tab(&state, &ui, &url, false);
            }
        });
    }
    actions.add_action(&duplicate_action);

    window.insert_action_group("tab", Some(&actions));

    {
        let target_page = Rc::clone(&target_page);
        let close_others = close_others_action;
        ui.tab_view.connect_setup_menu(move |view, page| {
            *target_page.borrow_mut() = page.map(adw::TabPage::downgrade);
            close_others.set_enabled(view.n_pages() > 1);
        });
    }
}

pub(super) fn wire_tab_view(state: &Rc<RefCell<BrowserState>>, ui: &Rc<UiRefs>) {
    {
        let weak = WindowWeak::new(state, ui);
        ui.tab_view.connect_selected_page_notify(move |view| {
            let Some((state, ui)) = weak.upgrade() else {
                return;
            };
            let Some(page) = view.selected_page() else {
                ui.permission_bar.set_active_tab(None);
                return;
            };

            let selected = {
                let mut st = state.borrow_mut();
                let Some(&tab_id) = st.page_to_tab.get(&page) else {
                    return;
                };
                let _ = st.workspace_manager.activate_tab(tab_id, now_unix_secs());
                let url = st
                    .workspace_manager
                    .active_workspace()
                    .tabs
                    .iter()
                    .find(|t| t.id == tab_id)
                    .map(|t| t.url.clone())
                    .unwrap_or_default();
                let entry = st.pages.get(&tab_id).cloned();
                (tab_id, url, entry)
            };

            let (tab_id, url, entry) = selected;
            ui.hover_pill.set_url(None);
            ui.find_bar.on_active_tab_changed();

            if let Some(entry) = entry {
                if entry.is_recovery.get() {
                    ui.omnibox_ac.set_programmatic_text("");
                    ui.bookmark_btn.sync_for_url(SPEED_DIAL_URL);
                    ui.permission_bar.set_active_tab(None);
                    ui.back_btn.set_sensitive(false);
                    ui.forward_btn.set_sensitive(false);
                    sync_shield_button_for_uri(&ui, None);
                    return;
                }

                if entry.is_crashed.get() {
                    sync_omnibox_for_uri(&ui, &url);
                    ui.bookmark_btn.sync_for_url(&url);
                    ui.permission_bar.set_active_tab(None);
                    ui.back_btn.set_sensitive(false);
                    ui.forward_btn.set_sensitive(false);
                    sync_shield_button_for_uri(&ui, Some(&url));
                    return;
                }

                sync_omnibox_for_uri(&ui, &url);
                ui.bookmark_btn.sync_for_url(&url);
                ui.permission_bar.set_active_tab(Some(tab_id));
                sync_shield_button_for_uri(&ui, Some(&url));
                let webview = wake_tab_if_needed(tab_id, &entry, &url, &state, &ui);
                sync_nav_buttons(&webview, &ui);
            } else {
                sync_omnibox_for_uri(&ui, &url);
                ui.bookmark_btn.sync_for_url(&url);
                ui.permission_bar.set_active_tab(Some(tab_id));
                sync_shield_button_for_uri(&ui, Some(&url));
            }

            persist_session_if_normal(&state, &ui);
        });
    }

    {
        let state_weak = Rc::downgrade(state);
        ui.tab_view.connect_indicator_activated(move |_view, page| {
            let Some(state) = state_weak.upgrade() else {
                return;
            };
            let webview = {
                let st = state.borrow();
                st.page_to_tab
                    .get(page)
                    .and_then(|id| st.pages.get(id))
                    .and_then(|entry| entry.webview.borrow().clone())
            };
            if let Some(view) = webview {
                let next_muted = !view.is_muted();
                view.set_is_muted(next_muted);
                sync_tab_indicator_icon(page, false, next_muted, view.is_playing_audio());
            }
        });
    }

    {
        let weak = WindowWeak::new(state, ui);
        ui.tab_view.connect_close_page(move |view, page| {
            let Some((state, ui)) = weak.upgrade() else {
                view.close_page_finish(page, true);
                return gtk4::glib::Propagation::Stop;
            };
            let closed_tab = {
                let mut st = state.borrow_mut();
                if let Some(tab_id) = st.page_to_tab.remove(page) {
                    let entry = st.pages.remove(&tab_id);
                    let _ = st.workspace_manager.close_tab(tab_id);
                    Some((tab_id, entry))
                } else {
                    None
                }
            };

            if let Some((tab_id, entry)) = closed_tab {
                ui.permission_bar.deny_for_tab(tab_id);
                if let Some(entry) = entry {
                    if entry.is_recovery.replace(false) {
                        ui.session_coord.clear_recovery_pending();
                    }
                    if let Some(hook_id) = entry.recovery_hook_id.take() {
                        ui.session_coord.unregister_recovery_dismiss_hook(hook_id);
                    }
                    let _old_view = entry.webview.borrow_mut().take();
                    *entry.session_state.borrow_mut() = None;
                    clear_box_children(&entry.container);
                }
            }

            view.close_page_finish(page, true);

            if view.n_pages() == 0 {
                let weak_idle = weak.clone();
                gtk4::glib::idle_add_local_once(move || {
                    if let Some((state_idle, ui_idle)) = weak_idle.upgrade()
                        && ui_idle.tab_view.n_pages() == 0
                    {
                        open_new_tab(&state_idle, &ui_idle, SPEED_DIAL_URL, false);
                    }
                });
            } else {
                persist_session_if_normal(&state, &ui);
            }

            gtk4::glib::Propagation::Stop
        });
    }

    {
        let weak = WindowWeak::new(state, ui);
        ui.overview.connect_create_tab(move |_| {
            if let Some((state, ui)) = weak.upgrade() {
                open_new_tab(&state, &ui, SPEED_DIAL_URL, false)
            } else {
                adw::TabView::new().append(&gtk4::Box::new(gtk4::Orientation::Vertical, 0))
            }
        });
    }
}
fn can_hibernate_tab_entry(is_recovery: bool, is_crashed: bool) -> bool {
    !is_recovery && !is_crashed
}

pub(super) fn hibernate_tabs(
    state: &Rc<RefCell<BrowserState>>,
    ui: &UiRefs,
    timeout_secs: u64,
) -> usize {
    hibernate_tabs_with_permission_bar(state, &ui.permission_bar, timeout_secs)
}

pub(super) fn hibernate_tabs_with_permission_bar(
    state: &Rc<RefCell<BrowserState>>,
    permission_bar: &PermissionBar,
    timeout_secs: u64,
) -> usize {
    let to_hibernate: Vec<(TabId, TabEntry, String)> = {
        let mut st = state.borrow_mut();
        let ids = st
            .workspace_manager
            .hibernate_idle_tabs(now_unix_secs(), timeout_secs);
        ids.into_iter()
            .filter_map(|id| {
                let entry = st.pages.get(&id)?.clone();
                if !can_hibernate_tab_entry(entry.is_recovery.get(), entry.is_crashed.get()) {
                    return None;
                }
                let title = st
                    .workspace_manager
                    .active_workspace()
                    .tabs
                    .iter()
                    .find(|t| t.id == id)
                    .map(|t| t.title.clone())
                    .unwrap_or_default();
                Some((id, entry, title))
            })
            .collect()
    };

    let count = to_hibernate.len();
    for (tab_id, entry, title) in to_hibernate {
        permission_bar.deny_for_tab(tab_id);
        hibernate_tab_entry(&entry, &title);
    }
    if count > 0 {
        tracing::info!(count, "hibernated idle background tabs");
    }
    count
}

fn hibernate_tab_entry(entry: &TabEntry, title: &str) {
    if let Some(old_view) = entry.webview.borrow_mut().take() {
        *entry.session_state.borrow_mut() = old_view.session_state();
    }
    clear_box_children(&entry.container);

    let placeholder = build_hibernated_placeholder(title);
    entry.container.append(&placeholder);
    entry.tab_page.set_loading(false);
    sync_tab_indicator_icon(&entry.tab_page, true, false, false);
}

pub(super) fn sync_tab_indicator_icon(
    page: &adw::TabPage,
    hibernated: bool,
    muted: bool,
    audible: bool,
) {
    if hibernated {
        page.set_indicator_icon(Some(&gtk4::gio::ThemedIcon::new(
            "weather-clear-night-symbolic",
        )));
        page.set_indicator_tooltip("Tab sleeping to save memory");
    } else if muted {
        page.set_indicator_icon(Some(&gtk4::gio::ThemedIcon::new(
            "audio-volume-muted-symbolic",
        )));
        page.set_indicator_tooltip("Unmute tab");
    } else if audible {
        page.set_indicator_icon(Some(&gtk4::gio::ThemedIcon::new(
            "audio-volume-high-symbolic",
        )));
        page.set_indicator_tooltip("Mute tab");
    } else {
        page.set_indicator_icon(gtk4::gio::Icon::NONE);
        page.set_indicator_tooltip("");
    }
}

pub(super) fn wake_tab_if_needed(
    tab_id: TabId,
    entry: &TabEntry,
    url: &str,
    state: &Rc<RefCell<BrowserState>>,
    ui: &Rc<UiRefs>,
) -> webkit6::WebView {
    if let Some(existing) = entry.webview.borrow().clone() {
        return existing;
    }

    clear_box_children(&entry.container);
    entry.is_crashed.set(false);
    let webview = spawn_tab_webview(tab_id, &entry.tab_page, &entry.trusted_uri, state, ui);
    entry.container.append(&webview);
    *entry.webview.borrow_mut() = Some(webview.clone());
    sync_tab_indicator_icon(
        &entry.tab_page,
        false,
        webview.is_muted(),
        webview.is_playing_audio(),
    );

    let target = if url.trim().is_empty() {
        SPEED_DIAL_URL
    } else {
        url
    };

    if let Some(saved_state) = entry.session_state.borrow_mut().take() {
        webview.restore_session_state(&saved_state);
        if let Some(current_item) = webview
            .back_forward_list()
            .and_then(|list| list.current_item())
        {
            if let Some(uri) = current_item.uri() {
                *entry.trusted_uri.borrow_mut() = Some(uri.to_string());
            }
            webview.go_to_back_forward_list_item(&current_item);
            return webview;
        }
    }

    sync_webview_adblock_for_uri(ui, &webview, Some(target));
    load_trusted_uri(&webview, &entry.trusted_uri, target);
    webview
}

pub(super) fn reload_or_recover_active_tab(state: &Rc<RefCell<BrowserState>>, ui: &Rc<UiRefs>) {
    let Some(page) = ui.tab_view.selected_page() else {
        return;
    };
    let active_info = {
        let st = state.borrow();
        st.page_to_tab.get(&page).copied().and_then(|tab_id| {
            let entry = st.pages.get(&tab_id)?.clone();
            let url = st
                .workspace_manager
                .active_workspace()
                .tabs
                .iter()
                .find(|t| t.id == tab_id)
                .map(|t| t.url.clone())
                .unwrap_or_default();
            Some((tab_id, entry, url))
        })
    };

    let Some((tab_id, entry, url)) = active_info else {
        return;
    };
    if let Some(view) = entry.webview.borrow().clone() {
        if view.is_loading() {
            view.stop_loading();
        } else {
            view.reload();
        }
        return;
    }
    if entry.is_crashed.replace(false) {
        let wv = wake_tab_if_needed(tab_id, &entry, &url, state, ui);
        if ui.tab_view.selected_page().as_ref() == Some(&entry.tab_page) {
            ui.permission_bar.set_active_tab(Some(tab_id));
        }
        wv.grab_focus();
        sync_nav_buttons(&wv, ui);
    }
}

fn build_hibernated_placeholder(title: &str) -> gtk4::Box {
    let box_widget = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(8)
        .halign(gtk4::Align::Center)
        .valign(gtk4::Align::Center)
        .vexpand(true)
        .hexpand(true)
        .build();
    box_widget.add_css_class("cavatina-hibernated-box");

    let icon = gtk4::Image::from_icon_name("weather-clear-night-symbolic");
    icon.set_pixel_size(32);

    let heading = gtk4::Label::new(Some("Tab sleeping to save memory"));
    heading.add_css_class("title-4");

    let subtitle_text = if title.trim().is_empty() {
        "Select this tab to reload it".to_owned()
    } else {
        title.to_owned()
    };
    let subtitle = gtk4::Label::new(Some(&subtitle_text));
    subtitle.add_css_class("dim-label");

    box_widget.append(&icon);
    box_widget.append(&heading);
    box_widget.append(&subtitle);
    box_widget
}
pub(super) fn navigate_active_tab(
    state: &Rc<RefCell<BrowserState>>,
    ui: &Rc<UiRefs>,
    target: &str,
) {
    if let Some(page) = ui.tab_view.selected_page() {
        let active_pair = {
            let mut st = state.borrow_mut();
            st.page_to_tab.get(&page).copied().and_then(|tab_id| {
                let title = display_title_for_uri(target, "");
                let _ = st.workspace_manager.update_tab(
                    tab_id,
                    Some(target.to_owned()),
                    Some(title.clone()),
                );
                st.pages
                    .get(&tab_id)
                    .cloned()
                    .map(|handles| (tab_id, handles, title))
            })
        };

        if let Some((tab_id, handles, title)) = active_pair {
            if !ui.is_private {
                ui.session_coord.resume_session_persistence();
            }
            if handles.is_recovery.replace(false) {
                ui.session_coord.clear_recovery_pending();
            }
            if let Some(hook_id) = handles.recovery_hook_id.take() {
                ui.session_coord.unregister_recovery_dismiss_hook(hook_id);
            }
            handles.is_crashed.set(false);
            ui.permission_bar.deny_for_tab(tab_id);
            handles.tab_page.set_title(&title);
            sync_omnibox_for_uri(ui, target);
            ui.bookmark_btn.sync_for_url(target);
            sync_shield_button_for_uri(ui, Some(target));
            *handles.session_state.borrow_mut() = None;
            let webview = wake_tab_if_needed(tab_id, &handles, target, state, ui);
            sync_webview_adblock_for_uri(ui, &webview, Some(target));
            load_trusted_uri(&webview, &handles.trusted_uri, target);
            webview.grab_focus();
            persist_session_if_normal(state, ui);
            return;
        }
    }

    open_new_tab(state, ui, target, false);
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TabSwitchTarget {
    Index(usize),
    Last,
    Next,
    Previous,
}

fn resolve_tab_switch_index(
    current: usize,
    total: usize,
    target: TabSwitchTarget,
) -> Option<usize> {
    if total == 0 {
        return None;
    }
    match target {
        TabSwitchTarget::Index(idx) => (idx < total).then_some(idx),
        TabSwitchTarget::Last => Some(total - 1),
        TabSwitchTarget::Next => Some((current + 1) % total),
        TabSwitchTarget::Previous => Some((current + total - 1) % total),
    }
}

pub(super) fn switch_tab_by_target(
    state: &Rc<RefCell<BrowserState>>,
    ui: &UiRefs,
    target: TabSwitchTarget,
) {
    let Ok(total) = usize::try_from(ui.tab_view.n_pages()) else {
        return;
    };
    let current = ui
        .tab_view
        .selected_page()
        .and_then(|page| usize::try_from(ui.tab_view.page_position(&page)).ok())
        .unwrap_or(0);
    if let Some(dest) = resolve_tab_switch_index(current, total, target)
        && let Ok(pos) = i32::try_from(dest)
    {
        let page = ui.tab_view.nth_page(pos);
        ui.tab_view.set_selected_page(&page);
        if !ui.find_bar.is_open() {
            focus_active_content(state, ui);
        }
    }
}
pub(super) fn open_new_tab(
    state: &Rc<RefCell<BrowserState>>,
    ui: &Rc<UiRefs>,
    url: &str,
    focus_bar: bool,
) -> adw::TabPage {
    if !ui.is_private {
        ui.session_coord.clear_recovery_pending();
        ui.session_coord.resume_session_persistence();
    }
    let initial_title = display_title_for_uri(url, "");
    let tab_id = {
        let mut st = state.borrow_mut();
        st.workspace_manager
            .open_tab(url, &initial_title, now_unix_secs())
    };

    let page = attach_tab_page(
        state,
        ui,
        tab_id,
        url,
        &initial_title,
        focus_bar,
        false,
        true,
    );
    persist_session_if_normal(state, ui);
    page
}

pub(super) fn reopen_last_closed_tab(state: &Rc<RefCell<BrowserState>>, ui: &Rc<UiRefs>) {
    let reopened = {
        let mut st = state.borrow_mut();
        let maybe_id = st.workspace_manager.reopen_last_closed(now_unix_secs());
        maybe_id.map(|tab_id| {
            let (url, title) = st
                .workspace_manager
                .active_workspace()
                .tabs
                .iter()
                .find(|t| t.id == tab_id)
                .map(|t| (t.url.clone(), display_title_for_uri(&t.url, &t.title)))
                .unwrap_or_else(|| (SPEED_DIAL_URL.to_owned(), String::from("Speed Dial")));
            (tab_id, url, title)
        })
    };

    let Some((tab_id, url, title)) = reopened else {
        return;
    };

    attach_tab_page(state, ui, tab_id, &url, &title, false, false, true);
    persist_session_if_normal(state, ui);
}

#[allow(clippy::too_many_arguments)]
pub(super) fn attach_tab_page(
    state: &Rc<RefCell<BrowserState>>,
    ui: &Rc<UiRefs>,
    tab_id: TabId,
    url: &str,
    initial_title: &str,
    focus_bar: bool,
    start_hibernated: bool,
    select_tab: bool,
) -> adw::TabPage {
    let container = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    container.set_vexpand(true);
    container.set_hexpand(true);

    let trusted_uri: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let tab_page = ui.tab_view.append(&container);
    tab_page.set_title(initial_title);

    let webview_slot: Rc<RefCell<Option<webkit6::WebView>>> = Rc::new(RefCell::new(None));
    let entry = TabEntry {
        tab_page: tab_page.clone(),
        container: container.clone(),
        webview: Rc::clone(&webview_slot),
        session_state: Rc::new(RefCell::new(None)),
        trusted_uri: Rc::clone(&trusted_uri),
        is_recovery: Rc::new(Cell::new(false)),
        recovery_hook_id: Rc::new(Cell::new(None)),
        is_crashed: Rc::new(Cell::new(false)),
    };

    {
        let mut st = state.borrow_mut();
        st.pages.insert(tab_id, entry.clone());
        st.page_to_tab.insert(tab_page.clone(), tab_id);
    }

    if start_hibernated {
        hibernate_tab_entry(&entry, initial_title);
    } else {
        let webview = spawn_tab_webview(tab_id, &tab_page, &trusted_uri, state, ui);
        container.append(&webview);
        *webview_slot.borrow_mut() = Some(webview.clone());
        sync_webview_adblock_for_uri(ui, &webview, Some(url));
        load_trusted_uri(&webview, &trusted_uri, url);

        if select_tab {
            ui.tab_view.set_selected_page(&tab_page);
            ui.permission_bar.set_active_tab(Some(tab_id));
            sync_omnibox_for_uri(ui, url);
            ui.bookmark_btn.sync_for_url(url);
            sync_shield_button_for_uri(ui, Some(url));
            sync_nav_buttons(&webview, ui);
        } else if ui.tab_view.selected_page().as_ref() == Some(&tab_page) {
            ui.permission_bar.set_active_tab(Some(tab_id));
        }
    }

    if focus_bar {
        focus_omnibox(ui);
    }

    tab_page
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_tab_switch_index_handles_digits_last_and_wrapping() {
        assert_eq!(resolve_tab_switch_index(0, 0, TabSwitchTarget::Next), None);
        assert_eq!(
            resolve_tab_switch_index(0, 5, TabSwitchTarget::Index(2)),
            Some(2)
        );
        assert_eq!(
            resolve_tab_switch_index(0, 2, TabSwitchTarget::Index(4)),
            None
        );
        assert_eq!(
            resolve_tab_switch_index(1, 5, TabSwitchTarget::Last),
            Some(4)
        );
        assert_eq!(
            resolve_tab_switch_index(4, 5, TabSwitchTarget::Next),
            Some(0)
        );
        assert_eq!(
            resolve_tab_switch_index(0, 5, TabSwitchTarget::Previous),
            Some(4)
        );
    }
    #[test]
    fn can_hibernate_tab_entry_skips_recovery_and_crashed_tabs() {
        assert!(can_hibernate_tab_entry(false, false));
        assert!(!can_hibernate_tab_entry(true, false));
        assert!(!can_hibernate_tab_entry(false, true));
        assert!(!can_hibernate_tab_entry(true, true));
    }
}
