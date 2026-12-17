//! The window: search box, virtualized result table, status bar.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eframe::egui::text::TextFormat;
use eframe::egui::{
    self, Align, Color32, CornerRadius, Key, Label, Margin, Modifiers, Pos2, Rect, RichText, Sense,
    Stroke, StrokeKind, TextStyle, Vec2,
};
use egui_extras::{Column, TableBuilder};
use fastfind_core::{Mode, Sort};

use crate::backend::{Backend, ResultSet, StartMode, VolStatus};
use crate::bench::{FrameStats, TypingBench};
use crate::highlight::{self, Needles};
use crate::i18n::{self, fill, tr, Lang, T};
use crate::icons::{IconCache, IconPx};
use crate::meta::{format_size, MetaCache};
use crate::settings::View;
use crate::theme;

pub struct Options {
    pub query: String,
    pub mode: StartMode,
    pub bench_typing: Option<std::path::PathBuf>,
    pub bench_shots: bool,
    pub exit_when_ready: bool,
    /// Language for this run instead of the saved or Windows one.
    pub lang: Option<Lang>,
    pub started: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortCol {
    Name,
    Path,
}

enum Action {
    Open(String),
    Reveal(String),
    /// Text to copy, and the message to show afterwards.
    Copy(String, T),
}

pub struct App {
    backend: Backend,
    meta: MetaCache,
    icons: IconCache,
    query: String,
    mode: Mode,
    case: bool,
    sort: SortCol,
    descending: bool,
    /// What the shown results were requested with (to detect changes).
    sent: Option<(String, Mode, bool, SortCol, Option<char>)>,
    /// Drive picked in the left pane (`None`: all drives).
    drive: Option<char>,
    /// Filter tab above the list.
    tab: Tab,
    /// Volume labels for the drive list ("Local Disk" when a drive has none).
    drive_labels: Vec<(char, String)>,
    last_request: u64,
    /// When `last_request` was sent (for the "searching" indicator).
    sent_at: Instant,
    needles: Needles,
    selected: Option<usize>,
    /// Full path of the selected row, and the (results, row) it was read
    /// for. Rows can shift when the list is refreshed by live changes; the
    /// selection follows the file, not the row number.
    selected_path: Option<String>,
    selected_key: (usize, Option<usize>),
    /// Address of the results shown last frame.
    last_results: usize,
    scroll_to_selected: bool,
    focus_search: bool,
    shown_request: u64,
    message: Option<(String, Instant, bool)>,
    stats: FrameStats,
    show_frame_stats: bool,
    bench: Option<TypingBench>,
    exit_when_ready: bool,
    /// Theme the native title bar was last set to.
    title_dark: Option<bool>,
    started: Instant,
    /// Counts shown in the details pane when no row is selected.
    summary: Option<Summary>,
    /// Saved choices (theme, language). `lang: None` follows Windows.
    settings: crate::settings::Settings,
    /// Language forced for this run by `--lang` (not saved).
    lang_override: Option<Lang>,
    /// Tile layout from the last frame: tiles per line (row, or column
    /// in List), tiles per screen, scroll offset and visible extent (for the keyboard and for
    /// scrolling the selection into view).
    grid_cols: usize,
    grid_page: usize,
    grid_scroll: f32,
    grid_view_h: f32,
    /// Width the Details table was last laid out for.
    table_width: f32,
}

/// Result counts for the overview, for one result set.
#[derive(Clone, Default)]
struct Summary {
    /// (request id, address of the hit list): identifies the result set.
    key: (u64, usize),
    /// Folders among the hits, if the set is small enough to count.
    folders: Option<usize>,
    /// Hits per drive, in drive order.
    drives: Vec<(char, usize)>,
}

/// Largest result set whose folders and files are counted for the overview.
const SUMMARY_SPLIT_MAX: usize = 200_000;

/// Examples shown before the first search: (query, what it finds).
const SEARCH_TIPS: &[(&str, T)] = &[
    ("report 2024", T::TipBothWords),
    ("ext:pdf;docx", T::TipExt),
    ("windows\\system32\\ .dll", T::TipFolder),
    ("path:projects", T::TipPath),
    ("\"annual report\"", T::TipPhrase),
    ("invoice | receipt", T::TipEither),
    ("log !debug", T::TipNot),
    ("*.config", T::TipWildcard),
    ("regex:^setup.*\\.exe$", T::TipRegex),
];

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, opts: Options) -> Self {
        let settings = crate::settings::load();
        let lang = opts.lang.or(settings.lang).unwrap_or_else(windows_language);
        i18n::set(lang);
        crate::fonts::install(&cc.egui_ctx, lang);
        theme::install(&cc.egui_ctx);
        let backend = Backend::start(cc.egui_ctx.clone(), opts.mode, opts.started);
        let meta = MetaCache::start(cc.egui_ctx.clone());
        let icons = IconCache::start(cc.egui_ctx.clone());
        Self {
            backend,
            meta,
            icons,
            query: opts.query,
            mode: Mode::Substring,
            case: false,
            sort: SortCol::Name,
            descending: false,
            sent: None,
            drive: None,
            tab: Tab::All,
            drive_labels: fastfind_ntfs::fixed_drives()
                .into_iter()
                .filter(|d| !d.label.is_empty())
                .map(|d| (d.letter, d.label))
                .collect(),
            last_request: 0,
            sent_at: Instant::now(),
            needles: Needles::default(),
            selected: None,
            selected_path: None,
            selected_key: (0, None),
            last_results: 0,
            scroll_to_selected: false,
            focus_search: true,
            shown_request: 0,
            message: None,
            stats: FrameStats::new(),
            show_frame_stats: false,
            bench: opts.bench_typing.map(|p| {
                let mut b = TypingBench::new(p, opts.started);
                b.shots = opts.bench_shots;
                b
            }),
            exit_when_ready: opts.exit_when_ready,
            title_dark: None,
            summary: None,
            settings,
            lang_override: opts.lang,
            grid_cols: 1,
            grid_page: 1,
            grid_scroll: 0.0,
            grid_view_h: 0.0,
            table_width: 0.0,
            started: opts.started,
        }
    }

    fn engine_sort(&self) -> Sort {
        match self.sort {
            SortCol::Name => Sort::Name,
            SortCol::Path => Sort::Path,
        }
    }

    /// Sends the query if anything that affects results changed. Returns
    /// the new request id.
    fn submit_if_changed(&mut self) -> Option<u64> {
        let text = effective_query(&self.query, self.active_tab());
        let key = (text, self.mode, self.case, self.sort, self.drive);
        if self.sent.as_ref() == Some(&key) {
            return None;
        }
        let id = self
            .backend
            .submit(&key.0, self.mode, self.case, self.engine_sort(), self.drive);
        self.sent = Some(key);
        self.last_request = id;
        self.sent_at = Instant::now();
        self.needles = Needles::from_query(&self.query, self.mode);
        Some(id)
    }

    fn say(&mut self, text: impl Into<String>, error: bool) {
        self.message = Some((text.into(), Instant::now(), error));
    }

    fn run(&mut self, a: Action, ctx: &egui::Context) {
        let r = match &a {
            Action::Open(p) => {
                fastfind_ntfs::open_path(p).map(|()| fill(tr(T::Opened), &[("p", p)]))
            }
            Action::Reveal(p) => {
                fastfind_ntfs::reveal_in_explorer(p).map(|()| fill(tr(T::Showing), &[("p", p)]))
            }
            Action::Copy(text, what) => {
                ctx.copy_text(text.clone());
                Ok(tr(*what).to_string())
            }
        };
        match r {
            Ok(m) => self.say(m, false),
            Err(e) => {
                let p = match &a {
                    Action::Open(p) | Action::Reveal(p) | Action::Copy(p, _) => p,
                };
                self.say(
                    fill(tr(T::CouldNotOpen), &[("p", p), ("e", &e.to_string())]),
                    true,
                );
            }
        }
    }

    /// Full path of displayed row `row`.
    fn row_path(&self, rs: &ResultSet, row: usize) -> Option<String> {
        let hit = rs.hits.get(self.hit_index(rs, row)?)?;
        Some(rs.snaps.get(hit.volume)?.path(hit.idx))
    }

    fn hit_index(&self, rs: &ResultSet, row: usize) -> Option<usize> {
        let n = rs.hits.len();
        (row < n).then(|| if self.descending { n - 1 - row } else { row })
    }

    /// Keys handled before any widget sees them, so the search box keeps
    /// focus while arrows move the selection and Enter opens.
    fn keyboard(&mut self, ctx: &egui::Context, rs: &ResultSet, page: usize) -> Option<Action> {
        let n = rs.hits.len();
        let mut action = None;
        let mut moved: Option<isize> = None;
        let mut jump: Option<usize> = None;
        let mut clear = false;
        // In the tile layouts one arrow pair moves along a line of tiles and
        // the other a whole line (columns in List, rows elsewhere). Left and
        // Right stay with the search box while it has focus (they move its caret).
        let per_line = self.grid_cols.max(1) as isize;
        let (step, side_step) = match self.settings.view {
            View::Details => (1, 0),
            View::List => (1, per_line),
            _ => (per_line, 1),
        };
        let tiles_have_keys = side_step != 0 && !ctx.egui_wants_keyboard_input();
        ctx.input_mut(|i| {
            if i.consume_key(Modifiers::NONE, Key::ArrowDown) {
                moved = Some(step);
            }
            if i.consume_key(Modifiers::NONE, Key::ArrowUp) {
                moved = Some(-step);
            }
            if tiles_have_keys && i.consume_key(Modifiers::NONE, Key::ArrowRight) {
                moved = Some(side_step);
            }
            if tiles_have_keys && i.consume_key(Modifiers::NONE, Key::ArrowLeft) {
                moved = Some(-side_step);
            }
            if i.consume_key(Modifiers::NONE, Key::PageDown) {
                moved = Some(page as isize);
            }
            if i.consume_key(Modifiers::NONE, Key::PageUp) {
                moved = Some(-(page as isize));
            }
            if i.consume_key(Modifiers::CTRL, Key::Home) {
                jump = Some(0);
            }
            if i.consume_key(Modifiers::CTRL, Key::End) {
                jump = Some(n.saturating_sub(1));
            }
            if i.consume_key(Modifiers::CTRL, Key::Enter) {
                action = Some(true);
            } else if i.consume_key(Modifiers::NONE, Key::Enter) {
                action = Some(false);
            }
            if i.consume_key(Modifiers::NONE, Key::Escape) {
                clear = true;
            }
            if i.consume_key(Modifiers::NONE, Key::F12) {
                self.show_frame_stats = !self.show_frame_stats;
            }
        });
        if clear {
            self.query.clear();
            // egui drops text focus on Escape before this runs.
            self.focus_search = true;
        }
        if n > 0 {
            if let Some(d) = moved {
                let cur = self.selected.map_or(-1, |s| s as isize);
                let next = (cur + d).clamp(0, n as isize - 1);
                self.selected = Some(next as usize);
                self.scroll_to_selected = true;
            }
            if let Some(j) = jump {
                self.selected = Some(j);
                self.scroll_to_selected = true;
            }
        }
        // Enter acts on the highlighted row only, never on an implied one.
        let row = self.selected?;
        let reveal = action?;
        let path = self.row_path(rs, row)?;
        Some(if reveal {
            Action::Reveal(path)
        } else {
            Action::Open(path)
        })
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        let p = *theme::palette(ui.visuals().dark_mode);
        let search_id = egui::Id::unique("search-box");
        ui.horizontal(|ui| {
            let modes = [
                (Mode::Substring, tr(T::ModeSubstring)),
                (Mode::WholeWord, tr(T::ModeWholeWord)),
                (Mode::Glob, tr(T::ModeGlob)),
                (Mode::Regex, tr(T::ModeRegex)),
                (Mode::Fuzzy, tr(T::ModeFuzzy)),
            ];
            // A Windows text box: bordered field whose bottom edge turns into
            // a 2 px accent line while it has focus.
            let focused = ui.memory(|m| m.has_focus(search_id));
            let field_w = (ui.available_width() - 280.0).max(200.0);
            let field = egui::Frame::new()
                .fill(p.field)
                .stroke(Stroke::new(1.0, p.field_border))
                .corner_radius(CornerRadius::same(theme::RADIUS))
                .inner_margin(Margin::symmetric(10, 5))
                .show(ui, |ui| {
                    ui.set_width(field_w - 22.0);
                    // A 22 px row: icon, text and clear button share one
                    // centre line, and the field ends up 34 px tall.
                    ui.spacing_mut().interact_size.y = 22.0;
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        paint_magnifier(ui, 15.0, p.text_dim);
                        let clear_w = if self.query.is_empty() { 0.0 } else { 26.0 };
                        let edit = egui::TextEdit::singleline(&mut self.query)
                            .id(search_id)
                            .frame(egui::Frame::NONE)
                            .margin(Margin::ZERO)
                            .hint_text(RichText::new(tr(T::SearchHint)).color(p.text_faint))
                            .desired_width(ui.available_width() - clear_w)
                            .font(egui::FontId::proportional(theme::SEARCH_FONT))
                            .text_color(p.text);
                        let resp = ui.add(edit);
                        if self.focus_search {
                            resp.request_focus();
                            self.focus_search = false;
                        }
                        if !self.query.is_empty()
                            && ui
                                .add(
                                    egui::Button::new(RichText::new("✕").color(p.text_dim))
                                        .frame(false),
                                )
                                .on_hover_text(tr(T::ClearTip))
                                .clicked()
                        {
                            self.query.clear();
                            self.focus_search = true;
                        }
                    });
                });
            let r = field.response.rect;
            let (h, line) = if focused {
                (2.0, p.accent)
            } else {
                (1.0, p.text_faint)
            };
            ui.painter().rect_filled(
                Rect::from_min_max(
                    Pos2::new(r.left() + 2.0, r.bottom() - h),
                    Pos2::new(r.right() - 2.0, r.bottom()),
                ),
                CornerRadius::same(1),
                line,
            );

            let label = modes
                .iter()
                .find(|(m, _)| *m == self.mode)
                .map_or(tr(T::ModeSubstring), |(_, l)| *l);
            egui::ComboBox::from_id_salt("mode")
                .selected_text(label)
                .width(118.0)
                .height(300.0)
                .show_ui(ui, |ui| {
                    for (m, l) in modes {
                        ui.selectable_value(&mut self.mode, m, l);
                    }
                });
            // Toggle button: accent-filled while on, like a Windows toggle.
            let case = if self.case {
                egui::Button::new(RichText::new("Aa").color(p.on_accent).strong())
                    .fill(p.accent)
                    .stroke(Stroke::NONE)
            } else {
                egui::Button::new(RichText::new("Aa").color(p.text))
            };
            let b = ui
                .add(case.min_size(Vec2::new(36.0, 32.0)))
                .on_hover_text(tr(T::MatchCase));
            if b.clicked() {
                self.case = !self.case;
                self.focus_search = true;
            }
            // Light/dark switch: shows the theme it switches to.
            let dark = ui.visuals().dark_mode;
            let t = ui
                .add(egui::Button::new("").min_size(Vec2::new(36.0, 32.0)))
                .on_hover_text(if dark { tr(T::ToLight) } else { tr(T::ToDark) });
            let fill = if t.hovered() { p.hover } else { p.field };
            if dark {
                paint_sun(ui, t.rect.center(), p.text);
            } else {
                paint_moon(ui, t.rect.center(), p.text, fill);
            }
            if t.clicked() {
                ui.ctx().set_theme(if dark {
                    egui::ThemePreference::Light
                } else {
                    egui::ThemePreference::Dark
                });
                self.settings.theme = Some(!dark);
                crate::settings::save(&self.settings);
                self.focus_search = true;
            }
            self.settings_menu(ui, &p);
        });
    }

    /// The gear button: language and theme.
    fn settings_menu(&mut self, ui: &mut egui::Ui, p: &theme::Palette) {
        let b = ui
            .add(egui::Button::new("").min_size(Vec2::new(36.0, 32.0)))
            .on_hover_text(tr(T::Settings));
        paint_gear(ui, b.rect.center(), p.text);
        let mut pick: Option<Option<Lang>> = None;
        let mut theme_pick: Option<bool> = None;
        let dark = ui.visuals().dark_mode;
        // What the menu shows as chosen: this run's language if it was
        // forced, else the saved choice.
        let chosen = self.lang_override.or(self.settings.lang);
        egui::Popup::menu(&b).show(|ui| {
            ui.set_min_width(190.0);
            // Compact rows, and a scroll bar if the window is too short for
            // the whole list.
            ui.spacing_mut().interact_size.y = 24.0;
            ui.spacing_mut().item_spacing.y = 2.0;
            let room = (ui.ctx().content_rect().height() - 150.0).max(120.0);
            ui.label(RichText::new(tr(T::Language)).color(p.text_dim).size(12.0));
            egui::ScrollArea::vertical()
                .max_height(room)
                .show(ui, |ui| {
                    if ui.radio(chosen.is_none(), tr(T::SameAsWindows)).clicked() {
                        pick = Some(None);
                    }
                    for lang in Lang::ALL {
                        if ui.radio(chosen == Some(lang), lang.native_name()).clicked() {
                            pick = Some(Some(lang));
                        }
                    }
                });
            ui.separator();
            ui.label(RichText::new(tr(T::Theme)).color(p.text_dim).size(12.0));
            if ui.radio(!dark, tr(T::ThemeLight)).clicked() {
                theme_pick = Some(false);
            }
            if ui.radio(dark, tr(T::ThemeDark)).clicked() {
                theme_pick = Some(true);
            }
        });
        if let Some(choice) = pick {
            self.lang_override = None;
            self.settings.lang = choice;
            crate::settings::save(&self.settings);
            let lang = choice.unwrap_or_else(windows_language);
            i18n::set(lang);
            crate::fonts::install(ui.ctx(), lang);
            self.focus_search = true;
        }
        if let Some(dark) = theme_pick {
            ui.ctx().set_theme(if dark {
                egui::ThemePreference::Dark
            } else {
                egui::ThemePreference::Light
            });
            self.settings.theme = Some(dark);
            crate::settings::save(&self.settings);
            self.focus_search = true;
        }
    }

    /// Left pane: where to search. One entry per drive with its index state.
    fn nav(&mut self, ui: &mut egui::Ui, p: &theme::Palette) {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            ui.label(RichText::new(tr(T::SearchIn)).color(p.text_dim).size(12.0));
        });
        ui.add_space(2.0);
        ui.spacing_mut().item_spacing.y = 2.0;
        let statuses = self.backend.statuses();
        let sub = match statuses.len() {
            1 => tr(T::OneDrive).to_string(),
            n => fill(tr(T::NDrives), &[("n", &n.to_string())]),
        };
        if nav_item(ui, p, self.drive.is_none(), tr(T::AllDrives), &sub, None).clicked() {
            self.drive = None;
            self.focus_search = true;
        }
        for (d, st) in &statuses {
            let (text, tip, tone) = describe(st);
            let label = self
                .drive_labels
                .iter()
                .find(|(l, _)| l == d)
                .map_or(tr(T::LocalDisk), |(_, name)| name.as_str());
            let title = format!("{label} ({d}:)");
            let r = nav_item(
                ui,
                p,
                self.drive == Some(*d),
                &title,
                &text,
                Some(tone_color(p, tone)),
            )
            .on_hover_text(tip);
            if r.clicked() {
                self.drive = Some(*d);
                self.focus_search = true;
            }
        }
    }

    /// The filter in effect: tabs only combine with word-style queries.
    fn active_tab(&self) -> Tab {
        if matches!(self.mode, Mode::Regex | Mode::Fuzzy) {
            Tab::All
        } else {
            self.tab
        }
    }

    /// Filter tabs on the left, result count on the right.
    fn tabs_row(&mut self, ui: &mut egui::Ui, rs: &ResultSet, p: &theme::Palette) {
        let enabled = !matches!(self.mode, Mode::Regex | Mode::Fuzzy);
        let active = self.active_tab();
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            ui.add_space(4.0);
            for (tab, key) in Tab::ALL {
                let r = tab_button(ui, p, tr(key), tab == active, enabled || tab == Tab::All);
                let r = if enabled {
                    r
                } else {
                    r.on_hover_text(tr(T::TabsDisabledTip))
                };
                if r.clicked() && enabled {
                    self.tab = tab;
                    self.focus_search = true;
                }
            }
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                ui.add_space(10.0);
                self.view_toggle(ui, p);
                ui.add_space(8.0);
                let n = rs.hits.len();
                // Only say "searching" once a query has been out for a
                // moment, so fast searches don't flicker.
                let pending = self.last_request > rs.request_id
                    && self.sent_at.elapsed() > Duration::from_millis(120);
                let text = if let Some(e) = &rs.error {
                    RichText::new(fill(tr(T::QueryError), &[("e", e)])).color(p.error)
                } else if pending {
                    RichText::new(tr(T::Searching)).color(p.text_dim)
                } else {
                    let count = match (self.query.trim().is_empty() && active == Tab::All, n) {
                        (true, _) => fill(tr(T::ItemsCount), &[("n", &thousands(n))]),
                        (false, 1) => tr(T::OneResult).to_string(),
                        (false, _) => fill(tr(T::ResultsCount), &[("n", &thousands(n))]),
                    };
                    RichText::new(format!(
                        "{count}  ·  {} ms",
                        i18n::decimal1(rs.elapsed.as_secs_f64() * 1000.0)
                    ))
                    .color(p.text_dim)
                };
                ui.add(Label::new(text.size(12.0)).truncate().selectable(false));
                if self.last_request > rs.request_id {
                    ui.ctx().request_repaint_after(Duration::from_millis(50));
                }
            });
        });
    }

    /// Right pane: the selected item and what can be done with it.
    /// Counts for the overview, recomputed when the shown results change.
    fn summary(&mut self, rs: &ResultSet) -> &Summary {
        let key = (rs.request_id, Arc::as_ptr(&rs.hits) as usize);
        if self.summary.as_ref().is_none_or(|s| s.key != key) {
            let mut per_volume = vec![0usize; rs.snaps.len()];
            for h in rs.hits.iter() {
                if let Some(c) = per_volume.get_mut(h.volume) {
                    *c += 1;
                }
            }
            // Folder / file split: one lookup per hit, so only for result
            // sets that take a few milliseconds at most.
            let folders = (rs.hits.len() <= SUMMARY_SPLIT_MAX).then(|| {
                rs.hits
                    .iter()
                    .filter(|h| rs.snaps.get(h.volume).is_some_and(|s| s.is_dir(h.idx)))
                    .count()
            });
            let drives = per_volume
                .iter()
                .enumerate()
                .filter(|(_, &n)| n > 0)
                .filter_map(|(v, &n)| Some((rs.snaps.get(v)?.meta().drive, n)))
                .collect();
            self.summary = Some(Summary {
                key,
                folders,
                drives,
            });
        }
        // Just set above if it was missing.
        self.summary.get_or_insert_with(Summary::default)
    }

    /// The details pane when no row is selected: search tips before a search,
    /// otherwise a summary of the results.
    fn overview(&mut self, ui: &mut egui::Ui, rs: &ResultSet, p: &theme::Palette) {
        ui.add_space(10.0);
        if self.query.trim().is_empty() {
            ui.label(
                RichText::new(tr(T::SearchTips))
                    .size(16.0)
                    .color(p.text)
                    .strong(),
            );
            ui.add_space(2.0);
            ui.label(RichText::new(tr(T::TipsClick)).color(p.text_dim).size(12.0));
            ui.add_space(10.0);
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for (example, what) in SEARCH_TIPS {
                        let chip = egui::Button::new(
                            RichText::new(*example)
                                .family(egui::FontFamily::Monospace)
                                .size(12.0)
                                .color(p.text),
                        )
                        .fill(p.card)
                        .stroke(Stroke::new(1.0, p.separator))
                        .corner_radius(CornerRadius::same(4));
                        if ui.add(chip).clicked() {
                            self.query = (*example).to_string();
                            self.focus_search = true;
                        }
                        ui.label(RichText::new(tr(*what)).color(p.text_dim).size(12.0));
                        ui.add_space(8.0);
                    }
                });
            return;
        }
        let total = rs.hits.len();
        let entries = rs.entries;
        let ms = rs.elapsed.as_secs_f64() * 1000.0;
        let labels = self.drive_labels.clone();
        let s = self.summary(rs).clone();
        ui.label(RichText::new(tr(T::Results)).color(p.text_dim).size(12.0));
        ui.label(
            RichText::new(thousands(total))
                .size(28.0)
                .color(p.text)
                .strong(),
        );
        ui.label(
            RichText::new(fill(
                tr(T::FoundIn),
                &[("ms", &i18n::decimal1(ms)), ("n", &thousands(entries))],
            ))
            .color(p.text_dim)
            .size(12.0),
        );
        if let Some(folders) = s.folders {
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new(tr(T::TabFolders)).color(p.text_dim));
                ui.label(RichText::new(thousands(folders)).color(p.text).strong());
                ui.add_space(10.0);
                ui.label(RichText::new(tr(T::Files)).color(p.text_dim));
                ui.label(
                    RichText::new(thousands(total - folders))
                        .color(p.text)
                        .strong(),
                );
            });
        }
        if !s.drives.is_empty() {
            ui.add_space(14.0);
            ui.label(RichText::new(tr(T::ByDrive)).color(p.text_dim).size(12.0));
            ui.add_space(4.0);
            let most = s.drives.iter().map(|d| d.1).max().unwrap_or(1).max(1);
            for &(drive, n) in &s.drives {
                let label = labels
                    .iter()
                    .find(|(d, _)| *d == drive)
                    .map_or(String::new(), |(_, l)| l.clone());
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("{drive}:")).color(p.text).strong());
                    ui.label(RichText::new(label).color(p.text_dim).size(12.0));
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        ui.label(RichText::new(thousands(n)).color(p.text));
                    });
                });
                let w = ui.available_width();
                let (bar, _) = ui.allocate_exact_size(Vec2::new(w, 4.0), Sense::hover());
                ui.painter()
                    .rect_filled(bar, CornerRadius::same(2), p.separator);
                let filled = Rect::from_min_size(
                    bar.min,
                    Vec2::new((w * n as f32 / most as f32).max(4.0), 4.0),
                );
                ui.painter()
                    .rect_filled(filled, CornerRadius::same(2), p.accent);
                ui.add_space(8.0);
            }
        }
        if total > 0 {
            ui.add_space(14.0);
            ui.label(
                RichText::new(tr(T::SelectHint))
                    .color(p.text_dim)
                    .size(12.0),
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                key_cap(ui, p, "↑");
                key_cap(ui, p, "↓");
                ui.label(RichText::new(tr(T::Move)).color(p.text_dim).size(12.0));
            });
        }
    }

    fn details(&mut self, ui: &mut egui::Ui, rs: &ResultSet, p: &theme::Palette) -> Option<Action> {
        let selected = self
            .selected
            .and_then(|row| self.hit_index(rs, row))
            .and_then(|i| rs.hits.get(i))
            .and_then(|h| Some((h, rs.snaps.get(h.volume)?)));
        let Some((hit, snap)) = selected else {
            self.overview(ui, rs, p);
            return None;
        };
        let path = snap.path(hit.idx);
        let is_dir = snap.is_dir(hit.idx);
        let (folder, name) = match path.rfind('\\') {
            Some(k) if k + 1 < path.len() => (&path[..k], &path[k + 1..]),
            _ => ("", path.as_str()),
        };
        let attrs = self.meta.get(&path, self.backend.data_version());
        let mut action = None;

        ui.add_space(10.0);
        // Icon tile.
        let (tile, _) = ui.allocate_exact_size(Vec2::splat(56.0), Sense::hover());
        ui.painter().rect(
            tile,
            CornerRadius::same(theme::CARD_RADIUS),
            p.card,
            Stroke::new(1.0, p.separator),
            StrokeKind::Inside,
        );
        match self.icons.get_large(is_dir, &path) {
            Some(tex) => {
                egui::Image::new((tex, Vec2::splat(32.0)))
                    .paint_at(ui, Rect::from_center_size(tile.center(), Vec2::splat(32.0)));
            }
            None => {
                let mut child = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(Rect::from_center_size(tile.center(), Vec2::new(18.0, 24.0))),
                );
                paint_icon(&mut child, is_dir, 24.0, p, None);
            }
        }
        ui.add_space(8.0);
        ui.add(
            Label::new(RichText::new(name).size(16.0).color(p.text).strong())
                .wrap()
                .selectable(true),
        );
        let kind = if is_dir {
            tr(T::FileFolder).to_string()
        } else {
            match name.rsplit_once('.') {
                Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() && ext.len() <= 10 => {
                    fill(tr(T::ExtFile), &[("x", &ext.to_uppercase())])
                }
                _ => tr(T::File).to_string(),
            }
        };
        ui.label(RichText::new(kind).color(p.text_dim).size(12.0));
        ui.add_space(10.0);

        let field = |ui: &mut egui::Ui, caption: &str, value: &str| {
            ui.label(RichText::new(caption).color(p.text_dim).size(12.0));
            ui.add(
                Label::new(RichText::new(value).color(p.text))
                    .wrap()
                    .selectable(true),
            );
            ui.add_space(6.0);
        };
        field(ui, tr(T::Location), folder);
        if let Some(a) = attrs {
            if !is_dir {
                let mut size = String::new();
                format_size(a.size, &mut size);
                let size = i18n::localize_decimal(size);
                field(
                    ui,
                    tr(T::Size),
                    &fill(
                        tr(T::SizeBytes),
                        &[("s", &size), ("n", &thousands(a.size as usize))],
                    ),
                );
            }
            if let Some(t) = a.modified {
                field(
                    ui,
                    tr(T::DateModified),
                    &format!(
                        "{:04}-{:02}-{:02} {:02}:{:02}",
                        t.year, t.month, t.day, t.hour, t.minute
                    ),
                );
            }
        }
        ui.add_space(6.0);
        let w = ui.available_width();
        let open = egui::Button::new(RichText::new(tr(T::Open)).color(p.on_accent).strong())
            .fill(p.accent)
            .stroke(Stroke::NONE);
        if ui.add_sized([w, 32.0], open).clicked() {
            action = Some(Action::Open(path.clone()));
        }
        ui.add_space(2.0);
        if ui
            .add_sized([w, 32.0], egui::Button::new(tr(T::OpenLocation)))
            .clicked()
        {
            action = Some(Action::Reveal(path.clone()));
        }
        ui.add_space(2.0);
        if ui
            .add_sized([w, 32.0], egui::Button::new(tr(T::CopyPath)))
            .clicked()
        {
            action = Some(Action::Copy(path.clone(), T::CopiedPath));
        }
        if action.is_some() {
            self.focus_search = true;
        }
        action
    }

    fn status_bar(&mut self, ui: &mut egui::Ui, rs: &ResultSet) {
        let p = *theme::palette(ui.visuals().dark_mode);
        ui.horizontal(|ui| {
            // Overall index state: the worst of the drives' states.
            let statuses = self.backend.statuses();
            let worst = statuses
                .iter()
                .map(|(_, s)| describe(s).2)
                .max_by_key(|t| match t {
                    Tone::Ok | Tone::Info => 0,
                    Tone::Busy => 1,
                    Tone::Warn => 2,
                    Tone::Error => 3,
                });
            let (tone, text) = match worst {
                None => (Tone::Busy, tr(T::StLoading)),
                Some(Tone::Ok | Tone::Info) => (Tone::Ok, tr(T::StUpToDate)),
                Some(Tone::Busy) => (Tone::Busy, tr(T::StUpdating)),
                Some(Tone::Warn) => (Tone::Warn, tr(T::StSaved)),
                Some(Tone::Error) => (Tone::Error, tr(T::StFailed)),
            };
            let (dot, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
            ui.painter()
                .circle_filled(dot.center(), 4.0, tone_color(&p, tone));
            ui.label(RichText::new(text).color(p.text_dim).size(12.0));
            ui.label(
                RichText::new(format!(
                    "·  {}",
                    fill(tr(T::ItemsCount), &[("n", &thousands(rs.entries))])
                ))
                .color(p.text_dim)
                .size(12.0),
            );
            if let Some((m, at, err)) = &self.message {
                if at.elapsed() < Duration::from_secs(5) {
                    ui.add_space(8.0);
                    let color = if *err { p.error } else { p.text };
                    ui.add(
                        Label::new(RichText::new(m).color(color).size(12.0))
                            .truncate()
                            .selectable(false),
                    );
                }
            }
            if self.show_frame_stats {
                let (p50, p99, max) = self.stats.summary();
                ui.add_space(8.0);
                ui.label(
                    RichText::new(format!(
                        "frame p50 {p50:.1} · p99 {p99:.1} · max {max:.1} ms"
                    ))
                    .color(p.text_faint)
                    .size(12.0),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                self.status_right(ui, &p);
                // Key hints, when there is room for them.
                if ui.available_width() > 330.0 {
                    ui.add_space(6.0);
                    for (key, what) in [
                        ("Esc", tr(T::HintClear)),
                        ("Ctrl+Enter", tr(T::HintReveal)),
                        ("Enter", tr(T::HintOpen)),
                    ] {
                        ui.label(RichText::new(what).color(p.text_dim).size(12.0));
                        key_cap(ui, &p, key);
                        ui.add_space(6.0);
                    }
                }
            });
        });
    }

    /// Right side of the status bar: the elevation button.
    fn status_right(&mut self, ui: &mut egui::Ui, p: &theme::Palette) {
        if !self.backend.elevated && !self.startup_mode_synthetic() {
            let b = ui
                .add(
                    egui::Button::new(
                        RichText::new(tr(T::RestartAdmin))
                            .color(p.accent)
                            .size(12.0),
                    )
                    .frame(false),
                )
                .on_hover_text(tr(T::RestartTip));
            if b.clicked() {
                let mut args = Vec::new();
                if !self.query.is_empty() {
                    // One argument, so a query starting with `-` is not
                    // taken for an option.
                    args.push(format!("--query={}", self.query));
                }
                match fastfind_ntfs::relaunch_elevated(&args) {
                    Ok(()) => ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close),
                    Err(e) => self.say(fill(tr(T::NotRestarted), &[("e", &e.to_string())]), true),
                }
            }
        }
    }

    /// Shown instead of the table when there is nothing to list.
    fn empty_state(&self, ui: &mut egui::Ui, rs: &ResultSet, p: &theme::Palette) {
        let notes = self.backend.notes();
        let (title, detail) = if !self.backend.startup_done() && rs.entries == 0 {
            (tr(T::LoadingIndex).to_string(), String::new())
        } else if rs.entries == 0 && !notes.is_empty() {
            (tr(T::NothingIndexed).to_string(), notes.join("\n"))
        } else if rs.entries == 0 {
            (tr(T::NoDrives).to_string(), String::new())
        } else {
            (
                tr(T::NoResults).to_string(),
                fill(tr(T::NothingMatches), &[("n", &thousands(rs.entries))]),
            )
        };
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.3).max(20.0));
            paint_magnifier(ui, 40.0, p.text_faint);
            ui.add_space(12.0);
            ui.label(RichText::new(title).size(20.0).color(p.text).strong());
            if !detail.is_empty() {
                ui.add_space(4.0);
                ui.label(RichText::new(detail).color(p.text_dim));
            }
        });
    }

    fn startup_mode_synthetic(&self) -> bool {
        self.backend
            .statuses()
            .iter()
            .any(|(_, s)| *s == VolStatus::Synthetic)
    }

    fn table(&mut self, ui: &mut egui::Ui, rs: &Arc<ResultSet>) -> Option<Action> {
        let n = rs.hits.len();
        let row_h = theme::ROW_HEIGHT;
        let p = *theme::palette(ui.visuals().dark_mode);
        // Text formats: names in the normal text colour (folders brighter),
        // the folder column and metadata dimmer, matches in an accent colour.
        let font = TextStyle::Body.resolve(ui.style());
        let fmt = |color: Color32| TextFormat {
            font_id: font.clone(),
            color,
            ..TextFormat::default()
        };
        let name_fmt = fmt(p.text);
        let name_dir_fmt = fmt(p.text_strong);
        let path_fmt = fmt(p.text_dim);
        // Matches sit on a small rounded tag.
        let hi_fmt = TextFormat {
            background: p.match_bg,
            background_corner_radius: CornerRadius::same(3),
            ..fmt(p.match_text)
        };
        // In the folder column, colour only: tags on every row were too busy.
        let hi_path_fmt = fmt(p.match_path);
        let dim_fmt = fmt(p.text_dim);
        let faint_fmt = fmt(p.text_faint);
        let needles = self.needles.clone();
        let version = self.backend.data_version();
        let mut action = None;
        let mut clicked: Option<usize> = None;

        // Name takes about 45% of the list, Path the rest.
        let width = ui.available_width();
        let name_w = ((width - 250.0) * 0.5).clamp(200.0, 520.0);
        let mut builder = TableBuilder::new(ui)
            .striped(false)
            .resizable(true)
            .sense(Sense::click())
            .cell_layout(egui::Layout::left_to_right(Align::Center))
            .column(Column::initial(name_w).at_least(100.0).clip(true))
            .column(Column::remainder().at_least(140.0).clip(true))
            .column(Column::initial(84.0).at_least(56.0))
            .column(Column::initial(136.0).at_least(90.0))
            .min_scrolled_height(0.0);
        // The table remembers its column widths, so after the window (or a
        // side pane) changes size the columns are laid out again to fill it.
        if (width - self.table_width).abs() > 0.5 {
            self.table_width = width;
            builder.reset();
        }
        if self.scroll_to_selected {
            if let Some(s) = self.selected {
                builder = builder.scroll_to_row(s, None);
            }
            self.scroll_to_selected = false;
        }
        let selected = self.selected;
        let mut sort_clicks: Vec<SortCol> = Vec::new();
        let sort = self.sort;
        let descending = self.descending;
        let meta = &mut self.meta;
        let icons = &mut self.icons;
        let mut path = String::new();
        let mut size = String::new();
        let decimal_comma = i18n::lang().decimal_separator() == ',';

        builder
            .header(32.0, |mut header| {
                for (col, title, right) in [
                    (Some(SortCol::Name), tr(T::ColName), false),
                    (Some(SortCol::Path), tr(T::ColPath), false),
                    (None, tr(T::Size), true),
                    (None, tr(T::ColModified), false),
                ] {
                    header.col(|ui| match col {
                        Some(c) => {
                            let arrow = match (sort == c, descending) {
                                (true, false) => "  ↑",
                                (true, true) => "  ↓",
                                _ => "",
                            };
                            let color = if sort == c { p.text } else { p.text_dim };
                            let r = ui.add(
                                egui::Button::new(
                                    RichText::new(format!("{title}{arrow}"))
                                        .color(color)
                                        .size(12.0),
                                )
                                .frame(false),
                            );
                            if r.clicked() {
                                sort_clicks.push(c);
                            }
                        }
                        None => {
                            let tip = tr(T::SizeDateTip);
                            if right {
                                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(RichText::new(title).color(p.text_dim).size(12.0))
                                        .on_hover_text(tip);
                                });
                            } else {
                                ui.label(RichText::new(title).color(p.text_dim).size(12.0))
                                    .on_hover_text(tip);
                            }
                        }
                    });
                }
            })
            .body(|body| {
                body.rows(row_h, n, |mut row| {
                    let r = row.index();
                    let hi = if descending { n - 1 - r } else { r };
                    let Some(hit) = rs.hits.get(hi) else { return };
                    let Some(snap) = rs.snaps.get(hit.volume) else {
                        return;
                    };
                    path.clear();
                    snap.path_into(hit.idx, &mut path);
                    let is_dir = snap.is_dir(hit.idx);
                    let (folder, name) = match path.rfind('\\') {
                        Some(k) if k + 1 < path.len() => (&path[..k], &path[k + 1..]),
                        _ => ("", path.as_str()),
                    };
                    row.set_selected(selected == Some(r));
                    let is_selected = selected == Some(r);
                    row.col(|ui| {
                        if is_selected {
                            // Accent bar at the left edge of the selected row.
                            let cell = ui.max_rect();
                            let bar = Rect::from_min_max(
                                Pos2::new(cell.left() - 8.0, cell.center().y - 8.0),
                                Pos2::new(cell.left() - 5.0, cell.center().y + 8.0),
                            );
                            ui.painter().with_clip_rect(bar).rect_filled(
                                bar,
                                CornerRadius::same(2),
                                p.accent,
                            );
                        }
                        let tex = icons.get(is_dir, name, &path, IconPx::S16).map(|t| t.0);
                        paint_icon(ui, is_dir, row_h, &p, tex);
                        let base = if is_dir { &name_dir_fmt } else { &name_fmt };
                        let job = highlight::job(name, &needles.name, base, &hi_fmt);
                        ui.add(Label::new(job).truncate().selectable(false));
                    });
                    row.col(|ui| {
                        let job = highlight::job(folder, &needles.path, &path_fmt, &hi_path_fmt);
                        ui.add(Label::new(job).truncate().selectable(false));
                    });
                    let attrs = meta.get(&path, version);
                    row.col(|ui| {
                        if let Some(a) = attrs.filter(|_| !is_dir) {
                            size.clear();
                            format_size(a.size, &mut size);
                            if decimal_comma {
                                size = size.replace('.', ",");
                            }
                            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                let (num, unit) =
                                    size.rsplit_once(' ').unwrap_or((size.as_str(), ""));
                                let mut job = egui::text::LayoutJob::default();
                                job.append(num, 0.0, dim_fmt.clone());
                                job.append(unit, 4.0, faint_fmt.clone());
                                ui.add(Label::new(job).selectable(false));
                            });
                        }
                    });
                    row.col(|ui| {
                        if let Some(t) = attrs.and_then(|a| a.modified) {
                            use std::fmt::Write as _;
                            size.clear();
                            let _ = write!(size, "{:04}-{:02}-{:02}", t.year, t.month, t.day);
                            let mut job = egui::text::LayoutJob::default();
                            job.append(&size, 0.0, dim_fmt.clone());
                            size.clear();
                            let _ = write!(size, "{:02}:{:02}", t.hour, t.minute);
                            job.append(&size, 8.0, faint_fmt.clone());
                            ui.add(Label::new(job).selectable(false));
                        }
                    });
                    let resp = row.response();
                    if resp.double_clicked() {
                        action = Some(Action::Open(path.clone()));
                    }
                    if resp.clicked() || resp.double_clicked() || resp.secondary_clicked() {
                        clicked = Some(r);
                    }
                    resp.context_menu(|ui| {
                        if ui.button(tr(T::Open)).clicked() {
                            action = Some(Action::Open(path.clone()));
                            ui.close();
                        }
                        if ui.button(tr(T::OpenContaining)).clicked() {
                            action = Some(Action::Reveal(path.clone()));
                            ui.close();
                        }
                        ui.separator();
                        if ui.button(tr(T::CopyFullPath)).clicked() {
                            action = Some(Action::Copy(path.clone(), T::CopiedPath));
                            ui.close();
                        }
                        if ui.button(tr(T::CopyName)).clicked() {
                            action = Some(Action::Copy(name.to_string(), T::CopiedName));
                            ui.close();
                        }
                    });
                });
            });

        for c in sort_clicks {
            if self.sort == c {
                self.descending = !self.descending;
            } else {
                self.sort = c;
                self.descending = false;
            }
            self.selected = None;
        }
        if let Some(r) = clicked {
            self.selected = Some(r);
            self.focus_search = true;
        }
        action
    }

    /// The View button at the right of the tabs row, with the six layouts.
    fn view_toggle(&mut self, ui: &mut egui::Ui, p: &theme::Palette) {
        let current = self.settings.view;
        let b = ui
            .add(egui::Button::new("").min_size(Vec2::new(30.0, 24.0)))
            .on_hover_text(tr(T::View));
        if matches!(current, View::List | View::Details) {
            paint_list_glyph(ui, b.rect.center(), p.text);
        } else {
            paint_grid_glyph(ui, b.rect.center(), p.text);
        }
        let mut pick = None;
        egui::Popup::menu(&b).show(|ui| {
            ui.set_min_width(170.0);
            ui.spacing_mut().interact_size.y = 24.0;
            for view in View::ALL {
                if ui.radio(view == current, tr(view_text(view))).clicked() {
                    pick = Some(view);
                }
            }
        });
        if let Some(view) = pick.filter(|v| *v != current) {
            self.settings.view = view;
            crate::settings::save(&self.settings);
            // The new layout starts from the selected item.
            self.grid_scroll = 0.0;
            self.grid_view_h = 0.0;
            self.scroll_to_selected = true;
            self.focus_search = true;
        }
    }

    /// Results as tiles: an icon with the name under it (or beside it for
    /// the small sizes). Tiles fill rows and scroll down, except in the List
    /// layout, which fills columns and scrolls sideways as Explorer does.
    /// Only the tiles on screen are laid out.
    fn tiles(&mut self, ui: &mut egui::Ui, rs: &Arc<ResultSet>, lay: TileLayout) -> Option<Action> {
        let n = rs.hits.len();
        let p = *theme::palette(ui.visuals().dark_mode);
        let font = TextStyle::Body.resolve(ui.style());
        let fmt = |color: Color32| TextFormat {
            font_id: font.clone(),
            color,
            ..TextFormat::default()
        };
        let name_fmt = fmt(p.text);
        let name_dir_fmt = fmt(p.text_strong);
        let hi_fmt = TextFormat {
            background: p.match_bg,
            background_corner_radius: CornerRadius::same(3),
            ..fmt(p.match_text)
        };
        let selected_bg = ui.visuals().selection.bg_fill;

        // A line is a row of tiles, or a column in the List layout. Room is
        // left for the scroll bar; rows stretch their tiles to fill the width.
        let sideways = lay.columns;
        let avail = ui.available_size();
        let (per_line, cell) = if sideways {
            let height = (avail.y - 14.0).max(lay.cell.y);
            (((height / lay.cell.y) as usize).max(1), lay.cell)
        } else {
            let width = (avail.x - 14.0).max(lay.cell.x);
            let cols = ((width / lay.cell.x) as usize).max(1);
            (cols, Vec2::new(width / cols as f32, lay.cell.y))
        };
        let lines = n.div_ceil(per_line);
        let extent = if sideways { cell.x } else { cell.y };
        self.grid_cols = per_line;
        self.grid_page = per_line * ((self.grid_view_h / extent) as usize).max(1);

        let mut area = if sideways {
            egui::ScrollArea::horizontal()
        } else {
            egui::ScrollArea::vertical()
        }
        .id_salt(("result-tiles", sideways))
        .auto_shrink(false);
        if self.scroll_to_selected {
            if let Some(s) = self.selected {
                let start = (s / per_line) as f32 * extent;
                let view = self.grid_view_h;
                let mut off = self.grid_scroll;
                if start < off || view <= 0.0 {
                    off = start;
                } else if start + extent > off + view {
                    off = start + extent - view;
                }
                area = if sideways {
                    area.horizontal_scroll_offset(off.max(0.0))
                } else {
                    area.vertical_scroll_offset(off.max(0.0))
                };
            }
            self.scroll_to_selected = false;
        }

        let selected = self.selected;
        let descending = self.descending;
        let needles = self.needles.clone();
        let icons = &mut self.icons;
        let icon_pt = lay.px.points();
        let mut action = None;
        let mut clicked: Option<usize> = None;
        let mut path = String::new();

        let out = ui
            .scope(|ui| {
                ui.spacing_mut().item_spacing = Vec2::ZERO;
                // The mouse wheel scrolls the List layout sideways.
                ui.style_mut().always_scroll_the_only_direction = true;
                area.show_viewport(ui, |ui, viewport| {
                    let along = lines as f32 * extent;
                    if sideways {
                        ui.set_width(along);
                        ui.set_height(per_line as f32 * cell.y);
                    } else {
                        ui.set_height(along);
                        ui.set_width(per_line as f32 * cell.x);
                    }
                    let origin = ui.min_rect().min;
                    let (from, to) = if sideways {
                        (viewport.min.x, viewport.max.x)
                    } else {
                        (viewport.min.y, viewport.max.y)
                    };
                    let first = (from / extent).floor().max(0.0) as usize;
                    let last = ((to / extent).ceil().max(0.0) as usize).min(lines);
                    for line in first..last {
                        for k in 0..per_line {
                            let i = line * per_line + k;
                            if i >= n {
                                break;
                            }
                            let hi = if descending { n - 1 - i } else { i };
                            let Some(hit) = rs.hits.get(hi) else { break };
                            let Some(snap) = rs.snaps.get(hit.volume) else {
                                continue;
                            };
                            path.clear();
                            snap.path_into(hit.idx, &mut path);
                            let is_dir = snap.is_dir(hit.idx);
                            let name = match path.rfind('\\') {
                                Some(k) if k + 1 < path.len() => &path[k + 1..],
                                _ => path.as_str(),
                            };
                            let at = if sideways {
                                Vec2::new(line as f32 * cell.x, k as f32 * cell.y)
                            } else {
                                Vec2::new(k as f32 * cell.x, line as f32 * cell.y)
                            };
                            let tile = Rect::from_min_size(origin + at, cell)
                                .shrink(if lay.beside { 1.0 } else { 3.0 });
                            let resp = ui.interact(
                                tile,
                                ui.scope_id().with(("result-tile", i)),
                                Sense::click(),
                            );
                            let bg = if selected == Some(i) {
                                selected_bg
                            } else if resp.hovered() {
                                p.hover
                            } else {
                                Color32::TRANSPARENT
                            };
                            ui.painter()
                                .rect_filled(tile, CornerRadius::same(theme::RADIUS), bg);

                            let icon_c = if lay.beside {
                                Pos2::new(tile.left() + 14.0, tile.center().y)
                            } else {
                                Pos2::new(tile.center().x, tile.top() + 8.0 + icon_pt / 2.0)
                            };
                            match icons.get(is_dir, name, &path, lay.px) {
                                Some((tex, side)) => egui::Image::new((tex, Vec2::splat(side)))
                                    .paint_at(
                                        ui,
                                        Rect::from_center_size(icon_c, Vec2::splat(side)),
                                    ),
                                None => {
                                    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(
                                        Rect::from_center_size(icon_c, Vec2::new(18.0, 24.0)),
                                    ));
                                    paint_icon(&mut child, is_dir, 24.0, &p, None);
                                }
                            }

                            let base = if is_dir { &name_dir_fmt } else { &name_fmt };
                            let mut job = highlight::job(name, &needles.name, base, &hi_fmt);
                            job.wrap.break_anywhere = true;
                            let text_at = if lay.beside {
                                job.wrap.max_width = tile.width() - 34.0;
                                job.wrap.max_rows = 1;
                                None
                            } else {
                                job.wrap.max_width = tile.width() - 10.0;
                                job.wrap.max_rows = 2;
                                job.halign = Align::Center;
                                Some(Pos2::new(tile.center().x, tile.top() + icon_pt + 14.0))
                            };
                            let galley = ui.fonts_mut(|f| f.layout_job(job));
                            let text_at = text_at.unwrap_or_else(|| {
                                Pos2::new(
                                    tile.left() + 28.0,
                                    tile.center().y - galley.size().y / 2.0,
                                )
                            });
                            ui.painter()
                                .with_clip_rect(tile.intersect(ui.clip_rect()))
                                .galley(text_at, galley, p.text);

                            let resp = resp.on_hover_ui(|ui| {
                                ui.label(path.as_str());
                            });
                            if resp.double_clicked() {
                                action = Some(Action::Open(path.clone()));
                            }
                            if resp.clicked() || resp.double_clicked() || resp.secondary_clicked() {
                                clicked = Some(i);
                            }
                            resp.context_menu(|ui| {
                                if ui.button(tr(T::Open)).clicked() {
                                    action = Some(Action::Open(path.clone()));
                                    ui.close();
                                }
                                if ui.button(tr(T::OpenContaining)).clicked() {
                                    action = Some(Action::Reveal(path.clone()));
                                    ui.close();
                                }
                                ui.separator();
                                if ui.button(tr(T::CopyFullPath)).clicked() {
                                    action = Some(Action::Copy(path.clone(), T::CopiedPath));
                                    ui.close();
                                }
                                if ui.button(tr(T::CopyName)).clicked() {
                                    action = Some(Action::Copy(name.to_string(), T::CopiedName));
                                    ui.close();
                                }
                            });
                        }
                    }
                })
            })
            .inner;
        let offset = out.state.clamped_offset();
        let shown = out.inner_rect.size();
        (self.grid_scroll, self.grid_view_h) = if sideways {
            (offset.x, shown.x)
        } else {
            (offset.y, shown.y)
        };

        // Clicking a tile leaves the keys with the tiles (arrows move the
        // selection both ways); Esc or a click returns them to the search box.
        if let Some(i) = clicked {
            self.selected = Some(i);
        }
        action
    }
}

