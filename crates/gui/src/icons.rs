//! Windows shell icons for result rows, loaded in the background.
//!
//! Most files share their type's icon, cached once per extension. Programs,
//! shortcuts and icon files carry their own icon, so those are cached per
//! path. A row shows the drawn fallback glyph until its icon has arrived;
//! the UI thread only looks up textures and uploads decoded icons.

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, Sender};

use eframe::egui::{self, ColorImage, TextureHandle, TextureId, TextureOptions};
use fastfind_ntfs::{IconImage, IconSource};

/// Extensions whose files have their own icon.
const PER_FILE: &[&str] = &[".exe", ".lnk", ".ico", ".url", ".appref-ms", ".cpl", ".scr"];
/// Number of icon sizes ([`IconPx`]).
const SIZES: usize = 4;

/// Icon size of a view, in points.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IconPx {
    S16,
    S48,
    S96,
    S256,
}

impl IconPx {
    fn slot(self) -> usize {
        self as usize
    }

    pub fn points(self) -> f32 {
        match self {
            Self::S16 => 16.0,
            Self::S48 => 48.0,
            Self::S96 => 96.0,
            Self::S256 => 256.0,
        }
    }

    /// Icons of this size kept per cache before it starts over (they are
    /// cheap to reload). Bounds the texture memory: a 256 px icon is 256 KiB,
    /// a 96 px one (stored at 128 px) 64 KiB.
    fn max_cached(self) -> usize {
        match self {
            Self::S16 => 4000,
            Self::S48 => 2000,
            Self::S96 => 500,
            Self::S256 => 100,
        }
    }
}
/// Icon textures uploaded per frame at most.
const UPLOADS_PER_FRAME: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Key {
    Folder(IconPx),
    Ext(String, IconPx),
    File(String, IconPx),
    /// The large icon of one path (file or folder), for the details pane.
    Large(String, bool),
}

enum Slot {
    Pending,
    Ready(TextureHandle),
    Failed,
}

pub struct IconCache {
    /// Indexed by [`IconPx::slot`].
    folder: [Option<Slot>; SIZES],
    by_ext: [HashMap<String, Slot>; SIZES],
    by_file: [HashMap<String, Slot>; SIZES],
    by_large: HashMap<String, Slot>,
    /// Whether files may be asked for their own icon (not when elevated).
    per_file: bool,
    tx: Sender<Key>,
    rx: Receiver<(Key, Option<IconImage>)>,
    ext_buf: String,
}

