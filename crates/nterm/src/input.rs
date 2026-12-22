//! Keyboard and mouse input to terminal byte sequences (xterm conventions).

use alacritty_terminal::term::TermMode;
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};

/// xterm modifier parameter: 1 + shift + 2·alt + 4·ctrl.
fn modifier_param(mods: ModifiersState) -> u8 {
    1 + mods.shift_key() as u8 + 2 * mods.alt_key() as u8 + 4 * mods.control_key() as u8
}

fn ctrl_byte(c: char) -> Option<u8> {
    Some(match c.to_ascii_lowercase() {
        c @ 'a'..='z' => c as u8 & 0x1f,
        '@' | ' ' | '2' => 0x00,
        '[' | '3' => 0x1b,
        '\\' | '4' => 0x1c,
        ']' | '5' => 0x1d,
        '^' | '6' => 0x1e,
        '_' | '-' | '7' => 0x1f,
        '?' | '8' => 0x7f,
        _ => return None,
    })
}

/// The US-layout character at a physical key position. Shortcuts and Ctrl combinations use
/// this so they work the same on any keyboard layout (Cyrillic, Greek, AZERTY, ...).
pub fn physical_char(key: PhysicalKey) -> Option<char> {
    let PhysicalKey::Code(code) = key else { return None };
    use KeyCode::*;
    Some(match code {
        KeyA => 'a', KeyB => 'b', KeyC => 'c', KeyD => 'd', KeyE => 'e', KeyF => 'f', KeyG => 'g',
        KeyH => 'h', KeyI => 'i', KeyJ => 'j', KeyK => 'k', KeyL => 'l', KeyM => 'm', KeyN => 'n',
        KeyO => 'o', KeyP => 'p', KeyQ => 'q', KeyR => 'r', KeyS => 's', KeyT => 't', KeyU => 'u',
        KeyV => 'v', KeyW => 'w', KeyX => 'x', KeyY => 'y', KeyZ => 'z',
        Digit0 => '0', Digit1 => '1', Digit2 => '2', Digit3 => '3', Digit4 => '4',
        Digit5 => '5', Digit6 => '6', Digit7 => '7', Digit8 => '8', Digit9 => '9',
        Minus => '-', Equal => '=', BracketLeft => '[', BracketRight => ']', Backslash => '\\',
        Slash => '/', NumpadAdd => '+', NumpadSubtract => '-', Comma => ',', Period => '.', Semicolon => ';',
        _ => return None,
    })
}

/// Press, auto-repeat or release (the kitty keyboard protocol reports all three).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    Press,
    Repeat,
    Release,
}

/// Bytes to send for a key press, or None if the key produces nothing.
/// `physical` is the key's US-layout character (see [`physical_char`]).
#[cfg(test)]
pub fn encode_key(
    key: &Key,
    physical: Option<char>,
    text: Option<&str>,
    mods: ModifiersState,
    mode: TermMode,
) -> Option<Vec<u8>> {
    encode_key_event(key, physical, text, mods, mode, KeyKind::Press)
}

