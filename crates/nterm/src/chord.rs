//! Key combinations as the status bar shows them for a moment: "Ctrl+Shift+S".

use std::time::{Duration, Instant};

use winit::keyboard::{Key, ModifiersState, NamedKey};

/// How long a combination stays after the last press.
const SHOWN: Duration = Duration::from_secs(4);

/// The name of the combination of `key` with `mods`, or None for what is just typing: a
/// key by itself, or one with Shift that types something. So what you type, a password
/// say, never shows. `physical` is the key's US-layout character, which is what shortcuts
/// go by, and `text` what the key types.
pub fn name(key: &Key, physical: Option<char>, text: Option<&str>, mods: ModifiersState) -> Option<String> {
    let (ctrl, alt, shift, sup) = (mods.control_key(), mods.alt_key(), mods.shift_key(), mods.super_key());
    let named = match key {
        Key::Named(k) => Some(named(*k)?),
        _ => None,
    };
    if !ctrl && !alt && !sup && (!shift || named.is_none_or(|n| n == "Space")) {
        return None;
    }
    // AltGr can arrive as Ctrl+Alt, and types a character with it: only nterm's own
    // Ctrl+Alt+1–9 are a combination even then.
    let types = text.is_some_and(|t| t.chars().any(|c| !c.is_control()));
    if ctrl && alt && named.is_none() && types && !physical.is_some_and(|c| ('1'..='9').contains(&c)) {
        return None;
    }
    let key = match (named, physical, key) {
        (Some(n), ..) => n.to_string(),
        (_, Some(c), _) => c.to_ascii_uppercase().to_string(),
        (_, _, Key::Character(c)) => c.to_uppercase(),
        _ => return None,
    };
    // On a Mac, `cmd_as_ctrl` has Cmd count as Ctrl too.
    let mac = cfg!(target_os = "macos");
    let held = [(sup, if mac { "Cmd+" } else { "Win+" }), (ctrl && !(mac && sup), "Ctrl+"), (alt, if mac { "Option+" } else { "Alt+" }), (shift, "Shift+")];
    Some(held.iter().filter(|(on, _)| *on).map(|(_, n)| *n).chain([key.as_str()]).collect())
}

/// None for modifiers, locks and the like, which aren't a combination yet.
fn named(key: NamedKey) -> Option<&'static str> {
    use NamedKey::*;
    Some(match key {
        Space => "Space",
        Enter => "Enter",
        Tab => "Tab",
        Escape => "Esc",
        Backspace => "Backspace",
        Insert => "Insert",
        Delete => "Delete",
        Home => "Home",
        End => "End",
        PageUp => "PageUp",
        PageDown => "PageDown",
        ArrowUp => "Up",
        ArrowDown => "Down",
        ArrowLeft => "Left",
        ArrowRight => "Right",
        F1 => "F1",
        F2 => "F2",
        F3 => "F3",
        F4 => "F4",
        F5 => "F5",
        F6 => "F6",
        F7 => "F7",
        F8 => "F8",
        F9 => "F9",
        F10 => "F10",
        F11 => "F11",
        F12 => "F12",
        _ => return None,
    })
}

/// The combination pressed last.
#[derive(Debug)]
pub struct Pressed {
    name: String,
    times: u32,
    at: Instant,
}

impl Pressed {
    /// Note another press. `held`: the key repeats because it's held down.
    pub fn note(last: &mut Option<Self>, name: String, held: bool, now: Instant) {
        let times = match last {
            Some(p) if p.name == name && p.left(now).is_some() => p.times + u32::from(!held),
            _ => 1,
        };
        *last = Some(Self { name, times, at: now });
    }

    /// How much longer it shows.
    pub fn left(&self, now: Instant) -> Option<Duration> {
        SHOWN.checked_sub(now.saturating_duration_since(self.at)).filter(|d| !d.is_zero())
    }

