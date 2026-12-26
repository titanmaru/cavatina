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
mod tab_crash;
mod tls_error;
mod webauthn;
mod window;

use std::cell::RefCell;
use std::rc::Rc;

use browser_core::{Config, Storage, redact_error_for_log};
use gtk4::prelude::*;
use libadwaita as adw;
use tracing_subscriber::EnvFilter;

pub use window::run_gtk_window_lifecycle_check;

const APP_ID: &str = "dev.titanmaru.Cavatina";

/// Entry point for the Cavatina GTK4 desktop browser application.
pub fn run() -> gtk4::glib::ExitCode {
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
        .flags(gtk4::gio::ApplicationFlags::HANDLES_COMMAND_LINE)
        .build();

    app.add_main_option(
        "private",
        gtk4::glib::Char::from(b'p'),
        gtk4::glib::OptionFlags::NONE,
        gtk4::glib::OptionArg::None,
        "Open a new Private (ephemeral) window",
        None,
    );

    {
        let session_coord_for_startup = Rc::clone(&session_coord);
        let config_for_startup = Rc::clone(&config);
        app.connect_startup(move |_| {
            let _ = &session_coord_for_startup;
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

    {
        let config = Rc::clone(&config);
        let storage = Rc::clone(&storage);
        let session_coord = Rc::clone(&session_coord);
        app.connect_activate(move |app| {
            dispatch_launch_request(
                app,
                Rc::clone(&config),
                Rc::clone(&storage),
                Rc::clone(&session_coord),
                LaunchRequest::NormalActivate,
            );
        });
    }

    {
        let config = Rc::clone(&config);
        let storage = Rc::clone(&storage);
        let session_coord = Rc::clone(&session_coord);
        app.connect_command_line(move |app, cmd| {
            let option_private = cmd.options_dict().contains("private");
            let raw_args: Vec<String> = cmd
                .arguments()
                .into_iter()
                .skip(1)
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            let request = parse_launch_request(option_private, &raw_args);
            dispatch_launch_request(
                app,
                Rc::clone(&config),
                Rc::clone(&storage),
                Rc::clone(&session_coord),
                request,
            );
            gtk4::glib::ExitCode::SUCCESS
        });
    }

    app.run()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LaunchRequest {
    NormalActivate,
    NormalOpenUrls(Vec<String>),
    PrivateWindow { urls: Vec<String> },
}

/// Pure launch-intent parser shared by cold starts, remote single-instance activations,
/// desktop actions (`New Private Window`), and external URL invocations.
fn parse_launch_request(option_private: bool, raw_args: &[String]) -> LaunchRequest {
    let mut is_private = option_private;
    let mut urls = Vec::new();
    let mut end_of_options = false;

    for arg in raw_args {
        if !end_of_options {
            if arg == "--" {
                end_of_options = true;
                continue;
            }
            if arg == "--private" || arg == "-p" {
                is_private = true;
                continue;
            }
            if arg.starts_with('-') {
                continue;
            }
        }
        if window::is_allowed_external_open_uri(arg) {
            urls.push(arg.clone());
        }
    }

    if is_private {
        LaunchRequest::PrivateWindow { urls }
    } else if !urls.is_empty() {
        LaunchRequest::NormalOpenUrls(urls)
    } else {
        LaunchRequest::NormalActivate
    }
}

fn dispatch_launch_request(
    app: &adw::Application,
    config: Rc<RefCell<Config>>,
    storage: Rc<Storage>,
    session_coord: Rc<window::SessionCoordinator>,
    request: LaunchRequest,
) {
    match request {
        LaunchRequest::PrivateWindow { urls } => {
            let (win, _) = window::build_private_window(app, config, storage, session_coord, urls);
            win.present();
        }
        LaunchRequest::NormalOpenUrls(urls) => {
            session_coord.ensure_initialized_on_startup();
            if !session_coord.has_live_normal_window() {
                let _ = window::launch_startup_windows(
                    app,
                    Rc::clone(&config),
                    Rc::clone(&storage),
                    Rc::clone(&session_coord),
                );
            }
            for uri in &urls {
                let _ = session_coord.open_url_in_normal_window(uri);
            }
            let _ = session_coord.focus_active_normal_window();
        }
        LaunchRequest::NormalActivate => {
            session_coord.ensure_initialized_on_startup();
            if session_coord.focus_active_normal_window() {
                return;
            }
            let _ = window::launch_startup_windows(app, config, storage, session_coord);
        }
    }
}

fn init_tracing() {
    // Keep third-party crates (btleplug, ureq, tungstenite, webauthn-authenticator-rs) at
    // warn level by default so transport internals or URLs are never emitted unexpectedly.
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new("cavatina=info,browser_core=info,passkey_bridge=info,warn")
    });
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
                let safe_err = redact_error_for_log(&err.to_string(), false);
                tracing::warn!(err = %safe_err, "failed to load config; using defaults");
                Config::default()
            }
        },
        Err(err) => {
            let safe_err = redact_error_for_log(&err.to_string(), false);
            tracing::warn!(err = %safe_err, "failed to resolve default config path; using defaults");
            Config::default()
        }
    }
}

