mod adblock_ui;
mod bookmarks_ui;
mod downloads;
mod find_bar;
mod hover_pill;
mod omnibox_popup;
mod permissions;
mod prefs_ui;
mod quick_switcher;
mod session_restore_page;
mod side_panel;
mod tls_error;
mod webauthn;
mod window;

use std::cell::RefCell;
use std::rc::Rc;

use browser_core::{Config, Storage};
use gtk4::prelude::*;
use libadwaita as adw;
use tracing_subscriber::EnvFilter;

const APP_ID: &str = "dev.titanmaru.Cavatina";

fn main() -> gtk4::glib::ExitCode {
    ensure_stable_gsk_renderer();
    init_tracing();

    let config = Rc::new(RefCell::new(load_config()));
    if config.borrow().disable_dmabuf {
        tracing::info!(
            "config.disable_dmabuf is true; set WEBKIT_DISABLE_DMABUF_RENDERER=1 in the environment before launching if needed"
        );
    }

    let Some(storage) = open_storage() else {
        return gtk4::glib::ExitCode::FAILURE;
    };
    let storage = Rc::new(storage);
    let session_coord = Rc::new(window::SessionCoordinator::new(Rc::clone(&storage)));

    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gtk4::gio::ApplicationFlags::HANDLES_OPEN)
        .build();

    app.add_main_option(
        "private",
        gtk4::glib::Char::from(b'p'),
        gtk4::glib::OptionFlags::NONE,
        gtk4::glib::OptionArg::None,
        "Open a new Private (ephemeral) window",
        None,
    );

    let start_private = Rc::new(RefCell::new(false));
    {
        let start_private = Rc::clone(&start_private);
        app.connect_handle_local_options(move |_, opts| {
            if opts.contains("private") {
                *start_private.borrow_mut() = true;
            }
            std::ops::ControlFlow::Continue(())
        });
    }

    {
        let config_for_startup = Rc::clone(&config);
        let session_coord_for_startup = Rc::clone(&session_coord);
        app.connect_startup(move |_| {
            session_coord_for_startup.initialize_on_startup();
            prefs_ui::apply_color_scheme(&config_for_startup.borrow().color_scheme);

            let provider = gtk4::CssProvider::new();
            provider.load_from_string(include_str!("style.css"));

            if let Some(display) = gtk4::gdk::Display::default() {
                gtk4::style_context_add_provider_for_display(
                    &display,
                    &provider,
                    gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
                );
            } else {
                tracing::warn!("no default GDK display found; skipping CSS provider");
            }
        });
    }

    {
        let session_coord_for_shutdown = Rc::clone(&session_coord);
        app.connect_shutdown(move |_| {
            session_coord_for_shutdown.mark_clean_shutdown();
        });
    }

    let primary_opener: Rc<RefCell<Option<window::WindowUrlOpener>>> = Rc::new(RefCell::new(None));

    {
        let config = Rc::clone(&config);
        let storage = Rc::clone(&storage);
        let session_coord = Rc::clone(&session_coord);
        let start_private = Rc::clone(&start_private);
        let primary_opener = Rc::clone(&primary_opener);
        app.connect_activate(move |app| {
            let wants_private = {
                let mut flag = start_private.borrow_mut();
                let val = *flag;
                *flag = false;
                val
            };

            if wants_private {
                let (win, _) = window::build_window(
                    app,
                    Rc::clone(&config),
                    Rc::clone(&storage),
                    Rc::clone(&session_coord),
                    window::WindowMode::Private,
                );
                win.present();
                return;
            }

            if let Some(existing) = app.active_window() {
                existing.present();
                return;
            }

            let opener = window::launch_startup_windows(
                app,
                Rc::clone(&config),
                Rc::clone(&storage),
                Rc::clone(&session_coord),
            );
            *primary_opener.borrow_mut() = Some(opener);
        });
    }

    {
        let config = Rc::clone(&config);
        let storage = Rc::clone(&storage);
        let session_coord = Rc::clone(&session_coord);
        let primary_opener = Rc::clone(&primary_opener);
        app.connect_open(move |app, files, _hint| {
            let uris: Vec<String> = files
                .iter()
                .map(|file| file.uri().to_string())
                .filter(|uri| window::is_allowed_external_open_uri(uri))
                .collect();

            if primary_opener.borrow().is_none() || app.active_window().is_none() {
                let opener = window::launch_startup_windows(
                    app,
                    Rc::clone(&config),
                    Rc::clone(&storage),
                    Rc::clone(&session_coord),
                );
                *primary_opener.borrow_mut() = Some(opener);
            }

            if let Some(opener) = primary_opener.borrow().as_ref() {
                for uri in &uris {
                    opener.open_tab(uri);
                }
            }
            if let Some(active) = app.active_window() {
                active.present();
            }
        });
    }

    app.run()
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
}

/// Defaults GTK4's scene renderer to `gl` (OpenGL) when `GSK_RENDERER` is unset on Linux.
///
/// GTK 4.22 defaults to `vulkan`, which hits a Mesa ANV + WebKitGTK DMA-BUF texture
/// corruption bug (diagonal black bands/triangles) on Intel Meteor Lake / Arc GPUs.
/// Re-execing once before GTK initializes keeps 100% GPU hardware acceleration via
/// Mesa `iris` OpenGL with zero `unsafe` code, while honoring explicit user overrides.
#[cfg(target_os = "linux")]
fn ensure_stable_gsk_renderer() {
    use std::os::unix::process::CommandExt;

    if std::env::var_os("GSK_RENDERER").is_some() {
        return;
    }

    let Ok(exe) = std::env::current_exe() else {
        return;
    };

    let err = std::process::Command::new(exe)
        .args(std::env::args_os().skip(1))
        .env("GSK_RENDERER", "gl")
        .exec();
    eprintln!("cavatina: failed to re-exec with GSK_RENDERER=gl: {err}");
}

#[cfg(not(target_os = "linux"))]
fn ensure_stable_gsk_renderer() {}

fn load_config() -> Config {
    match Config::default_config_path() {
        Ok(path) => match Config::load_or_default(&path) {
            Ok(config) => config,
            Err(err) => {
                tracing::warn!(%err, path = %path.display(), "failed to load config; using defaults");
                Config::default()
            }
        },
        Err(err) => {
            tracing::warn!(%err, "failed to resolve default config path; using defaults");
            Config::default()
        }
    }
}

fn open_storage() -> Option<Storage> {
    let disk_storage = Config::default_data_dir().and_then(|dir| {
        std::fs::create_dir_all(&dir)?;
        Storage::open(&dir.join("browser.db"))
    });

    let storage = match disk_storage {
        Ok(storage) => storage,
        Err(err) => {
            tracing::warn!(%err, "failed to open persistent storage; falling back to in-memory database");
            match Storage::open_in_memory() {
                Ok(mem) => mem,
                Err(mem_err) => {
                    tracing::error!(%mem_err, "failed to open in-memory storage");
                    return None;
                }
            }
        }
    };

    if let Err(err) = storage.seed_default_speed_dial_if_empty() {
        tracing::warn!(%err, "failed to seed default speed dial entries");
    }

    Some(storage)
}