/// How one tile layout is drawn.
#[derive(Clone, Copy)]
struct TileLayout {
    /// Smallest tile (rows stretch it to fill the width).
    cell: Vec2,
    px: IconPx,
    /// Name beside the icon on one line, instead of under it on two.
    beside: bool,
    /// Fill columns and scroll sideways (the List layout).
    columns: bool,
}

/// The tile layout of `view`; `None` for Details, which is the table.
fn tile_layout(view: View) -> Option<TileLayout> {
    let under = |px: IconPx, width: f32| TileLayout {
        cell: Vec2::new(width, px.points() + 58.0),
        px,
        beside: false,
        columns: false,
    };
    let beside = |width: f32, height: f32, columns: bool| TileLayout {
        cell: Vec2::new(width, height),
        px: IconPx::S16,
        beside: true,
        columns,
    };
    match view {
        View::ExtraLarge => Some(under(IconPx::S256, 280.0)),
        View::Large => Some(under(IconPx::S96, 132.0)),
        View::Medium => Some(under(IconPx::S48, 116.0)),
        View::Small => Some(beside(230.0, 26.0, false)),
        View::List => Some(beside(260.0, 24.0, true)),
        View::Details => None,
    }
}

fn view_text(view: View) -> T {
    match view {
        View::ExtraLarge => T::ViewExtraLarge,
        View::Large => T::ViewLarge,
        View::Medium => T::ViewMedium,
        View::Small => T::ViewSmall,
        View::List => T::ViewList,
        View::Details => T::ViewDetails,
    }
}