fn open_storage() -> Option<Storage> {
    let disk_storage =
        Config::default_data_dir().and_then(|dir| Storage::open(&dir.join("browser.db")));

    let storage = match disk_storage {
        Ok(storage) => storage,
        Err(err) => {
            let safe_err = redact_error_for_log(&err.to_string(), false);
            tracing::warn!(
                err = %safe_err,
                "failed to open persistent storage; falling back to in-memory database"
            );
            match Storage::open_in_memory() {
                Ok(mem) => mem,
                Err(mem_err) => {
                    let safe_err = redact_error_for_log(&mem_err.to_string(), false);
                    tracing::error!(err = %safe_err, "failed to open in-memory storage");
                    return None;
                }
            }
        }
    };

    if let Err(err) = storage.seed_default_speed_dial_if_empty() {
        let safe_err = redact_error_for_log(&err.to_string(), false);
        tracing::warn!(err = %safe_err, "failed to seed default speed dial entries");
    }

    Some(storage)
}

#[cfg(test)]
mod tests {
    use super::{LaunchRequest, parse_launch_request};

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn private_launch_dispatch_covers_cold_remote_urls_and_subsequent_normal() {
        // Cold launch with --private (via options_dict or raw arg)
        assert_eq!(
            parse_launch_request(true, &[]),
            LaunchRequest::PrivateWindow { urls: vec![] }
        );
        assert_eq!(
            parse_launch_request(false, &args(&["--private"])),
            LaunchRequest::PrivateWindow { urls: vec![] }
        );
        assert_eq!(
            parse_launch_request(false, &args(&["-p"])),
            LaunchRequest::PrivateWindow { urls: vec![] }
        );

        // Cold launch with --private and single or multiple URLs (filtering unsafe schemes)
        assert_eq!(
            parse_launch_request(
                true,
                &args(&[
                    "https://example.com/a",
                    "file:///etc/passwd",
                    "javascript:alert(1)",
                    "http://localhost:8080/b",
                ])
            ),
            LaunchRequest::PrivateWindow {
                urls: vec![
                    "https://example.com/a".to_owned(),
                    "http://localhost:8080/b".to_owned(),
                ]
            }
        );

        // Private launch with only rejected URLs still stays strictly Private
        assert_eq!(
            parse_launch_request(true, &args(&["file:///etc/hosts"])),
            LaunchRequest::PrivateWindow { urls: vec![] }
        );

        // Normal launch with URLs
        assert_eq!(
            parse_launch_request(false, &args(&["https://github.com", "https://docs.rs"])),
            LaunchRequest::NormalOpenUrls(vec![
                "https://github.com".to_owned(),
                "https://docs.rs".to_owned(),
            ])
        );

        // Subsequent bare normal launch never becomes private
        assert_eq!(
            parse_launch_request(false, &[]),
            LaunchRequest::NormalActivate
        );

        // Arguments after `--` are never parsed as flags
        assert_eq!(
            parse_launch_request(false, &args(&["--", "--private"])),
            LaunchRequest::NormalActivate
        );
    }

    #[test]
    fn final_tracing_diagnostic_output_never_leaks_synthetic_sensitive_values()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::Write;
        use std::sync::{Arc, Mutex};

        use browser_core::{
            redact_error_for_log, redact_host_for_log, redact_uri_for_log, refresh_filter_lists,
        };

        #[derive(Clone)]
        struct SharedBuf(Arc<Mutex<Vec<u8>>>);

        struct GuardWriter(Arc<Mutex<Vec<u8>>>);

