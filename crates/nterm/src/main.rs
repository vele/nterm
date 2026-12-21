// No console window behind the terminal in release builds.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod a32;
mod app;
mod claude;
mod commands;
mod demo;
mod links;
mod pace;
mod panes;
mod input;
mod search;
mod session;
mod marks;
mod quickselect;
mod copymode;
#[cfg_attr(not(windows), allow(dead_code))]
mod hotkey;
mod notify;
mod sidepanel;
mod themebuilder;
mod usage;
mod vault;

use anyhow::Result;
use winit::event_loop::EventLoop;

fn main() -> Result<()> {
    // Running as Claude Code's hook or status line: answer and exit, no window.
    if let Some(mode) = claude::hook_mode() {
        claude::run_hook(mode);
        return Ok(());
    }
    let launch = match app::Launch::from_args(std::env::args().skip(1)) {
        Ok(l) => l,
        Err(msg) => {
            attach_console();
            eprintln!("{msg}");
            std::process::exit(2);
        }
    };
    if let Some(dir) = &launch.render_demo {
        attach_console();
        return demo::run(dir);
    }
    if launch.test_notification {
        attach_console();
        env_logger::Builder::new().filter_level(log::LevelFilter::Info).init();
        notify::send("✓ cargo build --release", "Finished in 1m12s · a test from nterm", || {});
        std::thread::sleep(std::time::Duration::from_secs(1));
        println!("sent a test notification");
        return Ok(());
    }
    if let Some(uninstall) = launch.claude_hooks {
        attach_console();
        let config = nterm_config::Config::load().unwrap_or_default();
        let distros: Vec<String> = config.all_profiles().iter().filter_map(app::wsl_distro).collect();
        print!("{}", claude::run_installer(uninstall, &distros));
        return Ok(());
    }
    init_logging();
    nterm_term::setup_env();

    let mut builder = EventLoop::<app::UserEvent>::with_user_event();
    #[cfg(windows)]
    {
        use winit::platform::windows::EventLoopBuilderExtWindows;
        // The global hotkey arrives as a thread message, which only this hook sees.
        builder.with_msg_hook(|msg| {
            if !hotkey::is_hotkey(msg) {
                return false;
            }
            if let Some(proxy) = app::PROXY.lock().ok().and_then(|p| p.clone()) {
                let _ = proxy.send_event(app::UserEvent::Hotkey);
            }
            true
        });
    }
    let event_loop = builder.build()?;
    if let Ok(mut p) = app::PROXY.lock() {
        *p = Some(event_loop.create_proxy());
    }
    let mut app = app::App::new(event_loop.create_proxy(), launch);
    event_loop.run_app(&mut app)?;
    Ok(())
}

/// Log to `nterm.log` next to the config (release builds have no console); `RUST_LOG` overrides the level.
fn init_logging() {
    let mut builder = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("nterm=info,wgpu=warn"));
    if let Some(dir) = nterm_config::Config::path().parent() {
        std::fs::create_dir_all(dir).ok();
        let log = dir.join("nterm.log");
        // Keep the last run's log: after a crash it's the one that says why.
        let _ = std::fs::rename(&log, dir.join("nterm.prev.log"));
        if let Ok(file) = std::fs::File::create(&log) {
            builder.target(env_logger::Target::Pipe(Box::new(file)));
        }
    }
    builder.init();
    // Release builds have no console, so a panic (say, a background thread's)
    // would otherwise leave no trace.
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let backtrace = std::backtrace::Backtrace::force_capture();
        log::error!("panic in thread {}: {info}\n{backtrace}", thread.name().unwrap_or("unnamed"));
        default(info);
    }));
}

/// Release builds are GUI programs with no console; borrow the parent's for CLI output.
fn attach_console() {
    #[cfg(windows)]
    {
        unsafe extern "system" {
            fn AttachConsole(pid: u32) -> i32;
        }
        const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
        unsafe {
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}
