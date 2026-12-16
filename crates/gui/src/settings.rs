//! The window's saved preferences (`%LOCALAPPDATA%\fastfind\gui-settings.txt`,
//! one `key=value` per line): theme and language. The file is untrusted:
//! only known values are accepted, anything else is ignored.

use std::path::PathBuf;

use fastfind_ntfs::Lang;

/// What the user chose. `None` means "follow Windows".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    /// `Some(true)` dark, `Some(false)` light.
    pub theme: Option<bool>,
    pub lang: Option<Lang>,
}

fn path() -> Option<PathBuf> {
    Some(
        fastfind_ntfs::local_app_data()
            .ok()?
            .join("fastfind")
            .join("gui-settings.txt"),
    )
}

fn parse(text: &str) -> Settings {
    let mut s = Settings::default();
    for line in text.lines().take(64) {
        match line.trim().split_once('=') {
            Some(("theme", "dark")) => s.theme = Some(true),
            Some(("theme", "light")) => s.theme = Some(false),
            Some(("lang", code)) => s.lang = Lang::from_code(code),
            _ => {}
        }
    }
    s
}

fn render(s: &Settings) -> String {
    let mut text = String::new();
    if let Some(dark) = s.theme {
        text.push_str(if dark {
            "theme=dark\n"
        } else {
            "theme=light\n"
        });
    }
    if let Some(lang) = s.lang {
        text.push_str(&format!("lang={}\n", lang.code()));
    }
    text
}

pub fn load() -> Settings {
    path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map_or_else(Settings::default, |t| parse(&t))
}

pub fn save(s: &Settings) {
    // An elevated window does not write into the user-writable folder.
    if fastfind_ntfs::is_elevated() {
        return;
    }
    let Some(p) = path() else { return };
    let r = p
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&p, render(s)));
    if let Err(e) = r {
        tracing::warn!(file = %p.display(), error = %e, "preferences not saved");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_and_ignore_unknown_values() {
        let s = Settings {
            theme: Some(true),
            lang: Some(Lang::ZhHant),
        };
        assert_eq!(parse(&render(&s)), s);
        assert_eq!(parse(""), Settings::default());
        assert_eq!(render(&Settings::default()), "");
        let odd = parse("theme=purple\nlang=../../x\nlang\n=\nother=1\ntheme=light\n");
        assert_eq!(
            odd,
            Settings {
                theme: Some(false),
                lang: None
            }
        );
    }
}
