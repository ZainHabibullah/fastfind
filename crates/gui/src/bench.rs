//! UI-thread frame timing, and a scripted typing run that measures it.
//!
//! `--bench-typing <report>` replays a fixed script of keystrokes through
//! egui's normal input path (`raw_input_hook`), so the search box, the
//! keyboard shortcuts and the table all run exactly as when a person types.
//! It records how long each frame spends on the UI thread, and for each
//! keystroke how long until its results are on screen, then writes a report
//! and closes the window.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{self, Event, Key, Modifiers};

/// Rolling UI-thread frame times, logged every few seconds.
pub struct FrameStats {
    recent: Vec<f32>,
    next: usize,
    last_log: Instant,
    frames_since_log: u32,
    worst_since_log: f32,
}

const WINDOW: usize = 240;
const LOG_EVERY: Duration = Duration::from_secs(10);

impl FrameStats {
    pub fn new() -> Self {
        Self {
            recent: Vec::with_capacity(WINDOW),
            next: 0,
            last_log: Instant::now(),
            frames_since_log: 0,
            worst_since_log: 0.0,
        }
    }

    pub fn record(&mut self, ms: f32) {
        if self.recent.len() < WINDOW {
            self.recent.push(ms);
        } else {
            self.recent[self.next] = ms;
            self.next = (self.next + 1) % WINDOW;
        }
        self.frames_since_log += 1;
        self.worst_since_log = self.worst_since_log.max(ms);
        if self.last_log.elapsed() >= LOG_EVERY {
            let (p50, _, max) = self.summary();
            tracing::debug!(
                frames = self.frames_since_log,
                worst_ms = self.worst_since_log,
                p50_ms = p50,
                window_max_ms = max,
                "ui frame time"
            );
            self.last_log = Instant::now();
            self.frames_since_log = 0;
            self.worst_since_log = 0.0;
        }
    }

    /// p50, p99 and max of the recent window, in ms.
    pub fn summary(&self) -> (f32, f32, f32) {
        let mut v = self.recent.clone();
        v.sort_by(f32::total_cmp);
        (
            pct(&v, 0.5),
            pct(&v, 0.99),
            v.last().copied().unwrap_or(0.0),
        )
    }
}

fn pct(sorted: &[f32], q: f64) -> f32 {
    if sorted.is_empty() {
        return 0.0;
    }
    sorted[((sorted.len() - 1) as f64 * q).round() as usize]
}

