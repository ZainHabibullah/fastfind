//! The languages the window and the setup program are translated into, and
//! how a Windows language id maps to one. Portable; the Win32 call that
//! reads the id is in `win::system`.

/// A UI language. The order is the column order of the translation tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Lang {
    En,
    Es,
    Fr,
    De,
    PtBr,
    ZhHans,
    ZhHant,
    Ja,
    Fi,
    Sv,
    Tr,
    Ru,
}

impl Lang {
    pub const COUNT: usize = 12;
    pub const ALL: [Lang; Lang::COUNT] = [
        Lang::En,
        Lang::Es,
        Lang::Fr,
        Lang::De,
        Lang::PtBr,
        Lang::ZhHans,
        Lang::ZhHant,
        Lang::Ja,
        Lang::Fi,
        Lang::Sv,
        Lang::Tr,
        Lang::Ru,
    ];

    /// Column of this language in a translation table.
    pub fn index(self) -> usize {
        self as usize
    }

    /// BCP 47 style code, as saved in the settings file.
    pub fn code(self) -> &'static str {
        match self {
            Lang::En => "en",
            Lang::Es => "es",
            Lang::Fr => "fr",
            Lang::De => "de",
            Lang::PtBr => "pt-BR",
            Lang::ZhHans => "zh-Hans",
            Lang::ZhHant => "zh-Hant",
            Lang::Ja => "ja",
            Lang::Fi => "fi",
            Lang::Sv => "sv",
            Lang::Tr => "tr",
            Lang::Ru => "ru",
        }
    }

    /// The language for a saved code. Anything else is `None`: the code
    /// comes from a file or an argument and is not trusted.
    pub fn from_code(code: &str) -> Option<Lang> {
        Lang::ALL
            .into_iter()
            .find(|l| l.code().eq_ignore_ascii_case(code.trim()))
    }

    /// The language's own name, for the language menu.
    pub fn native_name(self) -> &'static str {
        match self {
            Lang::En => "English",
            Lang::Es => "Español",
            Lang::Fr => "Français",
            Lang::De => "Deutsch",
            Lang::PtBr => "Português (Brasil)",
            Lang::ZhHans => "简体中文",
            Lang::ZhHant => "繁體中文",
            Lang::Ja => "日本語",
            Lang::Fi => "Suomi",
            Lang::Sv => "Svenska",
            Lang::Tr => "Türkçe",
            Lang::Ru => "Русский",
        }
    }

    /// The translation for a Windows language id (`LANGID`: primary language
    /// in the low 10 bits, sublanguage above), if there is one.
    pub fn from_langid(id: u16) -> Option<Lang> {
        let (primary, sub) = (id & 0x3FF, id >> 10);
        Some(match primary {
            0x09 => Lang::En,
            0x0A => Lang::Es,
            0x0C => Lang::Fr,
            0x07 => Lang::De,
            0x16 => Lang::PtBr,
            // Chinese: Taiwan (1), Hong Kong (3) and Macao (5) write
            // Traditional; PRC (2), Singapore (4) and the rest Simplified.
            0x04 if matches!(sub, 1 | 3 | 5) => Lang::ZhHant,
            0x04 => Lang::ZhHans,
            0x11 => Lang::Ja,
            0x0B => Lang::Fi,
            0x1D => Lang::Sv,
            0x1F => Lang::Tr,
            0x19 => Lang::Ru,
            _ => return None,
        })
    }

    /// Separator between groups of three digits.
    pub fn group_separator(self) -> char {
        match self {
            Lang::En | Lang::ZhHans | Lang::ZhHant | Lang::Ja => ',',
            Lang::Es | Lang::De | Lang::PtBr | Lang::Tr => '.',
            // No-break space.
            Lang::Fr | Lang::Fi | Lang::Sv | Lang::Ru => '\u{A0}',
        }
    }

    /// Decimal separator.
    pub fn decimal_separator(self) -> char {
        match self {
            Lang::En | Lang::ZhHans | Lang::ZhHant | Lang::Ja => '.',
            _ => ',',
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Lang;

    #[test]
    fn windows_language_ids_map_to_translations() {
        assert_eq!(Lang::from_langid(0x0409), Some(Lang::En)); // en-US
        assert_eq!(Lang::from_langid(0x0809), Some(Lang::En)); // en-GB
        assert_eq!(Lang::from_langid(0x0407), Some(Lang::De));
        assert_eq!(Lang::from_langid(0x080A), Some(Lang::Es)); // es-MX
        assert_eq!(Lang::from_langid(0x0416), Some(Lang::PtBr));
        assert_eq!(Lang::from_langid(0x0816), Some(Lang::PtBr)); // pt-PT: closest
        assert_eq!(Lang::from_langid(0x0804), Some(Lang::ZhHans)); // zh-CN
        assert_eq!(Lang::from_langid(0x1004), Some(Lang::ZhHans)); // zh-SG
        assert_eq!(Lang::from_langid(0x0404), Some(Lang::ZhHant)); // zh-TW
        assert_eq!(Lang::from_langid(0x0C04), Some(Lang::ZhHant)); // zh-HK
        assert_eq!(Lang::from_langid(0x1404), Some(Lang::ZhHant)); // zh-MO
        assert_eq!(Lang::from_langid(0x0411), Some(Lang::Ja));
        assert_eq!(Lang::from_langid(0x040B), Some(Lang::Fi));
        assert_eq!(Lang::from_langid(0x041D), Some(Lang::Sv));
        assert_eq!(Lang::from_langid(0x041F), Some(Lang::Tr));
        assert_eq!(Lang::from_langid(0x0419), Some(Lang::Ru));
        assert_eq!(Lang::from_langid(0x0420), None); // Urdu: not translated
    }

    #[test]
    fn codes_round_trip_and_reject_anything_else() {
        for l in Lang::ALL {
            assert_eq!(Lang::from_code(l.code()), Some(l));
            assert_eq!(Lang::ALL[l.index()], l);
        }
        assert_eq!(Lang::from_code("PT-br "), Some(Lang::PtBr));
        assert_eq!(Lang::from_code("xx"), None);
        assert_eq!(Lang::from_code(""), None);
    }
}