impl eframe::App for App {
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw: &mut egui::RawInput) {
        if let Some(b) = &mut self.bench {
            b.inject(raw);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let t0 = Instant::now();
        let ctx = ui.ctx().clone();
        self.meta.receive();
        self.icons.receive(&ctx);
        let rs = self.backend.results();

        // The same query re-run after files changed: keep the selection on
        // the same file. If it moved, follow it nearby; if it is gone, select
        // nothing, so Enter cannot open a different file than the one shown
        // selected a moment ago.
        let rs_addr = Arc::as_ptr(&rs) as usize;
        if rs_addr != self.last_results && rs.request_id == self.shown_request {
            if let (Some(row), Some(want)) = (self.selected, self.selected_path.clone()) {
                let same = |r: usize| self.row_path(&rs, r).as_deref() == Some(want.as_str());
                if !same(row) {
                    let near = row.saturating_sub(64)..(row + 64).min(rs.hits.len());
                    let found = near.into_iter().find(|&r| same(r));
                    self.selected = found;
                }
            }
        }
        self.last_results = rs_addr;

        // Selection follows the query: a new request resets it.
        if rs.request_id != self.shown_request {
            if rs.request_id == self.last_request && rs.error.is_none() {
                self.selected = if rs.hits.is_empty() { None } else { Some(0) };
                // A new query starts at the top, wherever the last one was scrolled.
                self.scroll_to_selected = true;
            }
            self.shown_request = rs.request_id;
        }
        if let Some(s) = self.selected {
            if s >= rs.hits.len() {
                self.selected = rs.hits.len().checked_sub(1);
            }
        }

        let dark = ui.visuals().dark_mode;
        if self.title_dark != Some(dark) {
            self.title_dark = Some(dark);
            theme::sync_title_bar(&ctx, dark);
        }
        let p = *theme::palette(dark);
        let page = if self.settings.view != View::Details {
            self.grid_page.max(1)
        } else {
            ((ui.available_height() - 150.0) / theme::ROW_HEIGHT).max(1.0) as usize
        };
        let key_action = self.keyboard(&ctx, &rs, page);

        let width = ui.available_width();
        egui::Panel::top("search")
            .show_separator_line(false)
            .frame(
                egui::Frame::new()
                    .fill(p.bg)
                    .inner_margin(Margin::symmetric(12, 8)),
            )
            .show(ui, |ui| self.top_bar(ui));
        egui::Panel::bottom("status")
            .show_separator_line(false)
            .frame(
                egui::Frame::new()
                    .fill(p.bg)
                    .inner_margin(Margin::symmetric(14, 5)),
            )
            .show(ui, |ui| self.status_bar(ui, &rs));
        // The side panes give way to the list in a narrow window.
        let show_nav = width >= 760.0;
        let show_details = width >= 1040.0;
        if show_nav {
            egui::Panel::left("nav")
                .exact_size(216.0)
                .resizable(false)
                .show_separator_line(false)
                .frame(
                    egui::Frame::new()
                        .fill(p.bg)
                        .inner_margin(Margin::symmetric(8, 0)),
                )
                .show(ui, |ui| self.nav(ui, &p));
        }
        let mut details_action = None;
        if show_details {
            egui::Panel::right("details")
                .exact_size(272.0)
                .resizable(false)
                .show_separator_line(false)
                .frame(
                    egui::Frame::new()
                        .fill(p.bg)
                        .inner_margin(Margin::symmetric(16, 0)),
                )
                .show(ui, |ui| details_action = self.details(ui, &rs, &p));
        }
        let mut table_action = None;
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(p.bg).inner_margin(Margin {
                left: if show_nav { 0 } else { 8 },
                right: if show_details { 0 } else { 8 },
                top: 0,
                bottom: 0,
            }))
            .show(ui, |ui| {
                // The content card: white (or dark grey) on the window grey.
                egui::Frame::new()
                    .fill(p.card)
                    .stroke(Stroke::new(1.0, p.separator))
                    .corner_radius(CornerRadius {
                        nw: theme::CARD_RADIUS,
                        ne: theme::CARD_RADIUS,
                        sw: 0,
                        se: 0,
                    })
                    .inner_margin(Margin {
                        left: 4,
                        right: 4,
                        top: 2,
                        bottom: 0,
                    })
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.set_min_height(ui.available_height());
                        self.tabs_row(ui, &rs, &p);
                        if rs.hits.is_empty() && rs.error.is_none() {
                            self.empty_state(ui, &rs, &p);
                        } else {
                            table_action = match tile_layout(self.settings.view) {
                                Some(lay) => self.tiles(ui, &rs, lay),
                                None => self.table(ui, &rs),
                            };
                        }
                    });
            });

        let submitted = self.submit_if_changed();
        for a in key_action
            .into_iter()
            .chain(table_action)
            .chain(details_action)
        {
            self.run(a, &ctx);
        }

        if self.selected_key != (rs_addr, self.selected) {
            self.selected_key = (rs_addr, self.selected);
            self.selected_path = self.selected.and_then(|r| self.row_path(&rs, r));
        }
        if self.exit_when_ready && self.backend.startup_done() {
            tracing::info!(
                ready_ms = self.backend.ready_after().map(|d| d.as_millis()),
                "ready; exiting"
            );
            self.exit_when_ready = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        let ui_ms = t0.elapsed().as_secs_f32() * 1000.0;
        self.stats.record(ui_ms);
        if let Some(b) = &mut self.bench {
            if self.backend.startup_done() && rs.request_id > 0 {
                b.arm();
            }
            b.frame(ui_ms, frame.info().cpu_usage, submitted, rs.request_id);
            if let Some(name) = b.shot_due.take() {
                let path = b.shot_path(name);
                tracing::info!(file = %path.display(), "capture requested");
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(
                    egui::ScreenshotCallback::new(move |img| {
                        tracing::info!(file = %path.display(), w = img.width(), "capture received");
                        if let Err(e) = crate::bench::write_bmp(&path, &img) {
                            tracing::error!(file = %path.display(), error = %e, "capture not saved");
                        }
                    }),
                ));
            }
            ctx.request_repaint();
            if b.done {
                let mem = fastfind_ntfs::process_memory();
                let extra = format!(
                    "entries {}, volumes {}, elevated {}, working set {} MiB (peak {} MiB), private {} MiB",
                    thousands(rs.entries),
                    rs.snaps.len(),
                    self.backend.elevated,
                    mem.working_set >> 20,
                    mem.peak_working_set >> 20,
                    mem.private_bytes >> 20
                );
                let report = b.report(self.backend.ready_after(), &extra);
                tracing::info!("{report}");
                self.bench = None;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        if self
            .message
            .as_ref()
            .is_some_and(|(_, at, _)| at.elapsed() < Duration::from_secs(5))
        {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
        let _ = self.started;
    }

    fn on_exit(&mut self) {
        self.backend.shutdown();
    }
}

/// Colour of a status chip's dot.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tone {
    Ok,
    Info,
    Busy,
    Warn,
    Error,
}

