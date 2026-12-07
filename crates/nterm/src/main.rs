// No console window behind the terminal in release builds.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod claude;
mod commands;
mod demo;
mod links;
mod panes;
mod input;
mod search;
mod session;
mod marks;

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
    if let Some(uninstall) = launch.claude_hooks {
        attach_console();
        let config = nterm_config::Config::load().unwrap_or_default();
        let distros: Vec<String> = config.all_profiles().iter().filter_map(app::wsl_distro).collect();
        print!("{}", claude::run_installer(uninstall, &distros));
        return Ok(());
    }
    init_logging();
    nterm_term::setup_env();

    let event_loop = EventLoop::<app::UserEvent>::with_user_event().build()?;
    let mut app = app::App::new(event_loop.create_proxy(), launch);
    event_loop.run_app(&mut app)?;
    Ok(())
}

/// Log to `nterm.log` next to the config (release builds have no console); `RUST_LOG` overrides the level.
fn init_logging() {
    let mut builder = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("nterm=info,wgpu=warn"));
    if let Some(dir) = nterm_config::Config::path().parent() {
        std::fs::create_dir_all(dir).ok();
        if let Ok(file) = std::fs::File::create(dir.join("nterm.log")) {
            builder.target(env_logger::Target::Pipe(Box::new(file)));
        }
    }
    builder.init();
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
