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
    #[cfg(windows)]
    configure_windows_webview();
    codex_monitor_lib::run()
}

#[cfg(windows)]
fn configure_windows_webview() {
    use std::{env, path::PathBuf};

    // RivaTuner can crash WebView2's graphics startup while the native
    // controller keeps running. Apply the compatibility flag to this process
    // before Tauri launches WebView2.
    let rtss_installed = ["ProgramFiles(x86)", "ProgramFiles"]
        .into_iter()
        .filter_map(env::var_os)
        .filter(|root| !root.is_empty())
        .any(|root| rtss_installed_in(&PathBuf::from(root)));
    if rtss_installed {
        const WEBVIEW_ARGUMENTS: &str = "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS";
        let mut args = env::var_os(WEBVIEW_ARGUMENTS).unwrap_or_default();
        if !args
            .to_string_lossy()
            .split_ascii_whitespace()
            .any(|arg| arg == "--disable-gpu")
        {
            if !args.is_empty() {
                args.push(" ");
            }
            args.push("--disable-gpu");
            env::set_var(WEBVIEW_ARGUMENTS, args);
        }
    }
}

#[cfg(windows)]
fn rtss_installed_in(program_files: &std::path::Path) -> bool {
    program_files
        .join("RivaTuner Statistics Server")
        .join("RTSSHooks64.dll")
        .is_file()
}

#[cfg(all(test, windows))]
#[test]
fn detects_rtss_hook_without_changing_system_paths() {
    use std::fs;

    let root = std::env::temp_dir().join(format!("controller-overlay-{}", uuid::Uuid::new_v4()));
    assert!(!rtss_installed_in(&root));
    let overlay_dir = root.join("RivaTuner Statistics Server");
    fs::create_dir_all(&overlay_dir).unwrap();
    assert!(!rtss_installed_in(&root));
    let hook = overlay_dir.join("RTSSHooks64.dll");
    fs::write(&hook, b"").unwrap();
    assert!(rtss_installed_in(&root));
    fs::remove_file(hook).unwrap();
    fs::remove_dir(overlay_dir).unwrap();
    fs::remove_dir(root).unwrap();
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
