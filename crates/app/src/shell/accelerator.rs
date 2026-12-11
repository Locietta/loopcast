use anyhow::{Result, bail, ensure};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub(super) struct Accelerator {
    pub modifiers: u32,
    pub key: u16,
}

const MODIFIERS: [(u32, &str); 4] = [
    (MOD_CONTROL, "Ctrl"),
    (MOD_ALT, "Alt"),
    (MOD_SHIFT, "Shift"),
    (MOD_WIN, "Win"),
];
const NAMED: &[(u16, &str)] = &[
    (VK_OEM_1, ";"),
    (VK_OEM_PLUS, "="),
    (VK_OEM_COMMA, ","),
    (VK_OEM_MINUS, "-"),
    (VK_OEM_PERIOD, "."),
    (VK_OEM_2, "/"),
    (VK_OEM_3, "`"),
    (VK_OEM_4, "["),
    (VK_OEM_5, "\\"),
    (VK_OEM_6, "]"),
    (VK_OEM_7, "'"),
    (VK_SPACE, "Space"),
    (VK_TAB, "Tab"),
    (VK_RETURN, "Enter"),
    (VK_ESCAPE, "Esc"),
    (VK_BACK, "Backspace"),
    (VK_INSERT, "Insert"),
    (VK_DELETE, "Delete"),
    (VK_HOME, "Home"),
    (VK_END, "End"),
    (VK_PRIOR, "PageUp"),
    (VK_NEXT, "PageDown"),
    (VK_LEFT, "Left"),
    (VK_RIGHT, "Right"),
    (VK_UP, "Up"),
    (VK_DOWN, "Down"),
    (VK_CAPITAL, "CapsLock"),
    (VK_XBUTTON1, "Mouse4"),
    (VK_XBUTTON2, "Mouse5"),
];

impl Accelerator {
    pub fn parse(s: &str) -> Result<Self> {
        let mut modifiers = 0;
        let mut key = None;
        for token in s.split('+').map(str::trim) {
            let lower = token.to_ascii_lowercase();
            let mask = match lower.as_str() {
                "ctrl" | "control" => MOD_CONTROL,
                "shift" => MOD_SHIFT,
                "alt" => MOD_ALT,
                "win" | "windows" | "super" => MOD_WIN,
                _ => 0,
            };
            if mask != 0 {
                ensure!(modifiers & mask == 0, "快捷键中有重复的修饰键：{token}");
                modifiers |= mask;
                continue;
            }
            ensure!(key.is_none(), "快捷键只能包含一个主键：{s}");
            key = if token.len() == 1 && token.as_bytes()[0].is_ascii_alphanumeric() {
                Some(u16::from(token.as_bytes()[0].to_ascii_uppercase()))
            } else if let Some(n) = lower.strip_prefix('f').and_then(|n| n.parse::<u16>().ok())
                && (1..=24).contains(&n)
            {
                Some(VK_F1 + n - 1)
            } else {
                NAMED
                    .iter()
                    .find(|(_, name)| token.eq_ignore_ascii_case(name))
                    .map(|&(vk, _)| vk)
            };
            ensure!(key.is_some(), "无法识别快捷键：{token}");
        }
        let Some(key) = key else {
            bail!("快捷键缺少主键：{s}")
        };
        Ok(Self { modifiers, key })
    }

    pub fn mouse(self) -> bool {
        matches!(self.key, VK_XBUTTON1 | VK_XBUTTON2)
    }

    fn normalized(self) -> String {
        let mut names: Vec<String> = MODIFIERS
            .iter()
            .filter(|(mask, _)| self.modifiers & mask != 0)
            .map(|(_, name)| name.to_string())
            .collect();
        let key = if let Some((_, name)) = NAMED.iter().find(|(vk, _)| *vk == self.key) {
            name.to_string()
        } else if (VK_F1..=VK_F24).contains(&self.key) {
            format!("F{}", self.key - VK_F1 + 1)
        } else {
            char::from(self.key as u8).to_string()
        };
        names.push(key);
        names.join("+")
    }
}

pub fn normalize_accelerator(s: &str) -> Result<String> {
    Ok(Accelerator::parse(s)?.normalized())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_accelerators() {
        for (input, canonical) in [
            (" shift + control + m ", "Ctrl+Shift+M"),
            ("F13", "F13"),
            ("win+alt+1", "Alt+Win+1"),
            ("Mouse4", "Mouse4"),
            ("pAgeUp", "PageUp"),
        ] {
            assert_eq!(normalize_accelerator(input).unwrap(), canonical);
            assert_eq!(normalize_accelerator(canonical).unwrap(), canonical);
        }
    }

    #[test]
    fn oem_punctuation_round_trips_with_modifiers() {
        for (symbol, key) in [
            ("`", VK_OEM_3),
            (";", VK_OEM_1),
            (",", VK_OEM_COMMA),
            (".", VK_OEM_PERIOD),
            ("/", VK_OEM_2),
            ("[", VK_OEM_4),
            ("]", VK_OEM_6),
            ("\\", VK_OEM_5),
            ("'", VK_OEM_7),
            ("-", VK_OEM_MINUS),
            ("=", VK_OEM_PLUS),
        ] {
            assert_eq!(Accelerator::parse(symbol).unwrap().key, key);
            assert_eq!(
                normalize_accelerator(&format!("alt + {symbol}")).unwrap(),
                format!("Alt+{symbol}")
            );
        }
    }

    #[test]
    fn rejects_ambiguous_or_unknown_accelerators() {
        for invalid in ["", "Ctrl", "Ctrl+control+m", "a+b", "F25", "Alt++M", "Mouse3", "abc"] {
            assert!(normalize_accelerator(invalid).is_err(), "{invalid}");
        }
    }
}
