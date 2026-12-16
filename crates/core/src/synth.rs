//! Deterministic synthetic index for benchmarks and tests.
//!
//! Produces a tree whose shape resembles a Windows system volume: about
//! 20% directories, mostly ASCII names built from common words, a weighted
//! extension mix, some long WinSxS-style component names and a few non-ASCII
//! names. The average name length is close to the 31 B measured on a real C:.

use crate::builder::IndexBuilder;
use crate::index::{flags, ScanMethod, VolumeIndex, VolumeMeta};

/// xorshift64* — small, fast, deterministic.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
    fn pick<'a>(&mut self, v: &[&'a str]) -> &'a str {
        v[self.below(v.len())]
    }
}

const WORDS: &[&str] = &[
    "report",
    "data",
    "config",
    "system",
    "windows",
    "microsoft",
    "update",
    "driver",
    "user",
    "program",
    "files",
    "common",
    "shared",
    "cache",
    "temp",
    "local",
    "settings",
    "backup",
    "project",
    "source",
    "build",
    "release",
    "debug",
    "test",
    "assets",
    "images",
    "photo",
    "music",
    "video",
    "document",
    "invoice",
    "budget",
    "final",
    "draft",
    "notes",
    "readme",
    "license",
    "setup",
    "install",
    "package",
    "module",
    "library",
    "runtime",
    "service",
    "network",
    "security",
    "policy",
    "client",
    "server",
    "browser",
    "profile",
    "history",
    "index",
    "manifest",
    "resource",
    "locale",
    "font",
    "theme",
    "icon",
    "plugin",
    "extension",
    "component",
    "framework",
    "core",
    "base",
    "host",
    "agent",
    "monitor",
    "logs",
    "event",
    "trace",
    "dump",
    "crash",
    "store",
    "app",
    "apps",
    "game",
    "save",
    "level",
    "audio",
    "sound",
    "media",
    "player",
    "editor",
    "viewer",
    "tools",
    "utils",
    "helper",
    "main",
    "lib",
    "src",
    "include",
    "bin",
    "obj",
    "target",
    "node",
    "python",
    "java",
    "rust",
    "cargo",
    "npm",
    "git",
    "office",
    "excel",
    "word",
    "outlook",
    "teams",
    "edge",
    "chrome",
    "firefox",
    "steam",
    "adobe",
    "nvidia",
    "intel",
    "amd",
    "realtek",
    "dotnet",
    "sdk",
    "kit",
    "toolkit",
    "studio",
    "visual",
    "code",
    "spring",
    "summer",
    "winter",
    "march",
    "april",
    "invoice",
    "contract",
    "meeting",
    "schedule",
    "travel",
    "family",
    "holiday",
    "wedding",
    "kernel",
    "graphics",
    "display",
    "input",
    "keyboard",
    "mouse",
    "printer",
    "scanner",
    "camera",
    "bluetooth",
    "wireless",
];

const EXTS: &[(&str, u32)] = &[
    ("dll", 18),
    ("mui", 8),
    ("exe", 5),
    ("txt", 5),
    ("xml", 5),
    ("json", 4),
    ("png", 6),
    ("jpg", 5),
    ("js", 5),
    ("manifest", 3),
    ("cat", 3),
    ("sys", 2),
    ("inf", 2),
    ("ini", 2),
    ("log", 3),
    ("h", 2),
    ("cpp", 1),
    ("rs", 1),
    ("py", 2),
    ("md", 1),
    ("pdf", 2),
    ("docx", 2),
    ("xlsx", 1),
    ("mp3", 2),
    ("mp4", 1),
    ("zip", 1),
    ("html", 2),
    ("css", 1),
    ("ttf", 1),
    ("pyc", 2),
];

const UNICODE: &[&str] = &[
    "文件",
    "résumé",
    "Übersicht",
    "документ",
    "写真",
    "café",
    "naïve",
    "Ελληνικά",
];

