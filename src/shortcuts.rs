//! Global shortcut parsing: "Ctrl+Alt+Q" -> Win32 virtual key + modifiers.

/// Win32 modifier bits (subset of RegisterHotKey `fsModifiers`).
pub const MOD_ALT: u32 = 0x0001;
pub const MOD_CONTROL: u32 = 0x0002;
pub const MOD_SHIFT: u32 = 0x0004;
pub const MOD_WIN: u32 = 0x0008;
pub const MOD_NOREPEAT: u32 = 0x4000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shortcut {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    /// Win32 virtual-key code.
    pub vk: u32,
}

impl Shortcut {
    /// `fsModifiers` for `RegisterHotKey` (without MOD_NOREPEAT).
    pub fn modifiers(&self) -> u32 {
        let mut m = 0;
        if self.alt {
            m |= MOD_ALT;
        }
        if self.ctrl {
            m |= MOD_CONTROL;
        }
        if self.shift {
            m |= MOD_SHIFT;
        }
        if self.win {
            m |= MOD_WIN;
        }
        m
    }
}

/// Parse a shortcut such as `Alt+Q`, `Ctrl+Shift+Q`, `Alt+Space`.
pub fn parse_shortcut(text: &str) -> Result<Shortcut, String> {
    let parts: Vec<&str> = text
        .split('+')
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect();
    if parts.is_empty() {
        return Err("empty shortcut".into());
    }

    let mut sc = Shortcut {
        ctrl: false,
        alt: false,
        shift: false,
        win: false,
        vk: 0,
    };
    let mut key: Option<&str> = None;

    for (i, part) in parts.iter().enumerate() {
        let lower = part.to_ascii_lowercase();
        match lower.as_str() {
            "ctrl" | "control" => sc.ctrl = true,
            "alt" => sc.alt = true,
            "shift" => sc.shift = true,
            "win" | "super" | "meta" => sc.win = true,
            _ => {
                if i + 1 != parts.len() {
                    return Err(format!("unknown modifier `{part}`"));
                }
                key = Some(part);
            }
        }
    }

    let key = key.ok_or_else(|| "no key in shortcut".to_string())?;
    let vk = vk_from_name(key).ok_or_else(|| format!("unknown key `{key}`"))?;
    sc.vk = vk;

    if sc.modifiers() == 0 {
        // A bare key as a global hotkey would swallow the key for every application.
        return Err("shortcut needs Ctrl, Alt, Shift, or Win".into());
    }
    if vk == 0 {
        return Err("invalid key".into());
    }
    Ok(sc)
}

/// Map a key name to its Win32 virtual-key code.
pub fn vk_from_name(name: &str) -> Option<u32> {
    let upper = name.trim().to_ascii_uppercase();
    let bytes = upper.as_bytes();
    if bytes.len() == 1 {
        let c = bytes[0];
        if c.is_ascii_uppercase() || c.is_ascii_digit() {
            return Some(c as u32);
        }
    }
    if let Some(rest) = upper.strip_prefix('F') {
        if let Ok(n) = rest.parse::<u32>() {
            if (1..=24).contains(&n) {
                return Some(0x70 + n - 1);
            }
        }
    }
    let vk = match upper.as_str() {
        "ESC" | "ESCAPE" => 0x1B,
        "SPACE" | "SPACEBAR" => 0x20,
        "ENTER" | "RETURN" => 0x0D,
        "TAB" => 0x09,
        "BACKSPACE" | "BACK" => 0x08,
        "DELETE" | "DEL" => 0x2E,
        "INSERT" | "INS" => 0x2D,
        "HOME" => 0x24,
        "END" => 0x23,
        "PAGEUP" | "PGUP" => 0x21,
        "PAGEDOWN" | "PGDN" => 0x22,
        "UP" | "ARROWUP" => 0x26,
        "DOWN" | "ARROWDOWN" => 0x28,
        "LEFT" | "ARROWLEFT" => 0x25,
        "RIGHT" | "ARROWRIGHT" => 0x27,
        "PLUS" => 0xBB,
        "MINUS" => 0xBD,
        "COMMA" => 0xBC,
        "PERIOD" | "DOT" => 0xBE,
        "SLASH" => 0xBF,
        "SEMICOLON" => 0xBA,
        "QUOTE" => 0xDE,
        "BACKTICK" | "TILDE" => 0xC0,
        "LBRACKET" => 0xDB,
        "RBRACKET" => 0xDD,
        "BACKSLASH" => 0xDC,
        "PRINTSCREEN" | "PRTSC" => 0x2C,
        "PAUSE" => 0x13,
        "CAPSLOCK" => 0x14,
        "NUMPAD0" => 0x60,
        "NUMPAD1" => 0x61,
        "NUMPAD2" => 0x62,
        "NUMPAD3" => 0x63,
        "NUMPAD4" => 0x64,
        "NUMPAD5" => 0x65,
        "NUMPAD6" => 0x66,
        "NUMPAD7" => 0x67,
        "NUMPAD8" => 0x68,
        "NUMPAD9" => 0x69,
        _ => return None,
    };
    Some(vk)
}