fn describe(st: &VolStatus) -> (String, String, Tone) {
    match st {
        VolStatus::LiveWalk => (
            tr(T::VsWalked).to_string(),
            tr(T::VsWalkedTip).into(),
            Tone::Info,
        ),
        VolStatus::Live => (tr(T::VsLive).to_string(), tr(T::VsLiveTip).into(), Tone::Ok),
        VolStatus::CatchingUp => (
            tr(T::VsCatchingUp).to_string(),
            tr(T::VsCatchingUpTip).into(),
            Tone::Busy,
        ),
        VolStatus::Scanning => (
            tr(T::VsIndexing).to_string(),
            tr(T::VsIndexingTip).into(),
            Tone::Busy,
        ),
        VolStatus::Synthetic => (
            "synthetic".to_string(),
            "Generated test data".into(),
            Tone::Info,
        ),
        VolStatus::Saved { indexed_at_unix } => (
            fill(tr(T::VsSaved), &[("age", &age(*indexed_at_unix))]),
            tr(T::VsSavedTip).into(),
            Tone::Warn,
        ),
        VolStatus::Failed(e) => (tr(T::VsFailed).to_string(), e.clone(), Tone::Error),
    }
}

fn age(unix: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let s = now.saturating_sub(unix);
    match s {
        0..=119 => tr(T::JustNow).into(),
        120..=7199 => fill(tr(T::MinAgo), &[("n", &(s / 60).to_string())]),
        7200..=172_799 => fill(tr(T::HoursAgo), &[("n", &(s / 3600).to_string())]),
        _ => fill(tr(T::DaysAgo), &[("n", &(s / 86_400).to_string())]),
    }
}

