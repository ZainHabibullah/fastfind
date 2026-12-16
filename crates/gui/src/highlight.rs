//! Highlighting the parts of a name or folder that the query matched.
//!
//! This is display only, so it reads the query loosely: plain words, the
//! literal pieces of globs, `ext:`, `path:` and the folder parts of terms
//! with `\`. Negated terms, regex and fuzzy queries highlight nothing.
//! Matching ignores case (simple one-to-one case folding).

use eframe::egui::text::{LayoutJob, TextFormat};
use fastfind_core::Mode;

/// Needles, case-folded, for the name and the folder column.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Needles {
    pub name: Vec<Vec<char>>,
    pub path: Vec<Vec<char>>,
}

fn fold(c: char) -> char {
    let mut l = c.to_lowercase();
    match (l.next(), l.next()) {
        (Some(x), None) => x,
        _ => c,
    }
}

fn folded(s: &str) -> Vec<char> {
    s.chars().map(fold).collect()
}

/// Splits on whitespace outside double quotes; quotes are removed.
fn tokens(q: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for c in q.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn push_literal_pieces(s: &str, out: &mut Vec<Vec<char>>) {
    for piece in s.split(['*', '?']) {
        if !piece.is_empty() {
            out.push(folded(piece));
        }
    }
}

impl Needles {
    pub fn from_query(query: &str, mode: Mode) -> Self {
        let mut n = Needles::default();
        if matches!(mode, Mode::Regex | Mode::Fuzzy) {
            return n;
        }
        for tok in tokens(query) {
            let tok = tok.trim_start_matches('(').trim_end_matches(')');
            if tok.is_empty() || tok == "|" || tok.starts_with('!') {
                continue;
            }
            if let Some((key, value)) = tok.split_once(':') {
                match key.to_ascii_lowercase().as_str() {
                    "ext" => {
                        for e in value.split(';').filter(|e| !e.is_empty()) {
                            n.name.push(folded(&format!(".{e}")));
                        }
                        continue;
                    }
                    "path" => {
                        for p in value.split('\\').filter(|p| !p.is_empty()) {
                            n.path.push(folded(p));
                            n.name.push(folded(p));
                        }
                        continue;
                    }
                    "ww" | "case" | "file" | "folder" => {
                        push_literal_pieces(value, &mut n.name);
                        continue;
                    }
                    "regex" | "drive" => continue,
                    _ => {}
                }
            }
            if tok.contains('\\') {
                for p in tok.split('\\').filter(|p| !p.is_empty()) {
                    push_literal_pieces(p, &mut n.path);
                    push_literal_pieces(p, &mut n.name);
                }
            } else {
                push_literal_pieces(tok, &mut n.name);
            }
        }
        n
    }
}

/// Byte ranges of `text` matched by any needle, merged and sorted.
pub fn ranges(text: &str, needles: &[Vec<char>]) -> Vec<(usize, usize)> {
    if needles.is_empty() {
        return Vec::new();
    }
    let chars: Vec<(usize, char)> = text.char_indices().map(|(i, c)| (i, fold(c))).collect();
    let mut hits: Vec<(usize, usize)> = Vec::new();
    for nd in needles {
        if nd.is_empty() || nd.len() > chars.len() {
            continue;
        }
        let mut i = 0;
        while i + nd.len() <= chars.len() {
            if chars[i..i + nd.len()]
                .iter()
                .map(|x| x.1)
                .eq(nd.iter().copied())
            {
                let start = chars[i].0;
                let end = chars.get(i + nd.len()).map_or(text.len(), |x| x.0);
                hits.push((start, end));
                i += nd.len();
            } else {
                i += 1;
            }
        }
    }
    hits.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(hits.len());
    for (s, e) in hits {
        match merged.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => merged.push((s, e)),
        }
    }
    merged
}

/// A single-line text with the matched ranges in `hi`.
pub fn job(text: &str, needles: &[Vec<char>], base: &TextFormat, hi: &TextFormat) -> LayoutJob {
    let mut job = LayoutJob::default();
    let mut at = 0;
    for (s, e) in ranges(text, needles) {
        if s > at {
            job.append(&text[at..s], 0.0, base.clone());
        }
        job.append(&text[s..e], 0.0, hi.clone());
        at = e;
    }
    if at < text.len() || text.is_empty() {
        job.append(&text[at..], 0.0, base.clone());
    }
    job
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(text: &str, q: &str) -> Vec<&'static str> {
        let n = Needles::from_query(q, Mode::Substring);
        ranges(text, &n.name)
            .into_iter()
            .map(|(s, e)| &*Box::leak(text[s..e].to_string().into_boxed_str()))
            .collect()
    }

    #[test]
    fn plain_words_ignore_case_and_merge() {
        assert_eq!(r("Annual REPORT 2024.pdf", "report"), ["REPORT"]);
        assert_eq!(r("aaaa", "aa"), ["aaaa"]);
        assert_eq!(r("abcdef", "abc cde"), ["abcde"]);
        assert_eq!(r("Ünïcode.txt", "üNÏ"), ["Ünï"]);
    }

    #[test]
    fn modifiers_globs_and_negation() {
        assert_eq!(r("main.rs", "ext:rs;toml"), [".rs"]);
        assert_eq!(r("report-final.txt", "rep*final"), ["rep", "final"]);
        assert_eq!(r("report.txt", "!report"), Vec::<&str>::new());
        assert_eq!(r("a b.txt", "\"a b\""), ["a b"]);
        assert!(Needles::from_query("^a.*", Mode::Regex).name.is_empty());
    }

    #[test]
    fn backslash_terms_highlight_the_folder_too() {
        let n = Needles::from_query(r"windows\system32 ext:dll", Mode::Substring);
        assert_eq!(
            ranges(r"C:\Windows\System32\drivers", &n.path),
            [(3, 10), (11, 19)]
        );
        assert!(!n.name.is_empty());
    }

    #[test]
    fn job_keeps_all_text() {
        let base = TextFormat::default();
        let hi = TextFormat {
            color: eframe::egui::Color32::RED,
            ..TextFormat::default()
        };
        let j = job("Report.pdf", &[folded("port")], &base, &hi);
        assert_eq!(j.text, "Report.pdf");
        assert_eq!(j.sections.len(), 3);
    }
}
