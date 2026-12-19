use std::process::ExitCode;

fn main() -> ExitCode {
    if std::env::var_os("CAVATINA_RUN_GTK_LIFECYCLE").is_none() {
        eprintln!(
            "skipping gtk_lifecycle (set CAVATINA_RUN_GTK_LIFECYCLE=1 with isolated XDG_* dirs)"
        );
        return ExitCode::SUCCESS;
    }

    match shell_gtk::run_gtk_window_lifecycle_check() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("gtk_lifecycle failed: {err}");
            ExitCode::FAILURE
        }
    }
}