/// `n` with the digit grouping of the language in use.
fn thousands(n: usize) -> String {
    i18n::number(n)
}

/// A magnifier glyph (circle and handle) of the given size.
fn paint_magnifier(ui: &mut egui::Ui, size: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let stroke = Stroke::new(1.8, color);
    let r = size * 0.32;
    let c = rect.center() - Vec2::splat(size * 0.08);
    ui.painter().circle_stroke(c, r, stroke);
    let d = std::f32::consts::FRAC_1_SQRT_2;
    ui.painter().line_segment(
        [c + Vec2::splat(r * d), c + Vec2::splat(r * d + size * 0.28)],
        Stroke::new(2.2, color),
    );
}

/// A small folder or file glyph at the start of the Name cell.
fn paint_icon(
    ui: &mut egui::Ui,
    is_dir: bool,
    row_h: f32,
    p: &theme::Palette,
    shell: Option<egui::TextureId>,
) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(18.0, row_h), Sense::hover());
    let c = rect.center();
    if let Some(tex) = shell {
        egui::Image::new((tex, Vec2::splat(16.0)))
            .paint_at(ui, Rect::from_center_size(c, Vec2::splat(16.0)));
        return;
    }
    let painter = ui.painter();
    if is_dir {
        let body = Rect::from_center_size(c + Vec2::new(0.0, 1.0), Vec2::new(15.0, 11.0));
        let tab = Rect::from_min_size(body.min - Vec2::new(0.0, 2.5), Vec2::new(6.5, 4.0));
        painter.rect_filled(tab, CornerRadius::same(1), p.folder);
        painter.rect_filled(body, CornerRadius::same(2), p.folder);
        let lip = Rect::from_min_max(body.min + Vec2::new(0.0, 2.5), body.max);
        painter.rect_filled(lip, CornerRadius::same(2), p.folder.gamma_multiply(1.12));
    } else {
        let page = Rect::from_center_size(c, Vec2::new(11.0, 14.0));
        let stroke = Stroke::new(1.2, p.file);
        painter.rect_stroke(page, CornerRadius::same(2), stroke, StrokeKind::Inside);
        let fold = Pos2::new(page.max.x - 4.0, page.min.y + 4.0);
        painter.line_segment([Pos2::new(page.max.x - 4.0, page.min.y), fold], stroke);
        painter.line_segment([fold, Pos2::new(page.max.x, page.min.y + 4.0)], stroke);
    }
}

