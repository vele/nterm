//! Desktop notifications: Windows toasts (as "nterm", with its icon), `notify-send`
//! on Linux, Notification Center on macOS.

/// Show a notification; `on_click` runs (on some thread) when it's clicked, where the
/// platform reports that (Windows).
pub fn send(title: &str, body: &str, on_click: impl Fn() + Send + 'static) {
    log::info!("notification: {title}: {body}");
    #[cfg(windows)]
    windows::send(title, body, on_click);
    #[cfg(target_os = "macos")]
    {
        let _ = on_click;
        let q = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
        let script = format!("display notification \"{}\" with title \"{}\"", q(body), q(title));
        let _ = std::process::Command::new("osascript").args(["-e", &script]).spawn();
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = on_click;
        let _ = std::process::Command::new("notify-send").args(["-a", "nterm", title, body]).spawn();
    }
}

#[cfg(windows)]
mod windows {
    use std::sync::OnceLock;

    use tauri_winrt_notification::{Duration, Toast};

    const APP_ID: &str = "nterm.terminal";

    /// Toasts from an app that isn't installed need its name and icon registered under
    /// HKCU\Software\Classes\AppUserModelId (once per run is enough).
    fn register() -> bool {
        static DONE: OnceLock<bool> = OnceLock::new();
        *DONE.get_or_init(|| {
            let Some(dir) = nterm_config::Config::path().parent().map(|p| p.to_path_buf()) else { return false };
            let icon = dir.join("nterm-icon.png");
            if !icon.exists() {
                std::fs::create_dir_all(&dir).ok();
                std::fs::write(&icon, include_bytes!("../../../assets/icon/nterm-256.png")).ok();
            }
            let key = format!("Software\\Classes\\AppUserModelId\\{APP_ID}");
            set_string(&key, "DisplayName", "nterm") && set_string(&key, "IconUri", &icon.to_string_lossy())
        })
    }

    fn set_string(key: &str, name: &str, value: &str) -> bool {
        #[link(name = "advapi32")]
        unsafe extern "system" {
            fn RegSetKeyValueW(hkey: isize, subkey: *const u16, name: *const u16, ty: u32, data: *const u16, len: u32) -> i32;
        }
        const HKEY_CURRENT_USER: isize = 0x8000_0001_u32 as i32 as isize;
        const REG_SZ: u32 = 1;
        let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
        let (key, name, value) = (wide(key), wide(name), wide(value));
        let status = unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), REG_SZ, value.as_ptr(), (value.len() * 2) as u32) };
        if status != 0 {
            log::warn!("could not register for notifications: error {status}");
        }
        status == 0
    }

    pub fn send(title: &str, body: &str, on_click: impl Fn() + Send + 'static) {
        let app_id = if register() { APP_ID } else { Toast::POWERSHELL_APP_ID };
        let result = Toast::new(app_id)
            .title(title)
            .text1(body)
            .duration(Duration::Short)
            .on_activated(move |_| {
                on_click();
                Ok(())
            })
            .show();
        if let Err(e) = result {
            log::warn!("notification failed: {e}");
        }
    }
}
