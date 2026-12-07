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
        Slash => '/', NumpadAdd => '+', NumpadSubtract => '-',
        _ => return None,
    })
}

/// Bytes to send for a key press, or None if the key produces nothing.
/// `physical` is the key's US-layout character (see [`physical_char`]).
pub fn encode_key(
    key: &Key,
    physical: Option<char>,
    text: Option<&str>,
    mods: ModifiersState,
    mode: TermMode,
) -> Option<Vec<u8>> {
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
    let s = s.replace(['\r', '\n'], " ");
    match kind {
        PowerShell => format!("'{}'", s.replace('\'', "''").replace(['\u{2018}', '\u{2019}'], "''")),
        // cmd has no escape for a quote inside quotes.
        Cmd => format!("\"{}\"", s.replace('"', "'")),
        User | Unix if cfg!(windows) => format!("\"{}\"", s.replace('"', "'")),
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