/// Three lines with a dot before each (list view).
fn paint_list_glyph(ui: &egui::Ui, c: Pos2, color: Color32) {
    let painter = ui.painter();
    for dy in [-5.0, 0.0, 5.0] {
        let y = c.y + dy;
        painter.circle_filled(Pos2::new(c.x - 6.0, y), 1.2, color);
        painter.line_segment(
            [Pos2::new(c.x - 3.0, y), Pos2::new(c.x + 7.0, y)],
            Stroke::new(1.4, color),
        );
    }
}

/// Four squares (grid view).
fn paint_grid_glyph(ui: &egui::Ui, c: Pos2, color: Color32) {
    let painter = ui.painter();
    for (dx, dy) in [(-3.5, -3.5), (3.5, -3.5), (-3.5, 3.5), (3.5, 3.5)] {
        let r = Rect::from_center_size(c + Vec2::new(dx, dy), Vec2::splat(5.5));
        painter.rect_stroke(
            r,
            CornerRadius::same(1),
            Stroke::new(1.3, color),
            StrokeKind::Inside,
        );
    }
}

/// Sun glyph (switch to the light theme).
/// The translation for the Windows display language, or English.
fn windows_language() -> Lang {
    Lang::from_langid(fastfind_ntfs::ui_language_id()).unwrap_or(Lang::En)
}

