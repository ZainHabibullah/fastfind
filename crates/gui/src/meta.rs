//! Size and modification time for the rows on screen.
//!
//! The index has no sizes or dates (USN enumeration doesn't report them), so
//! they are read per visible row on a background thread with
//! `GetFileAttributesExW` and cached by path. The UI never blocks on it: a
//! row shows blank cells until its answer arrives.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, Receiver, Sender};

use eframe::egui;
use fastfind_ntfs::FileAttrs;

/// The cache is cleared (and refilled lazily) past this many paths.
const MAX_ENTRIES: usize = 20_000;

struct Slot {
    /// `None`: the lookup failed (deleted, access denied, odd name).
    attrs: Option<FileAttrs>,
    /// Data version the answer was read at; older answers are shown but
    /// re-read.
    version: u64,
}

pub struct MetaCache {
    map: HashMap<String, Slot>,
    in_flight: HashSet<String>,
    tx: Sender<(String, u64)>,
    rx: Receiver<(String, Option<FileAttrs>, u64)>,
}

impl MetaCache {
    pub fn start(ctx: egui::Context) -> Self {
        let (req_tx, req_rx) = mpsc::channel::<(String, u64)>();
        let (res_tx, res_rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("fastfind-meta".into())
            .spawn(move || {
                while let Ok(first) = req_rx.recv() {
                    // Answer everything queued, then repaint once.
                    for (path, version) in std::iter::once(first).chain(req_rx.try_iter()) {
                        let attrs = fastfind_ntfs::file_attributes(&path).ok();
                        if res_tx.send((path, attrs, version)).is_err() {
                            return;
                        }
                    }
                    ctx.request_repaint();
                }
            });
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "cannot start the size/date thread; those columns stay empty");
        }
        Self {
            map: HashMap::new(),
            in_flight: HashSet::new(),
            tx: req_tx,
            rx: res_rx,
        }
    }

    /// Takes in answers that arrived since the last frame.
    pub fn receive(&mut self) {
        for (path, attrs, version) in self.rx.try_iter() {
            self.in_flight.remove(&path);
            self.map.insert(path, Slot { attrs, version });
        }
        if self.map.len() > MAX_ENTRIES {
            self.map.clear();
        }
    }

    /// Cached attributes of `path` (possibly from an older data version).
    /// Asks the background thread for a fresh answer if there is none, or
    /// if the cached one predates `version`.
    pub fn get(&mut self, path: &str, version: u64) -> Option<FileAttrs> {
        let (attrs, fresh) = match self.map.get(path) {
            Some(s) => (s.attrs, s.version >= version),
            None => (None, false),
        };
        if !fresh && !self.in_flight.contains(path) {
            let key = path.to_string();
            if self.tx.send((key.clone(), version)).is_ok() {
                self.in_flight.insert(key);
            }
        }
        attrs
    }
}

/// `1.2 MB` style size, as Explorer shows it (base 1024, KB minimum).
pub fn format_size(bytes: u64, out: &mut String) {
    use std::fmt::Write;
    const UNITS: [&str; 5] = ["KB", "MB", "GB", "TB", "PB"];
    let mut v = bytes as f64 / 1024.0;
    let mut unit = 0;
    while v >= 1024.0 && unit + 1 < UNITS.len() {
        v /= 1024.0;
        unit += 1;
    }
    let _ = if unit == 0 {
        write!(out, "{} KB", v.ceil() as u64)
    } else if v < 10.0 {
        write!(out, "{v:.1} {}", UNITS[unit])
    } else {
        write!(out, "{v:.0} {}", UNITS[unit])
    };
}

#[cfg(test)]
mod tests {
    use super::format_size;

    fn f(b: u64) -> String {
        let mut s = String::new();
        format_size(b, &mut s);
        s
    }

    #[test]
    fn sizes_format_like_explorer() {
        assert_eq!(f(0), "0 KB");
        assert_eq!(f(1), "1 KB");
        assert_eq!(f(1024), "1 KB");
        assert_eq!(f(1025), "2 KB");
        assert_eq!(f(1024 * 1024), "1.0 MB");
        assert_eq!(f(15 * 1024 * 1024), "15 MB");
        assert_eq!(f(3 * 1024 * 1024 * 1024 / 2), "1.5 GB");
    }
}
