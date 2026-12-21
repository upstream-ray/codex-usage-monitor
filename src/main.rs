#![windows_subsystem = "windows"]

mod codex_colors;
mod diagnose;
mod localization;
mod mcp_server;
mod models;
mod native_interop;
mod poller;
mod privacy;
mod provider_icons;
mod provider_poll;
mod quota_alerts;
mod quota_refresh;
mod quota_text;
mod quota_tooltip;
mod recovery_events;
mod reset_alerts;
mod retry_after;
mod settings_store;
mod taskbar_widgets;
mod theme;
mod tray_icon;
mod updater;
mod window;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    privacy::initialize(&args);
    let diagnose_enabled = args.iter().any(|arg| arg == "--diagnose");
    if diagnose_enabled {
        match diagnose::init() {
            Ok(path) => {
                diagnose::log(format!("startup args={args:?} log_path={}", path.display()));
                diagnose::log(format!(
                    "version={} install_channel={:?} executable={}",
                    env!("CARGO_PKG_VERSION"),
                    updater::current_install_channel(),
                    std::env::current_exe()
                        .map(|value| value.display().to_string())
                        .unwrap_or_else(|error| format!("unavailable:{error}"))
                ));
            }
            Err(error) => {
                // Logging may not be available yet, but keep startup behavior unchanged.
                let _ = error;
            }
        }
    }

    if let Some(exit_code) = updater::handle_cli_mode(&args) {
        if diagnose_enabled {
            diagnose::log(format!("cli mode exited with code {exit_code}"));
        }
        std::process::exit(exit_code);
    }

    if diagnose_enabled {
        diagnose::log("entering window::run");
    }
    // No window takes text input. Without this, focusing Settings loads the
    // user's input method (often with Direct2D and ~10 threads) for good.
    unsafe {
        let _ = windows::Win32::UI::Input::Ime::ImmDisableIME(u32::MAX);
    }
    window::run();
}