/// A gear: a ring with eight teeth.
fn paint_gear(ui: &egui::Ui, c: Pos2, color: Color32) {
    let painter = ui.painter();
    let stroke = Stroke::new(1.5, color);
    painter.circle_stroke(c, 4.2, stroke);
    for i in 0..8 {
        let a = i as f32 * std::f32::consts::TAU / 8.0;
        let dir = Vec2::new(a.cos(), a.sin());
        painter.line_segment([c + dir * 5.6, c + dir * 8.0], Stroke::new(2.4, color));
    }
}

fn paint_sun(ui: &egui::Ui, c: Pos2, color: Color32) {
    let painter = ui.painter();
    painter.circle_filled(c, 3.6, color);
    for i in 0..8 {
        let a = i as f32 * std::f32::consts::FRAC_PI_4;
        let d = Vec2::new(a.cos(), a.sin());
        painter.line_segment([c + d * 6.0, c + d * 8.5], Stroke::new(1.6, color));
    }
}

/// Crescent moon glyph (switch to the dark theme): a disc with an offset
/// disc of the background colour cut out of it.
fn paint_moon(ui: &egui::Ui, c: Pos2, color: Color32, bg: Color32) {
    let painter = ui.painter();
    painter.circle_filled(c, 7.0, color);
    painter.circle_filled(c + Vec2::new(3.6, -2.6), 6.0, bg);
}