/// [`encode_key`], for any kind of key event: programs that turned on the kitty
/// keyboard protocol get its encoding (Shift+Enter, Ctrl+I vs Tab, releases...).
pub fn encode_key_event(
    key: &Key,
    physical: Option<char>,
    text: Option<&str>,
    mods: ModifiersState,
    mode: TermMode,
    kind: KeyKind,
) -> Option<Vec<u8>> {
    if mode.intersects(TermMode::KITTY_KEYBOARD_PROTOCOL) {
        return kitty(key, physical, text, mods, mode, kind);
    }
    if kind == KeyKind::Release {
        return None;
    }
    let ctrl = mods.control_key();
    let alt = mods.alt_key();
    let shift = mods.shift_key();
    let m = modifier_param(mods);
    let app_cursor = mode.contains(TermMode::APP_CURSOR);

    // CSI sequences for cursor-style keys: ESC [ X, or ESC O X in app mode, or ESC [ 1 ; m X with modifiers.
    let cursor = |c: char| -> Vec<u8> {
        if m > 1 {
            format!("\x1b[1;{m}{c}").into_bytes()
        } else if app_cursor {
            format!("\x1bO{c}").into_bytes()
        } else {
            format!("\x1b[{c}").into_bytes()
        }
    };
    let tilde = |n: u8| -> Vec<u8> {
        if m > 1 { format!("\x1b[{n};{m}~").into_bytes() } else { format!("\x1b[{n}~").into_bytes() }
    };
    let ss3 = |c: char| -> Vec<u8> {
        if m > 1 { format!("\x1b[1;{m}{c}").into_bytes() } else { format!("\x1bO{c}").into_bytes() }
    };
    let esc_prefix = |mut v: Vec<u8>| -> Vec<u8> {
        if alt {
            v.insert(0, 0x1b);
        }
        v
    };

    if let Key::Named(named) = key {
        let bytes = match named {
            NamedKey::Enter => esc_prefix(vec![b'\r']),
            NamedKey::Backspace => esc_prefix(vec![if ctrl { 0x08 } else { 0x7f }]),
            NamedKey::Tab => {
                if shift { b"\x1b[Z".to_vec() } else { esc_prefix(vec![b'\t']) }
            }
            NamedKey::Escape => esc_prefix(vec![0x1b]),
            NamedKey::Space => {
                if ctrl { esc_prefix(vec![0]) } else { esc_prefix(vec![b' ']) }
            }
            NamedKey::ArrowUp => cursor('A'),
            NamedKey::ArrowDown => cursor('B'),
            NamedKey::ArrowRight => cursor('C'),
            NamedKey::ArrowLeft => cursor('D'),
            NamedKey::Home => cursor('H'),
            NamedKey::End => cursor('F'),
            NamedKey::Insert => tilde(2),
            NamedKey::Delete => tilde(3),
            NamedKey::PageUp => tilde(5),
            NamedKey::PageDown => tilde(6),
            NamedKey::F1 => ss3('P'),
            NamedKey::F2 => ss3('Q'),
            NamedKey::F3 => ss3('R'),
            NamedKey::F4 => ss3('S'),
            NamedKey::F5 => tilde(15),
            NamedKey::F6 => tilde(17),
            NamedKey::F7 => tilde(18),
            NamedKey::F8 => tilde(19),
            NamedKey::F9 => tilde(20),
            NamedKey::F10 => tilde(21),
            NamedKey::F11 => tilde(23),
            NamedKey::F12 => tilde(24),
            _ => return text.filter(|t| !t.is_empty()).map(|t| esc_prefix(t.as_bytes().to_vec())),
        };
        return Some(bytes);
    }

    // AltGr arrives as Ctrl+Alt on Windows; trust the text it produced.
    let altgr = ctrl && alt && text.is_some_and(|t| t.chars().any(|c| !c.is_control()));

    if ctrl && !altgr {
        let logical = match key {
            Key::Character(s) => {
                let mut chars = s.chars();
                match (chars.next(), chars.next()) {
                    (Some(c), None) => Some(c),
                    _ => None,
                }
            }
            _ => None,
        };
        // Prefer the layout's character (Ctrl+] on layouts where ] moved), fall back to
        // the key position so Ctrl+C is ^C on a Cyrillic layout too.
        if let Some(b) = logical.and_then(ctrl_byte).or_else(|| physical.and_then(ctrl_byte)) {
            return Some(esc_prefix(vec![b]));
        }
    }

    let text = text.filter(|t| !t.is_empty())?;
    if altgr {
        return Some(text.as_bytes().to_vec());
    }
    Some(esc_prefix(text.as_bytes().to_vec()))
}

