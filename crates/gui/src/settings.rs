//! The window's saved preferences (`%LOCALAPPDATA%\fastfind\gui-settings.txt`,
//! one `key=value` per line): theme, language and view. The file is untrusted:
//! only known values are accepted, anything else is ignored.

use std::path::PathBuf;

use fastfind_ntfs::Lang;

/// What the user chose. `None` means "follow Windows".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    /// `Some(true)` dark, `Some(false)` light.
    pub theme: Option<bool>,
    pub lang: Option<Lang>,
    /// How the results are laid out.
    pub view: View,
}

/// Result layouts, named as in Windows Explorer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum View {
    ExtraLarge,
    Large,
    Medium,
    Small,
    List,
    #[default]
    Details,
}

impl View {
    pub const ALL: [View; 6] = [
        View::ExtraLarge,
        View::Large,
        View::Medium,
        View::Small,
        View::List,
        View::Details,
    ];

    /// The value in the settings file.
    fn code(self) -> &'static str {
        match self {
            View::ExtraLarge => "xlarge",
            View::Large => "large",
            View::Medium => "medium",
            View::Small => "small",
            View::List => "list",
            View::Details => "details",
        }
    }

    fn from_code(code: &str) -> Option<View> {
        View::ALL.into_iter().find(|v| v.code() == code)
    }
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
            Some(("view", code)) => s.view = View::from_code(code).unwrap_or(s.view),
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
    if s.view != View::default() {
        text.push_str(&format!("view={}\n", s.view.code()));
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
            view: View::Large,
        };
        assert_eq!(parse(&render(&s)), s);
        assert_eq!(parse(""), Settings::default());
        assert_eq!(render(&Settings::default()), "");
        for v in View::ALL {
            assert_eq!(View::from_code(v.code()), Some(v));
        }
        let odd = parse("theme=purple\nlang=../../x\nlang\n=\nother=1\nview=tiles\ntheme=light\n");
        assert_eq!(
            odd,
            Settings {
                theme: Some(false),
                lang: None,
                view: View::Details
            }
        );
    }
}