fn word_name(rng: &mut Rng, s: &mut String) {
    let n = 1 + rng.below(4);
    let sep = rng.pick(&["_", "-", " ", "", "."]);
    let camel = rng.chance(30);
    for k in 0..n {
        if k > 0 {
            s.push_str(sep);
        }
        let w = if rng.chance(2) {
            rng.pick(UNICODE)
        } else {
            rng.pick(WORDS)
        };
        if camel || rng.chance(15) {
            let mut cs = w.chars();
            if let Some(f) = cs.next() {
                s.extend(f.to_uppercase());
                s.push_str(cs.as_str());
            }
        } else {
            s.push_str(w);
        }
    }
    if rng.chance(30) {
        let max = if rng.chance(50) { 100 } else { 100_000 };
        s.push_str(&rng.below(max).to_string());
    }
}

fn sxs_name(rng: &mut Rng, s: &mut String) {
    let arch = rng.pick(&["amd64", "wow64", "x86", "msil"]);
    s.push_str(&format!(
        "{arch}_microsoft-windows-{}-{}_31bf3856ad364e35_10.0.{}.{}_none_{:016x}",
        rng.pick(WORDS),
        rng.pick(WORDS),
        19041 + rng.below(4),
        rng.below(6000),
        rng.next()
    ));
}

fn ext(rng: &mut Rng) -> &'static str {
    let total: u32 = EXTS.iter().map(|e| e.1).sum();
    let mut r = (rng.next() % u64::from(total)) as u32;
    for (e, w) in EXTS {
        if r < *w {
            return e;
        }
        r -= w;
    }
    "dat"
}

/// Builds a synthetic index with `entries` entries (plus the root).
pub fn generate(entries: usize, seed: u64) -> Result<VolumeIndex, crate::CoreError> {
    let mut rng = Rng(seed | 1);
    let root_id: u64 = 5 | (5 << 48);
    let mut b = IndexBuilder::with_capacity(root_id, entries);
    let mut dirs: Vec<(u64, u8)> = vec![(root_id, 0)];
    let mut name = String::with_capacity(128);
    for k in 0..entries {
        let rec = 16 + k as u64;
        let id = rec | (1 << 48);
        // Mostly uniform attachment (depth grows like log n), some locality
        // towards recent folders, and a depth cap similar to real volumes.
        let pick = |rng: &mut Rng| {
            if dirs.len() > 2000 && rng.chance(30) {
                let lo = dirs.len() - 2000;
                dirs[lo + rng.below(2000)]
            } else {
                dirs[rng.below(dirs.len())]
            }
        };
        let mut parent = pick(&mut rng);
        for _ in 0..4 {
            if parent.1 < 12 {
                break;
            }
            parent = pick(&mut rng);
        }
        let is_dir = rng.chance(20);
        name.clear();
        if rng.chance(12) {
            sxs_name(&mut rng, &mut name);
        } else {
            word_name(&mut rng, &mut name);
        }
        let mut f = 0u8;
        if is_dir {
            f |= flags::DIR;
        } else {
            name.push('.');
            name.push_str(ext(&mut rng));
        }
        if rng.chance(3) {
            f |= flags::HIDDEN;
        }
        // Names are generated, so pushing cannot exceed the builder limits.
        if b.push(id, parent.0, name.encode_utf16(), f).is_ok() && is_dir {
            dirs.push((id, parent.1.saturating_add(1)));
        }
    }
    let meta = VolumeMeta {
        drive: 'S',
        volume_serial: 0x5157_4E54,
        fs_name: "SYNTH".into(),
        method: ScanMethod::Walk,
        journal_id: None,
        next_usn: None,
        indexed_at_unix: 0,
    };
    b.finish(meta).map(|(ix, _)| ix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_and_plausible() {
        let a = generate(20_000, 42).unwrap();
        let b = generate(20_000, 42).unwrap();
        assert_eq!(a.len(), 20_001);
        assert_eq!(a.entries(), b.entries());
        let dirs = a.dir_count() as f64 / 20_000.0;
        assert!((0.15..0.25).contains(&dirs), "{dirs}");
        let avg = a.name_bytes() as f64 / 20_000.0;
        assert!((20.0..45.0).contains(&avg), "{avg}");
        assert!(a
            .entries()
            .iter()
            .skip(1)
            .all(|e| e.parent != crate::index::NONE));
    }
}