/// The kitty keyboard protocol (https://sw.kovidgoyal.net/kitty/keyboard-protocol/):
/// keys as `CSI code ; modifiers [: event] [; text] u`, with the legacy forms kept
/// where the enabled flags say so.
fn kitty(key: &Key, physical: Option<char>, text: Option<&str>, mods: ModifiersState, mode: TermMode, kind: KeyKind) -> Option<Vec<u8>> {
    let all = mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC);
    let events = mode.contains(TermMode::REPORT_EVENT_TYPES);
    if kind == KeyKind::Release && !events {
        return None;
    }
    let (ctrl, alt, shift, sup) = (mods.control_key(), mods.alt_key(), mods.shift_key(), mods.super_key());
    let m = 1 + shift as u32 + 2 * alt as u32 + 4 * ctrl as u32 + 8 * sup as u32;
    let ev = match kind {
        KeyKind::Press => 1,
        KeyKind::Repeat => 2,
        KeyKind::Release => 3,
    };
    // "mods[:event]", empty when both are defaults.
    let params = |force: bool| -> String {
        if events && ev != 1 {
            format!("{m}:{ev}")
        } else if m > 1 || force {
            m.to_string()
        } else {
            String::new()
        }
    };
    let csi_u = |code: u32, extra: &str| -> Vec<u8> {
        let p = params(!extra.is_empty());
        let mut s = format!("\x1b[{code}");
        if !p.is_empty() || !extra.is_empty() {
            s.push(';');
            s.push_str(&p);
        }
        s.push_str(extra);
        s.push('u');
        s.into_bytes()
    };
    enum F {
        U(u32),
        Tilde(u32),
        Letter(char),
    }
    let functional = match key {
        Key::Named(n) => match n {
            NamedKey::Escape => Some(F::U(27)),
            NamedKey::Enter => Some(F::U(13)),
            NamedKey::Tab => Some(F::U(9)),
            NamedKey::Backspace => Some(F::U(127)),
            NamedKey::Insert => Some(F::Tilde(2)),
            NamedKey::Delete => Some(F::Tilde(3)),
            NamedKey::PageUp => Some(F::Tilde(5)),
            NamedKey::PageDown => Some(F::Tilde(6)),
            NamedKey::ArrowUp => Some(F::Letter('A')),
            NamedKey::ArrowDown => Some(F::Letter('B')),
            NamedKey::ArrowRight => Some(F::Letter('C')),
            NamedKey::ArrowLeft => Some(F::Letter('D')),
            NamedKey::Home => Some(F::Letter('H')),
            NamedKey::End => Some(F::Letter('F')),
            NamedKey::F1 => Some(F::Letter('P')),
            NamedKey::F2 => Some(F::Letter('Q')),
            NamedKey::F3 => Some(F::Tilde(13)),
            NamedKey::F4 => Some(F::Letter('S')),
            NamedKey::F5 => Some(F::Tilde(15)),
            NamedKey::F6 => Some(F::Tilde(17)),
            NamedKey::F7 => Some(F::Tilde(18)),
            NamedKey::F8 => Some(F::Tilde(19)),
            NamedKey::F9 => Some(F::Tilde(20)),
            NamedKey::F10 => Some(F::Tilde(21)),
            NamedKey::F11 => Some(F::Tilde(23)),
            NamedKey::F12 => Some(F::Tilde(24)),
            NamedKey::Space => None,
            // Modifier keys alone, and the rest, aren't reported.
            _ => return None,
        },
        _ => None,
    };
    match functional {
        Some(F::U(code)) => {
            // Enter, Tab and Backspace stay legacy without modifiers (unless all keys
            // are escape codes); Escape is always CSI 27 u.
            if code != 27 && !all && m == 1 {
                return match kind {
                    KeyKind::Release => None,
                    _ => Some(match code {
                        13 => vec![b'\r'],
                        9 => vec![b'\t'],
                        _ => vec![0x7f],
                    }),
                };
            }
            if code != 27 && !all && kind == KeyKind::Release {
                return None;
            }
            Some(csi_u(code, ""))
        }
        Some(F::Tilde(n)) => {
            let p = params(false);
            Some(if p.is_empty() { format!("\x1b[{n}~") } else { format!("\x1b[{n};{p}~") }.into_bytes())
        }
        Some(F::Letter(c)) => {
            let p = params(false);
            Some(if p.is_empty() {
                if (mode.contains(TermMode::APP_CURSOR) && "ABCDHF".contains(c)) || "PQS".contains(c) { format!("\x1bO{c}") } else { format!("\x1b[{c}") }
            } else {
                format!("\x1b[1;{p}{c}")
            }
            .into_bytes())
        }
        None => {
            // A text key: its code is the unshifted character.
            let base = match key {
                Key::Character(s) => s.chars().next(),
                Key::Named(NamedKey::Space) => Some(' '),
                _ => None,
            }?;
            let code = if shift && !base.is_alphabetic() { physical.unwrap_or(base) } else { base.to_lowercase().next().unwrap_or(base) };
            let printable: Option<&str> = text.filter(|t| !t.is_empty() && t.chars().all(|c| !c.is_control()));
            // AltGr (Ctrl+Alt on Windows) typing a character is just text.
            let altgr = ctrl && alt && printable.is_some_and(|t| !t.chars().all(|c| c.to_lowercase().eq(code.to_lowercase())));
            let plain = !ctrl && !alt && !sup || altgr;
            if !all && plain {
                return match kind {
                    KeyKind::Release => Some(csi_u(code as u32, "")),
                    _ => printable.map(|t| t.as_bytes().to_vec()),
                };
            }
            let extra = match printable {
                Some(t) if all && mode.contains(TermMode::REPORT_ASSOCIATED_TEXT) && kind != KeyKind::Release => {
                    format!(";{}", t.chars().map(|c| (c as u32).to_string()).collect::<Vec<_>>().join(":"))
                }
                _ => String::new(),
            };
            Some(csi_u(code as u32, &extra))
        }
    }
}