impl IconCache {
    pub fn start(ctx: egui::Context) -> Self {
        // Reading an icon out of a file runs shell icon handlers on that
        // file (and a shortcut's icon can point at a network path). An
        // elevated window therefore shows type icons only.
        let per_file = !fastfind_ntfs::is_elevated();
        let (req_tx, req_rx) = mpsc::channel::<Key>();
        let (res_tx, res_rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("fastfind-icons".into())
            .spawn(move || {
                fastfind_ntfs::init_icon_thread();
                while let Ok(first) = req_rx.recv() {
                    for key in std::iter::once(first).chain(req_rx.try_iter()) {
                        let img = match &key {
                            Key::Folder(px) => icon(IconSource::Folder, *px),
                            Key::Ext(e, px) => icon(IconSource::Extension(e), *px),
                            Key::File(p, px) => icon(IconSource::File(p), *px),
                            Key::Large(_, true) => {
                                fastfind_ntfs::shell_icon_large(IconSource::Folder)
                            }
                            Key::Large(p, false) if per_file => {
                                fastfind_ntfs::shell_icon_large(IconSource::File(p))
                            }
                            Key::Large(p, false) => {
                                let name = p.rsplit('\\').next().unwrap_or("");
                                let ext = name
                                    .rfind('.')
                                    .filter(|&d| d > 0)
                                    .map_or("", |d| &name[d..]);
                                fastfind_ntfs::shell_icon_large(IconSource::Extension(ext))
                            }
                        }
                        .ok();
                        if res_tx.send((key, img)).is_err() {
                            return;
                        }
                    }
                    ctx.request_repaint();
                }
            });
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "cannot start the icon thread; rows keep the drawn icons");
        }
        Self {
            folder: Default::default(),
            by_ext: Default::default(),
            by_file: Default::default(),
            by_large: HashMap::new(),
            per_file,
            tx: req_tx,
            rx: res_rx,
            ext_buf: String::new(),
        }
    }

    /// Uploads icons that arrived since the last frame, at most
    /// [`UPLOADS_PER_FRAME`] of them so a burst of new types (the empty query)
    /// is spread over a few frames; the rest wait for the next one.
    pub fn receive(&mut self, ctx: &egui::Context) {
        let mut n = 0;
        while n < UPLOADS_PER_FRAME {
            let Ok((key, img)) = self.rx.try_recv() else {
                return;
            };
            n += 1;
            let slot = match img {
                Some(i) => {
                    let image = ColorImage::from_rgba_unmultiplied([i.width, i.height], &i.rgba);
                    let name = format!("icon:{key:?}");
                    Slot::Ready(ctx.load_texture(name, image, TextureOptions::LINEAR))
                }
                None => Slot::Failed,
            };
            match key {
                Key::Folder(px) => self.folder[px.slot()] = Some(slot),
                Key::Ext(e, px) => {
                    let map = &mut self.by_ext[px.slot()];
                    if map.len() >= px.max_cached() {
                        map.clear();
                    }
                    map.insert(e, slot);
                }
                Key::Large(p, _) => {
                    if self.by_large.len() >= 64 {
                        self.by_large.clear();
                    }
                    self.by_large.insert(p, slot);
                }
                Key::File(p, px) => {
                    let map = &mut self.by_file[px.slot()];
                    if map.len() >= px.max_cached() {
                        map.clear();
                    }
                    map.insert(p, slot);
                }
            }
        }
        // More may be waiting: come back next frame.
        ctx.request_repaint();
    }

    /// The large icon of `path` for the details pane, or `None` while it
    /// loads.
    pub fn get_large(&mut self, is_dir: bool, path: &str) -> Option<TextureId> {
        match self.by_large.get(path) {
            Some(Slot::Ready(t)) => Some(t.id()),
            Some(_) => None,
            None => {
                if self.tx.send(Key::Large(path.to_string(), is_dir)).is_ok() {
                    self.by_large.insert(path.to_string(), Slot::Pending);
                }
                None
            }
        }
    }

    /// The icon texture for a row, or `None` while it loads (or if the
    /// shell has none). `path` is the full path, `name` the file name;
    /// `px` is the size wanted. Returns the texture and the side to draw it
    /// at, in points: `px`, or less for an icon that has no picture that large.
    pub fn get(
        &mut self,
        is_dir: bool,
        name: &str,
        path: &str,
        px: IconPx,
    ) -> Option<(TextureId, f32)> {
        let s = px.slot();
        let ready = |t: &TextureHandle| (t.id(), px.points().min(t.resolution()[0] as f32));
        if is_dir {
            return match &self.folder[s] {
                Some(Slot::Ready(t)) => Some(ready(t)),
                Some(_) => None,
                None => {
                    if self.tx.send(Key::Folder(px)).is_ok() {
                        self.folder[s] = Some(Slot::Pending);
                    }
                    None
                }
            };
        }
        // Lower-case extension with its dot, built in a reused buffer.
        self.ext_buf.clear();
        if let Some(dot) = name.rfind('.').filter(|&d| d > 0) {
            self.ext_buf
                .extend(name[dot..].chars().flat_map(char::to_lowercase));
        }
        if self.per_file && PER_FILE.contains(&self.ext_buf.as_str()) {
            match self.by_file[s].get(path) {
                Some(Slot::Ready(t)) => return Some(ready(t)),
                Some(Slot::Pending) => return None,
                // No icon of its own (e.g. access denied): use the type's.
                Some(Slot::Failed) => {}
                None => {
                    if self.tx.send(Key::File(path.to_string(), px)).is_ok() {
                        self.by_file[s].insert(path.to_string(), Slot::Pending);
                    }
                    return None;
                }
            }
        }
        match self.by_ext[s].get(self.ext_buf.as_str()) {
            Some(Slot::Ready(t)) => Some(ready(t)),
            Some(_) => None,
            None => {
                let ext = self.ext_buf.clone();
                if self.tx.send(Key::Ext(ext.clone(), px)).is_ok() {
                    self.by_ext[s].insert(ext, Slot::Pending);
                }
                None
            }
        }
    }
}