/// Human-readable rendering (for conflict messages).
pub fn format_shortcut(sc: &Shortcut) -> String {
    let mut parts = Vec::new();
    if sc.ctrl {
        parts.push("Ctrl");
    }
    if sc.alt {
        parts.push("Alt");
    }
    if sc.shift {
        parts.push("Shift");
    }
    if sc.win {
        parts.push("Win");
    }
    let key = match sc.vk {
        0x20 => "Space".to_string(),
        0x09 => "Tab".to_string(),
        0x0D => "Enter".to_string(),
        0x70..=0x87 => format!("F{}", sc.vk - 0x70 + 1),
        v if (0x41..=0x5A).contains(&v) || (0x30..=0x39).contains(&v) => {
            ((v as u8) as char).to_string()
        }
        v => format!("VK_{v:02X}"),
    };
    parts.push(&key);
    parts.join("+")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_defaults() {
        let a = parse_shortcut("Alt+Q").unwrap();
        assert!(a.alt && !a.ctrl && !a.shift && !a.win);
        assert_eq!(a.vk, b'Q' as u32);
        let b = parse_shortcut("Ctrl+Alt+Q").unwrap();
        assert_eq!(b.modifiers(), MOD_CONTROL | MOD_ALT);
        let c = parse_shortcut("Ctrl+Shift+Q").unwrap();
        assert_eq!(c.modifiers(), MOD_CONTROL | MOD_SHIFT);
    }

    #[test]
    fn case_and_whitespace_tolerant() {
        let a = parse_shortcut(" ctrl + alt + q ").unwrap();
        assert!(a.ctrl && a.alt);
        assert_eq!(a.vk, b'Q' as u32);
    }

    #[test]
    fn function_keys_and_named_keys() {
        assert_eq!(parse_shortcut("Alt+F5").unwrap().vk, 0x74);
        assert_eq!(parse_shortcut("Ctrl+Alt+Space").unwrap().vk, 0x20);
        assert!(parse_shortcut("Alt+").is_err());
        assert!(parse_shortcut("Alt+Bogus").is_err());
        assert!(parse_shortcut("Ctrl+Alt").is_err());
    }

    #[test]
    fn bare_key_rejected() {
        assert!(parse_shortcut("Q").is_err());
    }

    #[test]
    fn formatting_roundtrip() {
        for s in ["Alt+Q", "Alt+Shift+Q", "Ctrl+Alt+Space", "Ctrl+Shift+F12"] {
            let parsed = parse_shortcut(s).unwrap();
            let formatted = format_shortcut(&parsed);
            let reparsed = parse_shortcut(&formatted).unwrap();
            assert_eq!(parsed, reparsed, "{s}");
        }
    }
}