/// Text for pasting, wrapped for bracketed paste when the program asked for it.
pub fn paste_bytes(text: &str, mode: TermMode) -> Vec<u8> {
    if mode.contains(TermMode::BRACKETED_PASTE) {
        // Strip ESC so pasted text can't end the bracket early.
        let clean = text.replace('\x1b', "");
        let mut out = b"\x1b[200~".to_vec();
        out.extend_from_slice(clean.as_bytes());
        out.extend_from_slice(b"\x1b[201~");
        out
    } else {
        text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left = 0,
    Middle = 1,
    Right = 2,
    WheelUp = 64,
    WheelDown = 65,
}

/// SGR (1006) or legacy mouse report. `col`/`line` are 0-based.
pub fn mouse_report(
    button: MouseButton,
    pressed: bool,
    motion: bool,
    col: usize,
    line: usize,
    mods: ModifiersState,
    mode: TermMode,
) -> Option<Vec<u8>> {
    let mut code = button as u8;
    if motion {
        code += 32;
    }
    if mods.shift_key() {
        code += 4;
    }
    if mods.alt_key() {
        code += 8;
    }
    if mods.control_key() {
        code += 16;
    }
    if mode.contains(TermMode::SGR_MOUSE) {
        let end = if pressed { 'M' } else { 'm' };
        return Some(format!("\x1b[<{code};{};{}{end}", col + 1, line + 1).into_bytes());
    }
    // Legacy X10 encoding can't say which button was released, and caps at 223 cells.
    let code = if pressed { code } else { 3 + (code & !3) };
    if col > 222 || line > 222 {
        return None;
    }
    Some(vec![0x1b, b'[', b'M', 32 + code, 33 + col as u8, 33 + line as u8])
}

/// How a file dropped on the window is typed into a shell of this kind: in the
/// shell's own path syntax (WSL sees C:\x as /mnt/c/x), quoted if it needs it.
pub fn dropped_path(kind: nterm_config::ProfileKind, path: &str) -> String {
    use nterm_config::ProfileKind::*;
    match kind {
        Wsl => posix_quote(&wsl_path(path)),
        GitBash => posix_quote(&drive_path(path, "/")),
        PowerShell => {
            if path.chars().any(|c| c.is_whitespace() || "'\"`$&(){}[];,@#|<>".contains(c)) {
                format!("'{}'", path.replace('\'', "''"))
            } else {
                path.to_string()
            }
        }
        Cmd => win_quote(path),
        User | Unix if cfg!(windows) => win_quote(path),
        User | Unix => posix_quote(path),
    }
}

/// C:\a\b as WSL sees it (/mnt/c/a/b); \\wsl$\Distro\x and \\wsl.localhost\Distro\x become /x.
fn wsl_path(path: &str) -> String {
    let lower = path.to_ascii_lowercase();
    for prefix in ["\\\\wsl.localhost\\", "\\\\wsl$\\"] {
        if lower.starts_with(prefix) {
            let rest = &path[prefix.len()..];
            let inside = rest.find('\\').map_or("", |i| &rest[i..]);
            return if inside.is_empty() { "/".into() } else { inside.replace('\\', "/") };
        }
    }
    drive_path(path, "/mnt/")
}

/// C:\a\b as `{root}c/a/b`; anything else just gets forward slashes.
fn drive_path(path: &str, root: &str) -> String {
    let b = path.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        let rest = path[2..].replace('\\', "/");
        let rest = rest.trim_start_matches('/');
        format!("{root}{}/{rest}", (b[0] as char).to_ascii_lowercase()).trim_end_matches('/').to_string()
    } else {
        path.replace('\\', "/")
    }
}