    pub fn label(&self, now: Instant) -> Option<String> {
        self.left(now)?;
        Some(if self.times > 1 { format!("{} ×{}", self.name, self.times) } else { self.name.clone() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CTRL: ModifiersState = ModifiersState::CONTROL;
    const SHIFT: ModifiersState = ModifiersState::SHIFT;
    const ALT: ModifiersState = ModifiersState::ALT;

    fn letter(c: &str, physical: char, text: Option<&str>, mods: ModifiersState) -> Option<String> {
        name(&Key::Character(c.into()), Some(physical), text, mods)
    }

    fn key(k: NamedKey, mods: ModifiersState) -> Option<String> {
        name(&Key::Named(k), None, None, mods)
    }

    #[test]
    fn combinations_have_names() {
        assert_eq!(letter("S", 's', None, CTRL | SHIFT).as_deref(), Some("Ctrl+Shift+S"));
        assert_eq!(key(NamedKey::Insert, SHIFT).as_deref(), Some("Shift+Insert"));
        assert_eq!(key(NamedKey::Tab, CTRL | SHIFT).as_deref(), Some("Ctrl+Shift+Tab"));
        assert_eq!(key(NamedKey::Space, CTRL | SHIFT).as_deref(), Some("Ctrl+Shift+Space"));
        assert_eq!(letter("=", '=', None, CTRL).as_deref(), Some("Ctrl+="));
        // Another layout: shortcuts go by the place of the key.
        assert_eq!(letter("с", 's', Some("\u{13}"), CTRL).as_deref(), Some("Ctrl+S"));
        // A key without a place of its own.
        assert_eq!(name(&Key::Character("é".into()), None, None, CTRL).as_deref(), Some("Ctrl+É"));
        #[cfg(not(target_os = "macos"))]
        assert_eq!(key(NamedKey::ArrowLeft, ALT | SHIFT).as_deref(), Some("Alt+Shift+Left"));
    }

    #[test]
    fn typing_never_shows() {
        assert_eq!(letter("s", 's', Some("s"), ModifiersState::empty()), None);
        assert_eq!(letter("S", 's', Some("S"), SHIFT), None);
        assert_eq!(letter("!", '1', Some("!"), SHIFT), None);
        assert_eq!(key(NamedKey::Space, SHIFT), None);
        assert_eq!(key(NamedKey::Enter, ModifiersState::empty()), None);
        // AltGr+E for a euro, should it arrive as Ctrl+Alt.
        assert_eq!(letter("€", 'e', Some("€"), CTRL | ALT), None);
        assert!(letter("1", '1', Some("1"), CTRL | ALT).is_some(), "goes to the first tab");
        // On the way to one.
        for k in [NamedKey::Control, NamedKey::Shift, NamedKey::Alt, NamedKey::CapsLock] {
            assert_eq!(key(k, CTRL | SHIFT), None);
        }
    }

    #[test]
    fn it_shows_for_a_moment_and_counts() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut last = None;
        let mut press = |name: &str, held, ms| {
            Pressed::note(&mut last, name.into(), held, at(ms));
            last.as_ref().and_then(|p| p.label(at(ms)))
        };
        assert_eq!(press("Shift+Insert", false, 0).as_deref(), Some("Shift+Insert"));
        assert_eq!(press("Shift+Insert", false, 1500).as_deref(), Some("Shift+Insert ×2"));
        assert_eq!(press("Shift+Insert", true, 1600).as_deref(), Some("Shift+Insert ×2"), "held");
        assert_eq!(press("Ctrl+C", false, 1700).as_deref(), Some("Ctrl+C"));
        assert_eq!(press("Ctrl+C", false, 6000).as_deref(), Some("Ctrl+C"), "the first is long gone");
        let p = last.unwrap();
        assert_eq!(p.left(at(9500)), Some(Duration::from_millis(500)));
        assert_eq!((p.left(at(10_000)), p.label(at(10_000))), (None, None));
    }
}
