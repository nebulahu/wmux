use crate::config::{KeyStroke as ConfigKeyStroke, Modifiers as ConfigModifiers};
use gpui::Keystroke as GpuiKeystroke;

pub fn to_config_keystroke(ks: &GpuiKeystroke) -> ConfigKeyStroke {
    let mut mods = ConfigModifiers::NONE;
    if ks.modifiers.control {
        mods |= ConfigModifiers::CTRL;
    }
    if ks.modifiers.shift {
        mods |= ConfigModifiers::SHIFT;
    }
    if ks.modifiers.alt {
        mods |= ConfigModifiers::ALT;
    }
    if ks.modifiers.platform {
        mods |= ConfigModifiers::META;
    }

    let key = match ks.key.as_str() {
        "left" | "arrowleft" => "left",
        "right" | "arrowright" => "right",
        "up" | "arrowup" => "up",
        "down" | "arrowdown" => "down",
        other => other,
    };

    // Normalize shifted symbols for tmux chords like `%`, `"`, and `?`
    if let Some(ch) = ks.key_char.as_deref()
        && matches!(ch, "%" | "\"" | "?")
    {
        return ConfigKeyStroke::new(ch, mods);
    }

    ConfigKeyStroke::new(key, mods)
}

/// Encodes a GPUI keystroke into VT/ANSI bytes suitable for writing to Windows ConPTY.
pub fn encode_keystroke_to_pty(ks: &GpuiKeystroke) -> Option<Vec<u8>> {
    let ctrl = ks.modifiers.control;
    let alt = ks.modifiers.alt;
    let shift = ks.modifiers.shift;

    // Never swallow Windows system Alt+F4 so DefWindowProcW closes the window cleanly.
    if alt && !ctrl && !shift && ks.key.eq_ignore_ascii_case("f4") {
        return None;
    }

    // Named special keys first.
    let seq: Option<&[u8]> = match ks.key.as_str() {
        "enter" if alt && !ctrl => Some(b"\x1b\r"),
        "enter" if shift && !ctrl && !alt => Some(b"\n"),
        "enter" => Some(b"\r"),
        "backspace" => Some(b"\x7f"),
        "tab" => Some(if shift { b"\x1b[Z" } else { b"\t" }),
        "escape" => Some(b"\x1b"),
        "space" if ctrl => Some(b"\x00"),
        "space" if alt => Some(b"\x1b "),
        "up" | "arrowup" => Some(b"\x1b[A"),
        "down" | "arrowdown" => Some(b"\x1b[B"),
        "right" | "arrowright" => Some(b"\x1b[C"),
        "left" | "arrowleft" => Some(b"\x1b[D"),
        "home" => Some(b"\x1b[H"),
        "end" => Some(b"\x1b[F"),
        "insert" => Some(b"\x1b[2~"),
        "delete" => Some(b"\x1b[3~"),
        "pageup" => Some(b"\x1b[5~"),
        "pagedown" => Some(b"\x1b[6~"),
        "f1" => Some(b"\x1bOP"),
        "f2" => Some(b"\x1bOQ"),
        "f3" => Some(b"\x1bOR"),
        "f4" => Some(b"\x1bOS"),
        "f5" => Some(b"\x1b[15~"),
        "f6" => Some(b"\x1b[17~"),
        "f7" => Some(b"\x1b[18~"),
        "f8" => Some(b"\x1b[19~"),
        "f9" => Some(b"\x1b[20~"),
        "f10" => Some(b"\x1b[21~"),
        "f11" => Some(b"\x1b[23~"),
        "f12" => Some(b"\x1b[24~"),
        _ => None,
    };
    if let Some(bytes) = seq {
        return Some(bytes.to_vec());
    }

    // Ctrl+A..Z -> 0x01..0x1A, Ctrl+[ / \ / ] / ^ / _
    if ctrl && !alt && ks.key.len() == 1 {
        let b = ks.key.as_bytes()[0].to_ascii_lowercase();
        let ctrl_byte = match b {
            b'a'..=b'z' => Some(b - b'a' + 1),
            b'[' => Some(0x1b),
            b'\\' => Some(0x1c),
            b']' => Some(0x1d),
            b'^' | b'6' => Some(0x1e),
            b'_' | b'-' => Some(0x1f),
            _ => None,
        };
        if let Some(c) = ctrl_byte {
            return Some(vec![c]);
        }
    }

    // Alt+<printable> sends ESC-prefixed bytes directly.
    // Plain printable keys (no Ctrl/Alt/Meta) return `None` so GPUI calls Win32
    // `TranslateMessage`, allowing Windows IME composition (`WM_IME_COMPOSITION`)
    // and normal text input (`WM_CHAR`) to flow through `EntityInputHandler`.
    if alt && !ctrl {
        if let Some(ch) = ks.key_char.as_deref()
            && !ch.is_empty()
        {
            let mut out = Vec::with_capacity(1 + ch.len());
            out.push(0x1b);
            out.extend_from_slice(ch.as_bytes());
            return Some(out);
        }
        if ks.key.len() == 1 {
            let mut out = Vec::with_capacity(2);
            out.push(0x1b);
            out.extend_from_slice(ks.key.as_bytes());
            return Some(out);
        }
    }

    None
}

/// Normalizes pasted clipboard text into ConPTY-safe bytes.
///
/// - Converts both `\r\n` and bare Unix `\n` into `\r` so legacy Windows shells
///   (`powershell.exe` 5.1 / `PSReadLine 2.0` / `cmd.exe`) never receive raw `0x0A` (`Ctrl+J`),
///   which otherwise desynchronizes ConPTY multiline cursor row tracking.
/// - Wraps the payload in xterm bracketed paste sequences (`\x1b[200~...\x1b[201~`) when the
///   foreground shell / TUI app has enabled `?2004h`.
pub fn encode_paste_payload(text: &str, bracketed_paste: bool) -> Vec<u8> {
    let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
    let mut payload = Vec::with_capacity(normalized.len() + if bracketed_paste { 12 } else { 0 });
    if bracketed_paste {
        payload.extend_from_slice(b"\x1b[200~");
    }
    payload.extend_from_slice(normalized.as_bytes());
    if bracketed_paste {
        payload.extend_from_slice(b"\x1b[201~");
    }
    payload
}

#[cfg(test)]
mod tests {
    use super::encode_keystroke_to_pty;
    use gpui::{Keystroke, Modifiers};

    #[test]
    fn alt_f4_is_not_swallowed_by_pty_encoder() {
        let alt_f4 = Keystroke {
            modifiers: Modifiers {
                alt: true,
                ..Default::default()
            },
            key: "f4".to_string(),
            key_char: None,
        };
        assert_eq!(encode_keystroke_to_pty(&alt_f4), None);

        let plain_f4 = Keystroke {
            modifiers: Modifiers::default(),
            key: "f4".to_string(),
            key_char: None,
        };
        assert_eq!(encode_keystroke_to_pty(&plain_f4), Some(b"\x1bOS".to_vec()));
    }
}
