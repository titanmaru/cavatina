mod adblock_ui;
mod bookmarks_ui;
mod downloads;
mod find_bar;
mod hover_pill;
mod permissions;
mod quick_switcher;
mod webauthn;
mod window;

use std::rc::Rc;

use browser_core::{Config, Storage};
use gtk4::prelude::*;
use libadwaita as adw;
use tracing_subscriber::EnvFilter;

const APP_ID: &str = "dev.titanmaru.Cavatina";

fn main() -> gtk4::glib::ExitCode {
    ensure_stable_gsk_renderer();
    init_tracing();

    let config = Rc::new(load_config());
    if config.disable_dmabuf {
        tracing::info!(
            "config.disable_dmabuf is true; set WEBKIT_DISABLE_DMABUF_RENDERER=1 in the environment before launching if needed"
        );
    }

    let Some(storage) = open_storage() else {
        return gtk4::glib::ExitCode::FAILURE;
    };
    let storage = Rc::new(storage);

    let app = adw::Application::builder().application_id(APP_ID).build();

    app.connect_startup(|_| {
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

    app.connect_activate(move |app| {
        if let Some(existing) = app.active_window() {
            existing.present();
            return;
        }

        let win = window::build_window(
            app,
            Rc::clone(&config),
            Rc::clone(&storage),
            window::WindowMode::Normal,
        );
        win.present();
    });

    app.run()
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
}

/// Defaults GTK4's scene renderer to `ngl` (OpenGL) when `GSK_RENDERER` is unset on Linux.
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
        .env("GSK_RENDERER", "ngl")
        .exec();
    eprintln!("cavatina: failed to re-exec with GSK_RENDERER=ngl: {err}");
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
