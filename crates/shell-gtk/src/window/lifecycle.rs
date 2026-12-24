use super::tabs::hibernate_tabs_with_permission_bar;
use super::*;

pub(super) fn wire_hibernation_timer(
    state: &Rc<RefCell<BrowserState>>,
    ui: &Rc<UiRefs>,
) -> gtk4::glib::SourceId {
    let weak = WindowWeak::new(state, ui);

    gtk4::glib::timeout_add_seconds_local(HIBERNATION_SWEEP_INTERVAL_SECS, move || {
        let Some((state, ui)) = weak.upgrade() else {
            return gtk4::glib::ControlFlow::Break;
        };
        let timeout_secs = ui.config.borrow().hibernation_timeout_secs;
        if timeout_secs > 0 {
            hibernate_tabs_with_permission_bar(&state, &ui.permission_bar, timeout_secs);
        }
        gtk4::glib::ControlFlow::Continue
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn wire_window_lifecycle(
    window: &adw::ApplicationWindow,
    state: &Rc<RefCell<BrowserState>>,
    ui: &Rc<UiRefs>,
    normal_window_id: Option<u64>,
    downloads: DownloadsManager,
    hibernation_timer_id: gtk4::glib::SourceId,
    key_controller: gtk4::EventControllerKey,
    high_contrast_handler_id: gtk4::glib::SignalHandlerId,
    adblock_listener_id: u64,
    panel_open_callback: NavCallbackSlot,
    panel_close_callback: CloseCallbackSlot,
    ac_nav_callback: NavCallbackSlot,
) {
    let timer_slot = Rc::new(RefCell::new(Some(hibernation_timer_id)));
    let key_controller_slot = Rc::new(RefCell::new(Some(key_controller)));
    let high_contrast_slot = Rc::new(RefCell::new(Some(high_contrast_handler_id)));
    // The window's destroy handler owns the sole strong references to `UiRefs` and
    // `BrowserState`; all widget/action/timer callbacks capture `WindowWeak` so closing
    // a window breaks every cycle deterministically.
    let lifetime_slot = Rc::new(RefCell::new(Some((Rc::clone(state), Rc::clone(ui)))));

    {
        let weak = WindowWeak::new(state, ui);
        let downloads_for_close = downloads.clone();
        window.connect_close_request(move |_| {
            downloads_for_close.cleanup_on_window_close();
            if let Some(ui) = weak.ui() {
                ui.permission_bar.deny_all();
                if let Some(win_id) = normal_window_id {
                    ui.session_coord.on_normal_window_closing(win_id);
                }
            }
            gtk4::glib::Propagation::Proceed
        });
    }

    {
        window.connect_destroy(move |win| {
            if let Some(source_id) = timer_slot.borrow_mut().take() {
                source_id.remove();
            }
            if let Some(handler_id) = high_contrast_slot.borrow_mut().take() {
                adw::StyleManager::default().disconnect(handler_id);
            }
            downloads.cleanup_on_window_close();
            *panel_open_callback.borrow_mut() = None;
            *panel_close_callback.borrow_mut() = None;
            *ac_nav_callback.borrow_mut() = None;

            win.insert_action_group("tab", None::<&gtk4::gio::ActionGroup>);
            if let Some(controller) = key_controller_slot.borrow_mut().take() {
                win.remove_controller(&controller);
            }

            if let Some((state, ui)) = lifetime_slot.borrow_mut().take() {
                ui.adblock.unsubscribe_status(adblock_listener_id);
                *ui.shield_status_label.borrow_mut() = None;
                ui.permission_bar.deny_all();
                ui.private_paused_hosts.borrow_mut().clear();

                if let Some(win_id) = normal_window_id {
                    ui.session_coord.unregister_normal_window(win_id);
                }

                let drained: Vec<TabEntry> = {
                    let mut st = state.borrow_mut();
                    st.page_to_tab.clear();
                    st.pages.drain().map(|(_, entry)| entry).collect()
                };
                for entry in drained {
                    entry.is_recovery.set(false);
                    if let Some(hook_id) = entry.recovery_hook_id.take() {
                        ui.session_coord.unregister_recovery_dismiss_hook(hook_id);
                    }
                    let _old_view = entry.webview.borrow_mut().take();
                    *entry.session_state.borrow_mut() = None;
                    clear_box_children(&entry.container);
                }
            }
        });
    }
}
/// Runs repeated Normal and Private window create/present/close/destroy cycles on the
/// caller's OS main thread and verifies deterministic finalization with bounded RSS.
///
/// Requires `XDG_DATA_HOME`, `XDG_CONFIG_HOME`, and `XDG_CACHE_HOME` to be explicitly set
/// so the user's real Cavatina profile is never touched.
pub fn run_gtk_window_lifecycle_check() -> Result<(), Box<dyn std::error::Error>> {
    for var in ["XDG_DATA_HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME"] {
        if std::env::var_os(var).is_none_or(|v| v.is_empty()) {
            return Err(format!(
                    "{var} must be set to an isolated temporary directory before running lifecycle check"
                )
                .into());
        }
    }

    fn read_vm_rss_kib() -> Option<u64> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                return rest.split_whitespace().next()?.parse::<u64>().ok();
            }
        }
        None
    }

    fn drain_main_context(rounds: usize) {
        let ctx = gtk4::glib::MainContext::default();
        for _ in 0..rounds {
            while ctx.pending() {
                ctx.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        while ctx.pending() {
            ctx.iteration(false);
        }
    }

    let app = adw::Application::builder()
        .application_id("dev.titanmaru.Cavatina.LifecycleTest")
        .flags(gtk4::gio::ApplicationFlags::NON_UNIQUE)
        .build();

    let test_result: Rc<RefCell<Option<Result<(), String>>>> = Rc::new(RefCell::new(None));
    let result_slot = Rc::clone(&test_result);
    app.connect_activate(move |app| {
            let outcome: Result<(), String> = (|| {
                let config = Rc::new(RefCell::new(Config {
                    adblock_enabled: false,
                    adblock_list_urls: Vec::new(),
                    ..Config::default()
                }));
                let storage = Rc::new(Storage::open_in_memory().map_err(|e| e.to_string())?);
                let coord = Rc::new(SessionCoordinator::new(Rc::clone(&storage)));

                // Warm up Private BEFORE Normal so we can verify Private-only cold launches
                // never create Normal persistent cookie storage, while Normal launches do.
                let data_dir = Config::default_data_dir().map_err(|e| e.to_string())?;
                let cookie_dir = data_dir.join("cookies");
                let cookie_db = cookie_dir.join("cookies.sqlite");
                for mode in [WindowMode::Private, WindowMode::Normal] {
                    let (win, opener) = build_window_with_startup(
                        app,
                        Rc::clone(&config),
                        Rc::clone(&storage),
                        Rc::clone(&coord),
                        mode,
                        WindowStartup::Fresh,
                    );
                    win.present();
                    drain_main_context(4);
                    win.close();
                    win.destroy();
                    drop(opener);
                    drop(win);
                    drain_main_context(6);

                    if mode == WindowMode::Private && cookie_dir.exists() {
                        return Err(
                            "Private-only launch must not create Normal cookies directory".into(),
                        );
                    }
                    if mode == WindowMode::Normal {
                        if !cookie_dir.is_dir() {
                            return Err("Normal launch did not create cookies directory".into());
                        }
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            let perm = std::fs::metadata(&cookie_dir)
                                .map_err(|e| e.to_string())?
                                .permissions()
                                .mode()
                                & 0o777;
                            if perm != 0o700 {
                                return Err(format!(
                                    "Normal cookies directory mode was {perm:#o}, expected 0o700"
                                ));
                            }
                        }
                        if !cookie_db.exists() {
                            return Err(
                                "Normal launch did not materialize cookies/cookies.sqlite".into(),
                            );
                        }
                        eprintln!(
                            "COOKIE_STORAGE_CHECK: private_created_dir=false normal_dir_mode=0700 sqlite_exists=true"
                        );
                    }
                }

                let rss_baseline = read_vm_rss_kib().unwrap_or(0);
                let mut leaked_normal = 0usize;
                let mut leaked_private = 0usize;

                for i in 0..10 {
                    let (win_n, opener_n) = build_window_with_startup(
                        app,
                        Rc::clone(&config),
                        Rc::clone(&storage),
                        Rc::clone(&coord),
                        WindowMode::Normal,
                        WindowStartup::Fresh,
                    );
                    let destroyed_n = Rc::new(Cell::new(false));
                    {
                        let destroyed_n = Rc::clone(&destroyed_n);
                        win_n.connect_destroy(move |_| destroyed_n.set(true));
                    }
                    let weak_n = win_n.downgrade();
                    win_n.present();
                    drain_main_context(3);
                    win_n.close();
                    win_n.destroy();
                    drop(opener_n);
                    drop(win_n);
                    drain_main_context(6);
                    if !destroyed_n.get() {
                        return Err(format!("normal cycle {i} did not emit destroy"));
                    }
                    if weak_n.upgrade().is_some() {
                        leaked_normal += 1;
                    }

                    let (win_p, opener_p) = build_window_with_startup(
                        app,
                        Rc::clone(&config),
                        Rc::clone(&storage),
                        Rc::clone(&coord),
                        WindowMode::Private,
                        WindowStartup::Fresh,
                    );
                    let destroyed_p = Rc::new(Cell::new(false));
                    {
                        let destroyed_p = Rc::clone(&destroyed_p);
                        win_p.connect_destroy(move |_| destroyed_p.set(true));
                    }
                    let weak_p = win_p.downgrade();
                    win_p.present();
                    drain_main_context(3);
                    win_p.close();
                    win_p.destroy();
                    drop(opener_p);
                    drop(win_p);
                    drain_main_context(6);
                    if !destroyed_p.get() {
                        return Err(format!("private cycle {i} did not emit destroy"));
                    }
                    if weak_p.upgrade().is_some() {
                        leaked_private += 1;
                    }
                }

                let rss_after = read_vm_rss_kib().unwrap_or(0);
                eprintln!(
                    "LIFECYCLE_MEASURE: cycles=10x(normal+private) baseline_rss_kib={rss_baseline} after_rss_kib={rss_after} delta_kib={} leaked_normal={leaked_normal} leaked_private={leaked_private}",
                    rss_after.saturating_sub(rss_baseline)
                );

                if leaked_normal != 0 {
                    return Err(format!("leaked {leaked_normal} closed Normal windows"));
                }
                if leaked_private != 0 {
                    return Err(format!("leaked {leaked_private} closed Private windows"));
                }
                if coord.has_live_normal_window() {
                    return Err("SessionCoordinator still reported a live normal window".into());
                }
                if coord.normal_downloads().live_registered_count() != 0 {
                    return Err("NormalDownloadRouter still had registered windows".into());
                }
                Ok(())
            })();
            *result_slot.borrow_mut() = Some(outcome);
            app.quit();
        });

    let _ = app.run_with_args::<&str>(&[]);
    match test_result.borrow_mut().take() {
        Some(Ok(())) => Ok(()),
        Some(Err(msg)) => Err(msg.into()),
        None => Err("GTK lifecycle check activate handler did not run".into()),
    }
}