fn icon(src: IconSource<'_>, px: IconPx) -> Result<IconImage, fastfind_ntfs::NtfsError> {
    match px {
        IconPx::S16 => fastfind_ntfs::shell_icon(src),
        IconPx::S48 => fastfind_ntfs::shell_icon_48(src),
        IconPx::S96 | IconPx::S256 => {
            let big = fastfind_ntfs::shell_icon_256(src)?;
            if only_corner_used(&big) {
                // No 256 px picture: show the 48 px one at its own size.
                fastfind_ntfs::shell_icon_48(src)
            } else if px == IconPx::S96 {
                Ok(halve(&big))
            } else {
                Ok(big)
            }
        }
    }
}

/// Whether a 256 px icon is only a small picture in its top-left corner
/// (what the shell returns for icons without a 256 px picture).
fn only_corner_used(img: &IconImage) -> bool {
    const CORNER: usize = 64;
    if img.width <= CORNER || img.rgba.len() != img.width * img.height * 4 {
        return false;
    }
    img.rgba
        .as_chunks::<4>()
        .0
        .iter()
        .enumerate()
        .all(|(i, p)| p[3] == 0 || (i % img.width < CORNER && i / img.width < CORNER))
}

/// `img` at half its size: each pixel is the average of a 2x2 block, with
/// colours weighted by alpha so transparent pixels do not darken edges.
fn halve(img: &IconImage) -> IconImage {
    let (w, h) = (img.width / 2, img.height / 2);
    if w == 0 || h == 0 || img.rgba.len() != img.width * img.height * 4 {
        return img.clone();
    }
    let mut rgba = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        for x in 0..w {
            let mut sum = [0u32; 3];
            let mut alpha = 0u32;
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let at = ((y * 2 + dy) * img.width + x * 2 + dx) * 4;
                let a = u32::from(img.rgba[at + 3]);
                for (s, c) in sum.iter_mut().zip(&img.rgba[at..at + 3]) {
                    *s += u32::from(*c) * a;
                }
                alpha += a;
            }
            for s in sum {
                rgba.push(s.checked_div(alpha).unwrap_or(0) as u8);
            }
            rgba.push((alpha / 4) as u8);
        }
    }
    IconImage {
        width: w,
        height: h,
        rgba,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(side: usize, opaque: impl Fn(usize, usize) -> bool) -> IconImage {
        let mut rgba = Vec::new();
        for y in 0..side {
            for x in 0..side {
                rgba.extend(if opaque(x, y) {
                    [200, 100, 50, 255]
                } else {
                    [0; 4]
                });
            }
        }
        IconImage {
            width: side,
            height: side,
            rgba,
        }
    }

    #[test]
    fn small_picture_in_a_big_icon_is_detected() {
        assert!(only_corner_used(&image(256, |x, y| x < 48 && y < 48)));
        assert!(!only_corner_used(&image(256, |x, y| x < 200 && y < 200)));
        assert!(!only_corner_used(&image(48, |_, _| true)));
    }

    #[test]
    fn halving_averages_blocks_and_keeps_colours_at_edges() {
        // Left half opaque: the middle column of the result is fully opaque
        // or fully clear, and an odd split keeps the colour, not a darker one.
        let half = halve(&image(4, |x, _| x < 2));
        assert_eq!((half.width, half.height), (2, 2));
        assert_eq!(&half.rgba[..8], &[200, 100, 50, 255, 0, 0, 0, 0]);
        let edge = halve(&image(4, |x, _| x < 1));
        assert_eq!(&edge.rgba[..4], &[200, 100, 50, 127]);
    }
}