/// A small keyboard-key label ("Enter") for the status bar hints.
fn key_cap(ui: &mut egui::Ui, p: &theme::Palette, key: &str) {
    let galley = ui.painter().layout_no_wrap(
        key.to_string(),
        egui::FontId::proportional(11.0),
        p.text_dim,
    );
    let size = Vec2::new(galley.size().x + 10.0, 18.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(4),
        p.card,
        Stroke::new(1.0, p.separator),
        StrokeKind::Inside,
    );
    painter.galley(rect.center() - galley.size() / 2.0, galley, p.text_dim);
}

/// Filter tabs above the list.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    All,
    Folders,
    Documents,
    Pictures,
    Code,
}

impl Tab {
    const ALL: [(Tab, T); 5] = [
        (Tab::All, T::TabAll),
        (Tab::Folders, T::TabFolders),
        (Tab::Documents, T::TabDocuments),
        (Tab::Pictures, T::TabPictures),
        (Tab::Code, T::TabCode),
    ];

    /// The query term this tab adds.
    fn filter(self) -> Option<&'static str> {
        match self {
            Tab::All => None,
            Tab::Folders => Some("folder:"),
            Tab::Documents => {
                Some("ext:doc;docx;pdf;txt;md;rtf;odt;xls;xlsx;csv;ppt;pptx;one;epub")
            }
            Tab::Pictures => {
                Some("ext:jpg;jpeg;png;gif;bmp;svg;webp;tif;tiff;heic;ico;psd;raw")
            }
            Tab::Code => Some(
                "ext:rs;py;js;ts;tsx;jsx;c;h;cpp;hpp;cs;java;go;rb;php;html;css;scss;json;toml;yaml;yml;xml;sql;sh;ps1;bat",
            ),
        }
    }
}

/// The query sent to the engine: what was typed, narrowed by the tab.
fn effective_query(typed: &str, tab: Tab) -> String {
    match tab.filter() {
        None => typed.to_string(),
        Some(f) if typed.trim().is_empty() => f.to_string(),
        Some(f) => format!("( {typed} ) {f}"),
    }
}

fn tone_color(p: &theme::Palette, tone: Tone) -> Color32 {
    match tone {
        Tone::Ok => p.ok,
        Tone::Info => p.info,
        Tone::Busy => p.text_faint,
        Tone::Warn => p.warn,
        Tone::Error => p.error,
    }
}

/// One entry of the drive list: glyph, title, state line, and the Windows
/// selection pill when picked.
fn nav_item(
    ui: &mut egui::Ui,
    p: &theme::Palette,
    selected: bool,
    title: &str,
    sub: &str,
    dot: Option<Color32>,
) -> egui::Response {
    let size = Vec2::new(ui.available_width(), 48.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let painter = ui.painter();
    if selected || resp.hovered() {
        painter.rect_filled(rect, CornerRadius::same(theme::RADIUS), p.hover_bg);
    }
    let mid = rect.center().y;
    if selected {
        painter.rect_filled(
            Rect::from_min_max(
                Pos2::new(rect.left(), mid - 8.0),
                Pos2::new(rect.left() + 3.0, mid + 8.0),
            ),
            CornerRadius::same(2),
            p.accent,
        );
    }
    let glyph = Pos2::new(rect.left() + 24.0, mid);
    painter.rect_stroke(
        Rect::from_center_size(glyph, Vec2::new(18.0, 11.0)),
        CornerRadius::same(2),
        Stroke::new(1.2, p.text),
        StrokeKind::Inside,
    );
    painter.circle_filled(glyph + Vec2::new(5.0, 0.0), 1.6, dot.unwrap_or(p.accent));
    let x = rect.left() + 44.0;
    painter.text(
        Pos2::new(x, mid - 8.0),
        egui::Align2::LEFT_CENTER,
        title,
        egui::FontId::proportional(14.0),
        p.text,
    );
    painter.text(
        Pos2::new(x, mid + 9.0),
        egui::Align2::LEFT_CENTER,
        sub,
        egui::FontId::proportional(12.0),
        p.text_dim,
    );
    resp
}

/// A filter tab: text with the accent underline when selected.
fn tab_button(
    ui: &mut egui::Ui,
    p: &theme::Palette,
    label: &str,
    selected: bool,
    enabled: bool,
) -> egui::Response {
    let color = if !enabled {
        p.text_faint
    } else if selected {
        p.text
    } else {
        p.text_dim
    };
    let galley =
        ui.painter()
            .layout_no_wrap(label.to_string(), egui::FontId::proportional(14.0), color);
    let size = Vec2::new(galley.size().x + 24.0, 38.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let painter = ui.painter();
    if enabled && resp.hovered() && !selected {
        painter.rect_filled(
            rect.shrink2(Vec2::new(0.0, 4.0)),
            CornerRadius::same(theme::RADIUS),
            p.hover,
        );
    }
    painter.galley(rect.center() - galley.size() / 2.0, galley, color);
    if selected {
        painter.rect_filled(
            Rect::from_min_max(
                Pos2::new(rect.center().x - 8.0, rect.bottom() - 5.0),
                Pos2::new(rect.center().x + 8.0, rect.bottom() - 2.0),
            ),
            CornerRadius::same(2),
            p.accent,
        );
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tabs_narrow_the_typed_query() {
        assert_eq!(effective_query("report", Tab::All), "report");
        assert_eq!(effective_query("  ", Tab::Folders), "folder:");
        assert_eq!(effective_query("a | b", Tab::Folders), "( a | b ) folder:");
        // Every tab's filter parses, alone and combined.
        for (tab, _) in Tab::ALL {
            for typed in ["", "report", "a | b !c", "*.rs"] {
                let q = effective_query(typed, tab);
                assert!(
                    fastfind_core::Query::parse(&q, Mode::Substring, false).is_ok(),
                    "{q}"
                );
            }
        }
    }
}