#[derive(Clone, Copy, Debug)]
enum Step {
    Type(char),
    Key(Key, Modifiers),
    /// Pause, in keystroke intervals.
    Pause(u32),
    /// Capture the window (with `--bench-shots`).
    Shot(&'static str),
    /// Pointer click at a window position (points); `true` = right button.
    Click(f32, f32, bool),
}

fn script() -> Vec<Step> {
    let mut s = Vec::new();
    let text = |s: &mut Vec<Step>, t: &str| s.extend(t.chars().map(Step::Type));
    let back = |s: &mut Vec<Step>, n: usize| {
        s.extend(std::iter::repeat_n(
            Step::Key(Key::Backspace, Modifiers::NONE),
            n,
        ))
    };
    let key = |s: &mut Vec<Step>, k: Key, m: Modifiers, n: usize| {
        s.extend(std::iter::repeat_n(Step::Key(k, m), n))
    };
    s.push(Step::Pause(10));
    text(&mut s, "report");
    s.push(Step::Pause(4));
    s.push(Step::Shot("report"));
    // Context menu on the third row, captured, then closed by a click on an
    // empty part of the status bar (never on a menu item: that would open a
    // file; never on the theme button: that would save a preference).
    s.push(Step::Click(420.0, 206.0, true));
    s.push(Step::Pause(3));
    s.push(Step::Shot("menu"));
    s.push(Step::Click(560.0, 748.0, false));
    // Filter tab and drive list: Folders, then back to All; drive C:, then
    // back to all drives.
    s.push(Step::Pause(2));
    s.push(Step::Click(301.0, 84.0, false));
    s.push(Step::Pause(4));
    s.push(Step::Shot("tab"));
    s.push(Step::Click(245.0, 84.0, false));
    s.push(Step::Click(100.0, 178.0, false));
    s.push(Step::Pause(4));
    s.push(Step::Shot("drive"));
    s.push(Step::Click(100.0, 128.0, false));
    s.push(Step::Pause(2));
    key(&mut s, Key::Escape, Modifiers::NONE, 1);
    back(&mut s, 6);
    text(&mut s, "e");
    s.push(Step::Pause(4));
    key(&mut s, Key::PageDown, Modifiers::NONE, 10);
    key(&mut s, Key::End, Modifiers::CTRL, 1);
    s.push(Step::Pause(2));
    s.push(Step::Shot("e-end"));
    key(&mut s, Key::ArrowUp, Modifiers::NONE, 5);
    key(&mut s, Key::Home, Modifiers::CTRL, 1);
    back(&mut s, 1);
    text(&mut s, r"windows\system32 ext:dll");
    s.push(Step::Pause(4));
    s.push(Step::Shot("system32"));
    key(&mut s, Key::Escape, Modifiers::NONE, 1);
    text(&mut s, "invoice | budget !tmp");
    s.push(Step::Pause(4));
    key(&mut s, Key::Escape, Modifiers::NONE, 1);
    text(&mut s, "*.rs");
    s.push(Step::Pause(4));
    key(&mut s, Key::Escape, Modifiers::NONE, 1);
    text(&mut s, r#"regex:"^c.*\.txt$""#);
    s.push(Step::Pause(4));
    key(&mut s, Key::Escape, Modifiers::NONE, 1);
    // Empty query = every entry: the largest result the table can get.
    s.push(Step::Pause(6));
    key(&mut s, Key::End, Modifiers::CTRL, 1);
    s.push(Step::Pause(4));
    text(&mut s, "folder:program");
    s.push(Step::Pause(4));
    s.push(Step::Shot("folders"));
    key(&mut s, Key::Escape, Modifiers::NONE, 1);
    // Last, because the first non-Latin character makes egui load a system
    // font on the UI thread; reported separately below.
    text(&mut s, "文档");
    s.push(Step::Pause(6));
    s.push(Step::Shot("cjk"));
    s.push(Step::Pause(2));
    s
}

struct Keystroke {
    at: Instant,
    frame_ms_until_shown: Option<f32>,
    request_id: Option<u64>,
    shown_after: Option<Duration>,
    label: String,
}

pub struct TypingBench {
    out: PathBuf,
    steps: Vec<Step>,
    pos: usize,
    interval: Duration,
    next_at: Option<Instant>,
    frames: Vec<f32>,
    /// (ui ms, keystrokes typed so far).
    ui_frames: Vec<(f32, usize)>,
    /// (cpu ms, keystrokes typed so far); cpu_usage reports the previous frame.
    cpu: Vec<(f32, usize)>,
    keystrokes: Vec<Keystroke>,
    started: Instant,
    process_started: Instant,
    first_frame_after: Option<Duration>,
    /// Capture the window at `Step::Shot`s.
    pub shots: bool,
    /// A capture due this frame (name).
    pub shot_due: Option<&'static str>,
    pub done: bool,
}

impl TypingBench {
    pub fn new(out: PathBuf, process_started: Instant) -> Self {
        Self {
            out,
            steps: script(),
            pos: 0,
            // 10 keys/s: fast typing.
            interval: Duration::from_millis(100),
            next_at: None,
            frames: Vec::new(),
            ui_frames: Vec::new(),
            cpu: Vec::new(),
            keystrokes: Vec::new(),
            started: Instant::now(),
            process_started,
            first_frame_after: None,
            shots: false,
            shot_due: None,
            done: false,
        }
    }

    /// Where capture `name` is saved: next to the report.
    pub fn shot_path(&self, name: &str) -> PathBuf {
        let stem = self
            .out
            .file_stem()
            .map_or_else(|| "bench".into(), |s| s.to_string_lossy().into_owned());
        self.out.with_file_name(format!("{stem}-{name}.bmp"))
    }

    /// Starts typing once the data is loaded.
    pub fn arm(&mut self) {
        if self.next_at.is_none() {
            self.next_at = Some(Instant::now() + self.interval);
            self.started = Instant::now();
        }
    }

    /// Injects the next keystroke when it is due.
    pub fn inject(&mut self, raw: &mut egui::RawInput) {
        let Some(at) = self.next_at else {
            return;
        };
        if self.done || Instant::now() < at || self.pos >= self.steps.len() {
            return;
        }
        let step = self.steps[self.pos];
        self.pos += 1;
        self.next_at = Some(at + self.interval);
        let label = match step {
            Step::Type(c) => {
                raw.events.push(Event::Text(c.to_string()));
                c.to_string()
            }
            Step::Key(k, m) => {
                for pressed in [true, false] {
                    raw.events.push(Event::Key {
                        key: k,
                        physical_key: None,
                        pressed,
                        repeat: false,
                        modifiers: m,
                    });
                }
                if m.ctrl {
                    format!("Ctrl+{k:?}")
                } else {
                    format!("{k:?}")
                }
            }
            Step::Pause(n) => {
                self.next_at = Some(at + self.interval * n);
                return;
            }
            Step::Click(x, y, right) => {
                let pos = egui::pos2(x, y);
                raw.events.push(Event::PointerMoved(pos));
                let button = if right {
                    egui::PointerButton::Secondary
                } else {
                    egui::PointerButton::Primary
                };
                for pressed in [true, false] {
                    raw.events.push(Event::PointerButton {
                        pos,
                        button,
                        pressed,
                        modifiers: Modifiers::NONE,
                    });
                }
                return;
            }
            Step::Shot(name) => {
                if self.shots {
                    self.shot_due = Some(name);
                }
                return;
            }
        };
        self.keystrokes.push(Keystroke {
            at: Instant::now(),
            frame_ms_until_shown: None,
            request_id: None,
            shown_after: None,
            label,
        });
    }

    /// Called once per frame, after the UI was built.
    /// `submitted`: request id sent this frame, if the query changed.
    /// `shown`: request id of the results drawn this frame.
    pub fn frame(&mut self, ui_ms: f32, cpu_ms: Option<f32>, submitted: Option<u64>, shown: u64) {
        if self.first_frame_after.is_none() {
            self.first_frame_after = Some(self.process_started.elapsed());
        }
        if self.next_at.is_none() {
            return;
        }
        self.frames.push(ui_ms);
        self.ui_frames.push((ui_ms, self.keystrokes.len()));
        if let Some(c) = cpu_ms {
            self.cpu.push((c * 1000.0, self.keystrokes.len()));
        }
        if let Some(k) = self.keystrokes.last_mut() {
            if k.request_id.is_none() && k.shown_after.is_none() {
                match submitted {
                    Some(id) => k.request_id = Some(id),
                    // A key that changed no query (navigation): shown now.
                    None => {
                        k.shown_after = Some(k.at.elapsed());
                        k.frame_ms_until_shown = Some(ui_ms);
                    }
                }
            }
        }
        for k in &mut self.keystrokes {
            if let (Some(id), None) = (k.request_id, k.shown_after) {
                if shown >= id {
                    k.shown_after = Some(k.at.elapsed());
                }
            }
        }
        if self.pos >= self.steps.len()
            && self.next_at.is_some_and(|t| Instant::now() >= t)
            && !self.done
        {
            self.done = true;
        }
    }

    /// Writes the report; returns its text.
    pub fn report(&self, ready_after: Option<Duration>, extra: &str) -> String {
        let mut f = self.frames.clone();
        f.sort_by(f32::total_cmp);
        let mut c: Vec<f32> = self.cpu.iter().map(|x| x.0).collect();
        c.sort_by(f32::total_cmp);
        let over = |v: &[f32], ms: f32| v.iter().filter(|&&x| x > ms).count();
        let mut s = String::new();
        let _ = writeln!(s, "fastfind-gui typing benchmark");
        let _ = writeln!(s, "{extra}");
        if let Some(r) = ready_after {
            let _ = writeln!(
                s,
                "data ready after {:.0} ms (process start)",
                r.as_secs_f64() * 1000.0
            );
        }
        if let Some(r) = self.first_frame_after {
            let _ = writeln!(
                s,
                "first frame after {:.0} ms (process start)",
                r.as_secs_f64() * 1000.0
            );
        }
        let _ = writeln!(
            s,
            "script: {} steps at {} ms/key, {:.1} s",
            self.steps.len(),
            self.interval.as_millis(),
            self.started.elapsed().as_secs_f64()
        );
        let _ = writeln!(
            s,
            "ui() time per frame: {} frames, p50 {:.2} ms, p95 {:.2} ms, p99 {:.2} ms, max {:.2} ms, frames > 16 ms: {}",
            f.len(),
            pct(&f, 0.5),
            pct(&f, 0.95),
            pct(&f, 0.99),
            f.last().copied().unwrap_or(0.0),
            over(&f, 16.0)
        );
        let _ = writeln!(
            s,
            "eframe cpu_usage per frame (ui + tessellate + paint): p50 {:.2} ms, p99 {:.2} ms, max {:.2} ms, frames > 16 ms: {}",
            pct(&c, 0.5),
            pct(&c, 0.99),
            c.last().copied().unwrap_or(0.0),
            over(&c, 16.0)
        );
        let mut lat: Vec<f32> = self
            .keystrokes
            .iter()
            .filter_map(|k| k.shown_after.map(|d| d.as_secs_f32() * 1000.0))
            .collect();
        lat.sort_by(f32::total_cmp);
        let _ = writeln!(
            s,
            "keystroke -> results on screen: {} keys, p50 {:.1} ms, p95 {:.1} ms, max {:.1} ms",
            lat.len(),
            pct(&lat, 0.5),
            pct(&lat, 0.95),
            lat.last().copied().unwrap_or(0.0)
        );
        let mut worst_ui = self.ui_frames.clone();
        worst_ui.sort_by(|a, b| b.0.total_cmp(&a.0));
        let _ = writeln!(s, "\nslowest frames (ui) and the keystroke before them:");
        for (ms, k) in worst_ui.iter().take(6) {
            let label = k
                .checked_sub(1)
                .and_then(|i| self.keystrokes.get(i))
                .map_or("(none)", |x| x.label.as_str());
            let _ = writeln!(s, "  {ms:7.2} ms after key #{k} {label:?}");
        }
        let mut worst = self.cpu.clone();
        worst.sort_by(|a, b| b.0.total_cmp(&a.0));
        let _ = writeln!(
            s,
            "\nslowest frames (cpu_usage) and the keystroke before them:"
        );
        for (ms, k) in worst.iter().take(6) {
            let label = k
                .checked_sub(1)
                .and_then(|i| self.keystrokes.get(i))
                .map_or("(none)", |x| x.label.as_str());
            let _ = writeln!(s, "  {ms:7.2} ms after key #{k} {label:?}");
        }
        let _ = writeln!(s, "\nper keystroke (ms until shown):");
        for k in &self.keystrokes {
            let _ = writeln!(
                s,
                "  {:>10}  {}",
                k.label,
                k.shown_after.map_or("never".to_string(), |d| format!(
                    "{:.1}",
                    d.as_secs_f64() * 1000.0
                ))
            );
        }
        if let Err(e) = std::fs::write(&self.out, &s) {
            tracing::error!(file = %self.out.display(), error = %e, "cannot write the benchmark report");
        }
        s
    }
}

/// Saves a window capture as a 24-bit BMP (no image crate needed).
pub fn write_bmp(path: &std::path::Path, img: &egui::ColorImage) -> std::io::Result<()> {
    let (w, h) = (img.width(), img.height());
    let row = (w * 3).div_ceil(4) * 4;
    let size = 54 + row * h;
    let mut b = Vec::with_capacity(size);
    let u32le = |b: &mut Vec<u8>, v: usize| b.extend_from_slice(&(v as u32).to_le_bytes());
    b.extend_from_slice(b"BM");
    u32le(&mut b, size);
    u32le(&mut b, 0);
    u32le(&mut b, 54);
    u32le(&mut b, 40);
    u32le(&mut b, w);
    u32le(&mut b, h);
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&24u16.to_le_bytes());
    for _ in 0..6 {
        u32le(&mut b, 0);
    }
    for y in (0..h).rev() {
        let start = b.len();
        for p in &img.pixels()[y * w..(y + 1) * w] {
            b.extend_from_slice(&[p.b(), p.g(), p.r()]);
        }
        b.resize(start + row, 0);
    }
    std::fs::write(path, b)
}
