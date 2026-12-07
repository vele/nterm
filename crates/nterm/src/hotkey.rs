//! A system-wide key that shows and hides nterm (Windows Terminal's "summon",
//! iTerm2's hotkey window). Windows only: `RegisterHotKey` posts `WM_HOTKEY` to the
//! event loop's thread, where winit's message hook sees it.

/// Modifiers and virtual-key code for "Win+`", "Ctrl+Alt+T", "Ctrl+Shift+F12"...
pub fn parse(spec: &str) -> Option<(u32, u32)> {
    const ALT: u32 = 0x1;
    const CONTROL: u32 = 0x2;
    const SHIFT: u32 = 0x4;
    const WIN: u32 = 0x8;
    let mut mods = 0;
    let mut key = None;
    // "Ctrl++" means the plus key.
    let spec = spec.strip_suffix("++").map_or_else(|| spec.to_string(), |s| format!("{s}+plus"));
    let parts: Vec<&str> = spec.split('+').map(str::trim).collect();
    for (i, part) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        match part.to_ascii_lowercase().as_str() {
            "win" | "super" | "meta" | "cmd" if !last => mods |= WIN,
            "ctrl" | "control" if !last => mods |= CONTROL,
            "alt" if !last => mods |= ALT,
            "shift" if !last => mods |= SHIFT,
            k if last => key = vk(k),
            _ => return None,
        }
    }
    Some((mods, key?)).filter(|&(m, _)| m != 0)
}

fn vk(key: &str) -> Option<u32> {
    let k = match key {
        "`" | "~" | "backtick" | "grave" => 0xC0,
        "space" => 0x20,
        "enter" | "return" => 0x0D,
        "tab" => 0x09,
        "escape" | "esc" => 0x1B,
        "-" => 0xBD,
        "=" | "plus" => 0xBB,
        "," => 0xBC,
        "." => 0xBE,
        "/" => 0xBF,
        ";" => 0xBA,
        "'" => 0xDE,
        "[" => 0xDB,
        "]" => 0xDD,
        "\\" => 0xDC,
        k if k.len() == 1 && k.chars().all(|c| c.is_ascii_alphanumeric()) => k.to_ascii_uppercase().as_bytes()[0] as u32,
        k if k.starts_with('f') => {
            let n: u32 = k[1..].parse().ok().filter(|n| (1..=24).contains(n))?;
            0x6F + n
        }
        _ => return None,
    };
    Some(k)
}

/// Register the key for this thread; false if it's taken or invalid.
#[cfg(windows)]
pub fn register(spec: &str) -> bool {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn RegisterHotKey(hwnd: isize, id: i32, mods: u32, vk: u32) -> i32;
        fn UnregisterHotKey(hwnd: isize, id: i32) -> i32;
    }
    const NOREPEAT: u32 = 0x4000;
    unsafe {
        UnregisterHotKey(0, ID);
    }
    let Some((mods, vk)) = parse(spec) else {
        if !spec.trim().is_empty() {
            log::warn!("global_hotkey: can't read {spec:?}");
        }
        return false;
    };
    let ok = unsafe { RegisterHotKey(0, ID, mods | NOREPEAT, vk) } != 0;
    if ok {
        log::info!("global hotkey {spec} registered");
    } else {
        log::warn!("global hotkey {spec} is taken by another program (Windows Terminal's quake mode uses Win+`)");
    }
    ok
}

#[cfg(not(windows))]
pub fn register(_spec: &str) -> bool {
    false
}

#[cfg(windows)]
pub const ID: i32 = 0x6e74;

/// Whether a raw Win32 `MSG` is our hotkey.
#[cfg(windows)]
pub fn is_hotkey(msg: *const std::ffi::c_void) -> bool {
    #[repr(C)]
    struct Msg {
        hwnd: isize,
        message: u32,
        wparam: usize,
        lparam: isize,
    }
    const WM_HOTKEY: u32 = 0x0312;
    let msg = unsafe { &*(msg as *const Msg) };
    msg.message == WM_HOTKEY && msg.wparam == ID as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_keys() {
        assert_eq!(parse("Win+`"), Some((0x8, 0xC0)));
        assert_eq!(parse("Ctrl+Alt+T"), Some((0x3, 0x54)));
        assert_eq!(parse("ctrl+shift+f12"), Some((0x6, 0x7B)));
        assert_eq!(parse("Ctrl++"), Some((0x2, 0xBB)));
        assert_eq!(parse("T"), None);
        assert_eq!(parse(""), None);
        assert_eq!(parse("Hyper+T"), None);
    }
}
