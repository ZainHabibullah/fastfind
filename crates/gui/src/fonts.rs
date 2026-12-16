//! Fonts: Segoe UI (the Windows UI font) first, then egui's bundled fonts.
//! Characters neither has (CJK, Arabic, Devanagari…) come from eframe's
//! on-demand system font fallback, which loads a covering system font the
//! first time such a character is drawn.
//!
//! Chinese and Japanese share code points whose shapes differ by language,
//! so when the window itself is in one of them its own Windows font is
//! added explicitly, ahead of that fallback. Those files are 9 to 20 MB, so
//! they are read on a background thread: the first frame does not wait for
//! them (measured: about 350 ms on a cold start), and until one arrives the
//! general fallback draws the text.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use eframe::egui::{self, FontData, FontDefinitions, FontFamily};
use fastfind_ntfs::Lang;

/// Counts calls to [`install`], so a font that finishes loading after the
/// language changed again is dropped.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// The Windows font files for a language's own glyph shapes, best first.
fn language_fonts(lang: Lang) -> &'static [&'static str] {
    match lang {
        Lang::ZhHans => &["msyh.ttc", "simsun.ttc"],
        Lang::ZhHant => &["msjh.ttc", "mingliu.ttc"],
        Lang::Ja => &["YuGothM.ttc", "meiryo.ttc", "msgothic.ttc"],
        _ => &[],
    }
}

/// Font definitions with the given (name, data) fonts ahead of egui's own.
fn definitions(fonts: &[(&str, Arc<FontData>)]) -> FontDefinitions {
    let mut defs = FontDefinitions::default();
    for (i, (name, data)) in fonts.iter().enumerate() {
        defs.font_data.insert((*name).to_string(), Arc::clone(data));
        defs.families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(i, (*name).to_string());
    }
    defs
}

pub fn install(ctx: &egui::Context, lang: Lang) {
    let t = Instant::now();
    let generation = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    let Ok(dir) = fastfind_ntfs::windows_dir().map(|d| d.join("Fonts")) else {
        return;
    };
    let segoe = match std::fs::read(dir.join("segoeui.ttf")) {
        Ok(bytes) => Some(Arc::new(FontData::from_owned(bytes))),
        Err(e) => {
            tracing::debug!(error = %e, "Segoe UI not found; using egui's fonts");
            None
        }
    };
    let base: Vec<(&str, Arc<FontData>)> =
        segoe.iter().map(|d| ("segoe-ui", Arc::clone(d))).collect();
    ctx.set_fonts(definitions(&base));
    tracing::debug!(
        ms = t.elapsed().as_secs_f64() * 1000.0,
        ?lang,
        "fonts installed"
    );

    let wanted = language_fonts(lang);
    if wanted.is_empty() {
        return;
    }
    let ctx = ctx.clone();
    let spawned = std::thread::Builder::new()
        .name("fastfind-font".into())
        .spawn(move || {
            let t = Instant::now();
            let Some((name, bytes)) = wanted
                .iter()
                .find_map(|f| Some((*f, std::fs::read(dir.join(f)).ok()?)))
            else {
                tracing::debug!(?lang, "no language font found");
                return;
            };
            // The language changed again while this was loading.
            if GENERATION.load(Ordering::SeqCst) != generation {
                return;
            }
            let mut fonts = base;
            fonts.push((name, Arc::new(FontData::from_owned(bytes))));
            ctx.set_fonts(definitions(&fonts));
            ctx.request_repaint();
            tracing::debug!(
                ms = t.elapsed().as_secs_f64() * 1000.0,
                name,
                "language font loaded"
            );
        });
    if let Err(e) = spawned {
        tracing::warn!(error = %e, "language font not loaded");
    }
}