        impl Write for GuardWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                if let Ok(mut guard) = self.0.lock() {
                    guard.extend_from_slice(buf);
                }
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedBuf {
            type Writer = GuardWriter;

            fn make_writer(&'a self) -> Self::Writer {
                GuardWriter(Arc::clone(&self.0))
            }
        }

        let buf = SharedBuf(Arc::new(Mutex::new(Vec::new())));
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(buf.clone())
            .finish();

        let dummy_dir = std::env::temp_dir().join("cavatina-diag-test-unused");
        let filter_err = refresh_filter_lists(
            &dummy_dir,
            &["http://alice:s3cr3t_filter@lists.example.com/priv.txt?token=flt_999#frag".into()],
        )
        .err()
        .ok_or("expected non-https filter URL error")?;

        tracing::subscriber::with_default(subscriber, || {
            let private_uri = redact_uri_for_log(
                "https://privuser:privpass@secret-bank.example/account,comma_priv?acct=999888#bal",
                true,
            );
            let private_host = redact_host_for_log("secret-bank.example", true);
            let private_err = redact_error_for_log(
                concat!(
                    r#"Websocket(BadUri("wss://u:p@secret-bank.example/ws,priv_comma?tok=priv_tok"))"#,
                    " ipv6=https://[2001:db8:dead::1]:8443/priv_ipv6?k=ipv6_priv_secret",
                    " inline=data:text/html;charset=utf-8;base64,cHJpdl9kYXRhX3NlY3JldA",
                    " FIDO:/112233445566",
                ),
                true,
            );
            let passkey_err = passkey_bridge::PasskeyError::Bluetooth(
                "https://[2001:db8:dead::1]:8443/priv_ipv6,comma_priv data:text/plain;base64,cHJpdl9kYXRhX3NlY3JldA"
                    .to_owned(),
            );
            tracing::warn!(
                category = %passkey_err.log_category(),
                uri = %private_uri,
                rp_id = %private_host,
                err = %private_err,
                "private diagnostic event"
            );

            let normal_uri = redact_uri_for_log(
                "https://normuser:normpass@public.example:8443/secret/path,norm_comma?code=oauth_777#sec",
                false,
            );
            let normal_edge_err = redact_error_for_log(
                concat!(
                    "comma=https://alice:pw@comma.example/doc,norm_comma_tok?k=1 ",
                    "ipv6=https://[2001:db8:cafe::2]:8443/secret/norm_ipv6_path?tok=norm_ipv6_tok ",
                    "data=data:text/html;charset=utf-8;base64,bm9ybV9kYXRhX3NlY3JldA",
                ),
                false,
            );
            let safe_filter_err = redact_error_for_log(&filter_err.to_string(), false);
            tracing::warn!(
                uri = %normal_uri,
                err = %safe_filter_err,
                detail = %normal_edge_err,
                "normal diagnostic event"
            );
        });

        let rendered = {
            let guard = buf
                .0
                .lock()
                .map_err(|_| "captured tracing buffer lock poisoned")?;
            String::from_utf8(guard.clone())?
        };

        for forbidden in [
            "privuser",
            "privpass",
            "secret-bank.example",
            "comma_priv",
            "999888",
            "priv_comma",
            "priv_tok",
            "2001:db8:dead::1",
            "priv_ipv6",
            "ipv6_priv_secret",
            "cHJpdl9kYXRhX3NlY3JldA",
            "112233445566",
            "normuser",
            "normpass",
            "secret/path",
            "norm_comma",
            "oauth_777",
            "norm_comma_tok",
            "norm_ipv6_path",
            "norm_ipv6_tok",
            "bm9ybV9kYXRhX3NlY3JldA",
            "alice",
            "s3cr3t_filter",
            "priv.txt",
            "flt_999",
            "#frag",
        ] {
            assert!(
                !rendered.contains(forbidden),
                "final rendered diagnostic output leaked '{forbidden}':\n{rendered}"
            );
        }

        assert!(rendered.contains("category=bluetooth"));
        assert!(rendered.contains("[private]"));
        assert!(rendered.contains("https://public.example:8443"));
        assert!(rendered.contains("https://comma.example"));
        assert!(rendered.contains("https://[2001:db8:cafe::2]:8443"));
        assert!(rendered.contains("data:[redacted]"));
        assert!(rendered.contains("http://lists.example.com"));
        Ok(())
    }
}
