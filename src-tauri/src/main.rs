// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    #[cfg(windows)]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--watchdog")) {
        std::process::exit(supervise_windows_app());
    }

    if let Err(err) = fix_path_env::fix() {
        eprintln!("Failed to sync PATH from shell: {err}");
    }
    codex_monitor_lib::run()
}

#[cfg(windows)]
fn supervise_windows_app() -> i32 {
    use std::{process::Command, thread, time::Duration};

    let Ok(executable) = std::env::current_exe() else {
        return 1;
    };
    for delay in [0, 10, 20, 40] {
        thread::sleep(Duration::from_secs(delay));
        if Command::new(&executable)
            .status()
            .is_ok_and(|status| status.success())
        {
            return 0;
        }
    }
    1
}