/// An argument (a prompt, say) quoted for a shell of this kind.
pub fn shell_quote(kind: nterm_config::ProfileKind, s: &str) -> String {
    use nterm_config::ProfileKind::*;
    // This is typed: a line break would run it, a tab complete it.
    let s = s.replace(char::is_control, " ");
    // Windows programs split their arguments themselves, and take a \ before the
    // closing quote for an escape.
    let ending = |s: &str| "\\".repeat(s.len() - s.trim_end_matches('\\').len());
    // cmd has no escape for a quote inside quotes.
    let double = |s: &str| format!("\"{}{}\"", s.replace('"', "'"), ending(s));
    // It expands %NAME% there, too. Outside of them ^ breaks up the name.
    let percent = |s: &str| s.split('%').map(double).collect::<Vec<_>>().join("^%");
    match kind {
        // PowerShell also ends a string at any typographic single quote. Windows
        // PowerShell passes double quotes on unescaped, which ends the argument.
        PowerShell => {
            let ending = if s.contains(' ') { ending(&s) } else { String::new() };
            format!("'{}{ending}'", s.replace(['\'', '"', '\u{2018}', '\u{2019}', '\u{201a}', '\u{201b}'], "''"))
        }
        Cmd => percent(&s),
        User | Unix if cfg!(windows) => double(&s),
        Wsl | GitBash | User | Unix => format!("'{}'", s.replace('\'', "'\\''")),
    }
}

fn posix_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "_./-+:@%,=".contains(c)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn win_quote(s: &str) -> String {
    if s.chars().any(|c| c.is_whitespace() || "&()[]{}^=;!'+,`~%".contains(c)) { format!("\"{s}\"") } else { s.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ch(s: &str) -> Key {
        Key::Character(s.into())
    }

    #[test]
    fn plain_text() {
        let out = encode_key(&ch("a"), None, Some("a"), ModifiersState::empty(), TermMode::empty());
        assert_eq!(out.as_deref(), Some(&b"a"[..]));
    }

    #[test]
    fn ctrl_c() {
        let out = encode_key(&ch("c"), None, None, ModifiersState::CONTROL, TermMode::empty());
        assert_eq!(out, Some(vec![3]));
    }

    #[test]
    fn ctrl_c_on_cyrillic_layout() {
        let out = encode_key(&ch("с"), Some('c'), None, ModifiersState::CONTROL, TermMode::empty());
        assert_eq!(out, Some(vec![3]));
    }

    #[test]
    fn alt_prefixes_escape() {
        let out = encode_key(&ch("b"), None, Some("b"), ModifiersState::ALT, TermMode::empty());
        assert_eq!(out, Some(b"\x1bb".to_vec()));
    }

    #[test]
    fn altgr_passes_text() {
        let mods = ModifiersState::CONTROL | ModifiersState::ALT;
        let out = encode_key(&ch("q"), None, Some("@"), mods, TermMode::empty());
        assert_eq!(out, Some(b"@".to_vec()));
    }

    #[test]
    fn arrows_respect_app_cursor_and_mods() {
        let up = Key::Named(NamedKey::ArrowUp);
        assert_eq!(encode_key(&up, None, None, ModifiersState::empty(), TermMode::empty()), Some(b"\x1b[A".to_vec()));
        assert_eq!(encode_key(&up, None, None, ModifiersState::empty(), TermMode::APP_CURSOR), Some(b"\x1bOA".to_vec()));
        assert_eq!(encode_key(&up, None, None, ModifiersState::CONTROL, TermMode::empty()), Some(b"\x1b[1;5A".to_vec()));
    }

    #[test]
    fn shift_tab_and_delete() {
        let tab = Key::Named(NamedKey::Tab);
        assert_eq!(encode_key(&tab, None, None, ModifiersState::SHIFT, TermMode::empty()), Some(b"\x1b[Z".to_vec()));
        let del = Key::Named(NamedKey::Delete);
        assert_eq!(encode_key(&del, None, None, ModifiersState::empty(), TermMode::empty()), Some(b"\x1b[3~".to_vec()));
    }

    #[test]
    fn kitty_keyboard() {
        let k = TermMode::DISAMBIGUATE_ESC_CODES;
        let enter = Key::Named(NamedKey::Enter);
        let ev = |key: &Key, text: Option<&str>, mods, mode, kind| encode_key_event(key, None, text, mods, mode, kind);
        // Shift+Enter is distinguishable (Claude Code's newline); plain Enter isn't changed.
        assert_eq!(ev(&enter, None, ModifiersState::SHIFT, k, KeyKind::Press), Some(b"\x1b[13;2u".to_vec()));
        assert_eq!(ev(&enter, None, ModifiersState::empty(), k, KeyKind::Press), Some(b"\r".to_vec()));
        assert_eq!(ev(&Key::Named(NamedKey::Escape), None, ModifiersState::empty(), k, KeyKind::Press), Some(b"\x1b[27u".to_vec()));
        assert_eq!(ev(&ch("i"), Some("i"), ModifiersState::CONTROL, k, KeyKind::Press), Some(b"\x1b[105;5u".to_vec()));
        assert_eq!(ev(&ch("A"), Some("A"), ModifiersState::SHIFT, k, KeyKind::Press), Some(b"A".to_vec()));
        assert_eq!(ev(&ch("a"), Some("a"), ModifiersState::empty(), k, KeyKind::Release), None);
        assert_eq!(ev(&Key::Named(NamedKey::ArrowUp), None, ModifiersState::CONTROL, k, KeyKind::Press), Some(b"\x1b[1;5A".to_vec()));
        // Event types and every key as an escape code.
        let full = TermMode::DISAMBIGUATE_ESC_CODES | TermMode::REPORT_EVENT_TYPES | TermMode::REPORT_ALL_KEYS_AS_ESC | TermMode::REPORT_ASSOCIATED_TEXT;
        assert_eq!(ev(&ch("a"), Some("a"), ModifiersState::empty(), full, KeyKind::Press), Some(b"\x1b[97;1;97u".to_vec()));
        assert_eq!(ev(&ch("a"), None, ModifiersState::empty(), full, KeyKind::Release), Some(b"\x1b[97;1:3u".to_vec()));
        assert_eq!(ev(&enter, None, ModifiersState::empty(), full, KeyKind::Repeat), Some(b"\x1b[13;1:2u".to_vec()));
        // A modifier alone is nothing typed.
        for key in [NamedKey::Shift, NamedKey::Control, NamedKey::Alt, NamedKey::AltGraph, NamedKey::Super, NamedKey::CapsLock] {
            for mode in [TermMode::empty(), k, full] {
                assert_eq!(ev(&Key::Named(key), None, ModifiersState::empty(), mode, KeyKind::Press), None);
            }
        }
        // Shifted symbols report the unshifted key.
        assert_eq!(encode_key_event(&ch("!"), Some('1'), Some("!"), ModifiersState::SHIFT | ModifiersState::CONTROL, k, KeyKind::Press), Some(b"\x1b[49;6u".to_vec()));
    }

    #[test]
    fn kitty_mode_is_negotiated() {
        use alacritty_terminal::event::{Event, EventListener};
        use alacritty_terminal::term::{Config, Term, test::TermSize};
        use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};
        use std::sync::{Arc, Mutex};
        #[derive(Clone)]
        struct Replies(Arc<Mutex<Vec<String>>>);
        impl EventListener for Replies {
            fn send_event(&self, e: Event) {
                if let Event::PtyWrite(s) = e {
                    self.0.lock().unwrap().push(s);
                }
            }
        }
        let replies = Replies(Arc::new(Mutex::new(Vec::new())));
        let mut term = Term::new(Config { kitty_keyboard: true, ..Default::default() }, &TermSize::new(20, 5), replies.clone());
        // What Claude Code and neovim do: ask, then push "disambiguate".
        Processor::<StdSyncHandler>::new().advance(&mut term, b"\x1b[?u\x1b[>1u");
        assert_eq!(replies.0.lock().unwrap().as_slice(), ["\x1b[?0u"]);
        let mode = *term.mode();
        let enter = Key::Named(NamedKey::Enter);
        assert_eq!(encode_key_event(&enter, None, None, ModifiersState::SHIFT, mode, KeyKind::Press), Some(b"\x1b[13;2u".to_vec()));
        // Popping it goes back to legacy keys.
        Processor::<StdSyncHandler>::new().advance(&mut term, b"\x1b[<u");
        assert_eq!(encode_key_event(&enter, None, None, ModifiersState::SHIFT, *term.mode(), KeyKind::Press), Some(b"\r".to_vec()));
    }

    #[test]
    fn bracketed_paste() {
        assert_eq!(paste_bytes("a\nb", TermMode::empty()), b"a\rb".to_vec());
        assert_eq!(paste_bytes("x\x1by", TermMode::BRACKETED_PASTE), b"\x1b[200~xy\x1b[201~".to_vec());
    }

    #[test]
    fn sgr_mouse() {
        let out = mouse_report(MouseButton::Left, false, false, 4, 9, ModifiersState::empty(), TermMode::SGR_MOUSE);
        assert_eq!(out, Some(b"\x1b[<0;5;10m".to_vec()));
    }
    #[test]
    fn quoting_prompts() {
        use nterm_config::ProfileKind::*;
        assert_eq!(shell_quote(Wsl, "don't break $HOME"), r"'don'\''t break $HOME'");
        assert_eq!(shell_quote(PowerShell, "it's $x"), "'it''s $x'");
        assert_eq!(shell_quote(Cmd, r#"say "hi""#), r#""say 'hi'""#);
        assert_eq!(shell_quote(Wsl, "two\nlines"), "'two lines'");
        assert_eq!(shell_quote(Wsl, "a\tb\x1b[A\u{3}"), "'a b [A '", "nothing that acts when typed");
        assert_eq!(shell_quote(PowerShell, "\u{201a}a\u{201b} \"b\""), "'''a'' ''b'''");
        assert_eq!(shell_quote(PowerShell, r"C:\my dir\"), r"'C:\my dir\\'");
        assert_eq!(shell_quote(Cmd, r"C:\dir\"), r#""C:\dir\\""#);
        assert_eq!(shell_quote(Cmd, "fix the %OS% path"), r#""fix the "^%"OS"^%" path""#);
        assert_eq!(shell_quote(Cmd, r"C:\%OS%"), r#""C:\\"^%"OS"^%"""#);
    }

    #[test]
    fn dropped_paths() {
        use nterm_config::ProfileKind::*;
        assert_eq!(dropped_path(Wsl, r"C:\Users\me\notes.txt"), "/mnt/c/Users/me/notes.txt");
        assert_eq!(dropped_path(Wsl, r"D:\My Files\it's.png"), r"'/mnt/d/My Files/it'\''s.png'");
        assert_eq!(dropped_path(Wsl, r"\\wsl.localhost\Ubuntu\home\me\x.rs"), "/home/me/x.rs");
        assert_eq!(dropped_path(Wsl, r"\\wsl$\Ubuntu\home"), "/home");
        assert_eq!(dropped_path(Wsl, r"C:\"), "/mnt/c");
        assert_eq!(dropped_path(GitBash, r"C:\src\a.txt"), "/c/src/a.txt");
        assert_eq!(dropped_path(PowerShell, r"C:\src\a.txt"), r"C:\src\a.txt");
        assert_eq!(dropped_path(PowerShell, r"C:\My Files\it's"), r"'C:\My Files\it''s'");
        assert_eq!(dropped_path(Cmd, r"C:\My Files\a"), r#""C:\My Files\a""#);
        if !cfg!(windows) {
            assert_eq!(dropped_path(Unix, "/home/me/a b"), "'/home/me/a b'");
        }
    }
}
